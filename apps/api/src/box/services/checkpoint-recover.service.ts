// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { billingAdmission } from './billing-admission'
import { BadRequestException, ConflictException, Injectable, Logger } from '@nestjs/common'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { randomUUID } from 'node:crypto'
import { isDeepStrictEqual } from 'node:util'
import { ProxyBootStore } from '../outbound-proxy/proxy-boot.store'
import { ProxyRouteClient } from '../runner-adapter/proxy-route'
import { EntityManager } from 'typeorm'
import { Organization } from '../../organization/entities/organization.entity'
import { OrganizationService } from '../../organization/services/organization.service'
import { OrganizationBoxLimitsService } from '../../organization/services/organization-box-limits.service'
import { ImageAdmissionService } from '../../image/services/image-admission.service'
import { upstreamRefOf } from '../../image/utils/image-ref.util'
import { Box } from '../entities/box.entity'
import { memoryGiBOf, memoryMibOf } from '../utils/memory-allocation'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { Runner } from '../entities/runner.entity'
import { Checkpoint } from '../entities/checkpoint.entity'
import { CheckpointOperation } from '../entities/checkpoint-operation.entity'
import { Job } from '../entities/job.entity'
import { JobType } from '../enums/job-type.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { RunnerState } from '../enums/runner-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { assertWithinPerBoxLimits } from './per-box-limits'
import { JobService } from './job.service'
import { CheckpointService } from './checkpoint.service'
import { BoxRepository } from '../repositories/box.repository'
import { RunnerService } from './runner.service'
import { persistWithGeneratedBoxName } from '../utils/box-name-generator'
import { BoxEvents } from '../constants/box-events.constants'
import { BoxCreatedEvent } from '../events/box-create.event'

@Injectable()
export class CheckpointRecoverService {
  private readonly logger = new Logger(CheckpointRecoverService.name)

  constructor(
    private readonly checkpoints: CheckpointService,
    private readonly jobs: JobService,
    private readonly organizations: OrganizationService,
    private readonly limits: OrganizationBoxLimitsService,
    private readonly images: ImageAdmissionService,
    private readonly boxes: BoxRepository,
    private readonly runners: RunnerService,
    private readonly eventEmitter: EventEmitter2,
    private readonly boots: ProxyBootStore,
  ) {}

  async createBox(
    organization: Organization,
    checkpointKey: string,
    name: string | undefined,
    creationLimit: number | undefined | (() => Promise<number | undefined>),
  ): Promise<Box> {
    if (name !== undefined && (!name || name.length > 128 || name.includes('\0')))
      throw new BadRequestException('Invalid box name')
    const selected = await this.admit(organization, checkpointKey)
    const { outboundProxy, ...environment } = selected.environment
    if ('outboundProxy' in selected.environment && !outboundProxy)
      throw new ConflictException('Missing checkpoint proxy identity')
    const maxCreatedBoxes = typeof creationLimit === 'function' ? await creationLimit() : creationLimit
    const runner = await this.runners.getRandomAvailableRunner({
      ...(outboundProxy ? { requiresProxy: true } : {}),
      regions: [selected.environment.region],
      boxClass: selected.environment.class,
      requiresPrivileged: selected.environment.privileged,
      ...(selected.kind === 'full' ? { requiredCapability: 'memory_checkpoint' } : {}),
    })
    if (runner.apiVersion !== '2') throw new ConflictException('Checkpoint creation requires a v2 runner')
    const box = Object.assign(new Box(environment.region, name), environment, {
      memoryMib: memoryMibOf(selected.environment),
      organizationId: organization.id,
      runnerId: runner.id,
      state: outboundProxy ? BoxState.UNKNOWN : BoxState.RESTORING,
      desiredState: BoxDesiredState.STARTED,
      pending: true,
    })
    if (outboundProxy)
      await new ProxyRouteClient(runner, box.id, this.boots.exchange).checkSupport([
        'prepare',
        'disk-restore',
        ...(outboundProxy.udp === 'proxy' ? ['proxy-udp-v1'] : []),
        'start',
        'receipt',
        'release-gate',
        'retire',
      ])
    const persist = async (candidate: string) => {
      box.name = candidate
      let checkpoint: Checkpoint
      let job: Job
      billingAdmission.assertAllowed(organization.id)
      const created = await this.boxes.insert(
        box,
        maxCreatedBoxes,
        undefined,
        async (manager) => {
          const currentCheckpoint = await manager.findOne(Checkpoint, {
            where: { id: selected.id, organizationId: organization.id },
            lock: { mode: 'pessimistic_write' },
          })
          if (!currentCheckpoint || currentCheckpoint.state !== 'ready' || !currentCheckpoint.archive)
            throw new ConflictException('Checkpoint is not ready')
          if (
            !isDeepStrictEqual(currentCheckpoint.environment, selected.environment) ||
            !isDeepStrictEqual(currentCheckpoint.archive, selected.archive)
          )
            throw new ConflictException('Checkpoint changed during scheduling')
          checkpoint = currentCheckpoint
          const currentRunner = await manager.findOne(Runner, {
            where: { id: runner.id },
            lock: { mode: 'pessimistic_read' },
          })
          this.assertRunner(currentRunner, checkpoint)
        },
        async (manager) => {
          if (outboundProxy) {
            await this.boots.reserve(manager, box, runner, checkpoint)
            await manager.insert(BoxCheckpointState, { boxId: box.id, sequence: 1 })
            return
          }
          job = await this.schedule(manager, checkpoint, box, manager.create(BoxCheckpointState, { boxId: box.id }))
          await manager.save(Box, box)
        },
      )
      if (!outboundProxy) await this.jobs.notifyRunner(job!.runnerId, job!.id)
      return created
    }
    try {
      const created = name === undefined ? await persistWithGeneratedBoxName(box.id, persist) : await persist(name)
      this.eventEmitter
        .emitAsync(BoxEvents.CREATED, new BoxCreatedEvent(created))
        .catch((error) => this.logger.error('Failed to emit BoxCreatedEvent', error))
      return created
    } catch (error) {
      if (error?.code === '23505') throw new ConflictException('Box name already exists')
      throw error
    }
  }

  private async admit(organization: Organization, key: string): Promise<Checkpoint> {
    this.checkpoints.assertEnabled()
    this.organizations.assertOrganizationIsNotSuspended(organization)
    const checkpoint = await this.checkpoints.get(organization.id, key)
    if (checkpoint.kind === 'full') this.checkpoints.assertMemoryEnabled()
    if (checkpoint.state !== 'ready' || !checkpoint.archive) throw new ConflictException('Checkpoint is not ready')
    if (!checkpoint.environment.image) throw new BadRequestException('Checkpoint has no OCI image')
    const limits = await this.limits.resolve(organization)
    assertWithinPerBoxLimits(
      checkpoint.environment.cpu,
      memoryGiBOf(checkpoint.environment),
      checkpoint.environment.disk,
      limits,
    )
    await this.images.assert(organization, upstreamRefOf(checkpoint.environment.image))
    return checkpoint
  }

  private assertRunner(runner: Runner | null, checkpoint: Checkpoint): asserts runner is Runner {
    const env = checkpoint.environment
    if (
      !runner ||
      runner.state !== RunnerState.READY ||
      runner.apiVersion !== '2' ||
      runner.draining ||
      runner.unschedulable ||
      (checkpoint.kind === 'full' && !runner.capabilities?.includes('memory_checkpoint')) ||
      runner.region !== env.region ||
      runner.class !== env.class ||
      (env.privileged && !runner.supportsPrivileged) ||
      env.cpu > runner.cpu ||
      memoryGiBOf(env) > runner.memoryGiB ||
      env.disk > runner.diskGiB ||
      env.gpu > (runner.gpu ?? 0)
    )
      throw new ConflictException('Target runner cannot accept the checkpoint configuration')
  }

  private async schedule(
    manager: EntityManager,
    checkpoint: Checkpoint,
    box: Box,
    checkpointState: BoxCheckpointState,
  ): Promise<Job> {
    const operation = manager.create(CheckpointOperation, {
      id: randomUUID(),
      organizationId: box.organizationId,
      checkpointId: checkpoint.id,
      boxId: box.id,
      runnerId: box.runnerId,
      sequence: checkpointState.sequence + 1,
      mode: 'create',
      environment: checkpoint.environment,
      platformEnv: {
        BOXLITE_BOX_ID: box.id,
        BOXLITE_ORGANIZATION_ID: box.organizationId,
        BOXLITE_REGION_ID: box.region,
      },
      nativeId: null,
    })
    const job = await this.jobs.createJob(manager, JobType.IMPORT_CHECKPOINT, box.runnerId!, ResourceType.BOX, box.id, {
      operationId: operation.id,
      targetSequence: operation.sequence,
      targetBoxId: box.id,
      mode: operation.mode,
      archive: checkpoint.archive,
      kind: checkpoint.kind,
      platformEnv: operation.platformEnv,
    })
    Object.assign(operation, { jobId: job.id, state: 'pending', errorReason: null })
    await manager.save(CheckpointOperation, operation)
    Object.assign(checkpointState, { activeJobId: job.id, sequence: operation.sequence })
    await manager.save(BoxCheckpointState, checkpointState)
    Object.assign(box, {
      state: BoxState.RESTORING,
      pending: true,
      errorReason: null,
    })
    return job
  }
}
