// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { PROXY_CAPABILITY, readyForProxy } from '../utils/proxy-runner'
import { billingAdmission } from './billing-admission'
import {
  BadRequestException,
  ConflictException,
  Injectable,
  InternalServerErrorException,
  Logger,
  ServiceUnavailableException,
} from '@nestjs/common'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { randomUUID } from 'node:crypto'
import { EntityManager } from 'typeorm'
import { Organization } from '../../organization/entities/organization.entity'
import { OrganizationService } from '../../organization/services/organization.service'
import { OrganizationBoxLimitsService } from '../../organization/services/organization-box-limits.service'
import { ImageAdmissionService } from '../../image/services/image-admission.service'
import { upstreamRefOf } from '../../image/utils/image-ref.util'
import { Box } from '../entities/box.entity'
import {
  outboundJobFields,
  placement,
  requiresExtendedOutbound,
  supportsExtendedOutbound,
} from '../utils/extended-outbound'
import { memoryGiBOf, memoryMibOf } from '../utils/memory-allocation'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { Runner } from '../entities/runner.entity'
import { Checkpoint, CheckpointEnvironment } from '../entities/checkpoint.entity'
import { CheckpointOperation } from '../entities/checkpoint-operation.entity'
import { Job } from '../entities/job.entity'
import { JobType } from '../enums/job-type.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { RunnerState } from '../enums/runner-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { assertWithinPerBoxLimits, resolveRestoredNetworkRateLimit } from './per-box-limits'
import type { BoxNetworkRateLimit } from './per-box-limits'
import { networkRateLimitJobFields, supportsNetworkRateLimit } from '../utils/network-rate-limit.util'
import { JobService } from './job.service'
import { CheckpointService } from './checkpoint.service'
import { BoxRepository } from '../repositories/box.repository'
import { RunnerService } from './runner.service'
import { isBoxNameConflict, persistWithGeneratedBoxName } from '../utils/box-name-generator'
import { BoxEvents } from '../constants/box-events.constants'
import { BoxCreatedEvent } from '../events/box-create.event'
import { JobConflictError } from '../errors/job-conflict.error'

function boxEnvironment(checkpoint: Checkpoint) {
  const environment = { ...checkpoint.environment }
  delete environment.outboundProxy
  // Snapshots describe, not configure: the policy is derived again below.
  delete environment.networkRateLimitRequested
  return environment
}

type NetworkInputs = Pick<CheckpointEnvironment, 'outboundEnabled' | 'networkRateLimitRequested'>

function sameNetworkInputs(a: NetworkInputs, b: NetworkInputs): boolean {
  return (
    a.outboundEnabled === b.outboundEnabled &&
    JSON.stringify(a.networkRateLimitRequested ?? null) === JSON.stringify(b.networkRateLimitRequested ?? null)
  )
}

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
  ) {}

  async createBox(
    organization: Organization,
    checkpointKey: string,
    name: string | undefined,
    creationLimit: number | undefined | (() => Promise<number | undefined>),
  ): Promise<Box> {
    if (name !== undefined && (!name || name.length > 128 || name.includes('\0')))
      throw new BadRequestException('Invalid box name')
    const { checkpoint: selected, networkRateLimit } = await this.admit(organization, checkpointKey)
    const maxCreatedBoxes = typeof creationLimit === 'function' ? await creationLimit() : creationLimit
    const runner = await this.runners.getRandomAvailableRunner({
      regions: [selected.environment.region],
      boxClass: selected.environment.class,
      requiresPrivileged: selected.environment.privileged,
      ...placement(selected.environment),
      ...(selected.environment.outboundProxy ? { requiredCapability: PROXY_CAPABILITY } : {}),
      ...(networkRateLimit && { requiresNetworkRateLimit: true }),
      ...(selected.kind === 'full'
        ? {
            requiredCapability: 'memory_checkpoint',
            ...(selected.sourceCpuFingerprint ? { requiredCpuFingerprint: selected.sourceCpuFingerprint } : {}),
          }
        : {}),
    })
    if (runner.apiVersion !== '2') {
      throw new ServiceUnavailableException('Checkpoint creation requires a v2 runner')
    }
    const environment = boxEnvironment(selected)
    const box = Object.assign(new Box(selected.environment.region, name), environment, {
      memoryMib: memoryMibOf(selected.environment),
      organizationId: organization.id,
      runnerId: runner.id,
      // One frozen result schedules the Runner, is persisted and builds the import job.
      networkRateLimit: networkRateLimit ?? null,
      state: BoxState.RESTORING,
      desiredState: BoxDesiredState.STARTED,
      pending: true,
    })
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
          if (!currentCheckpoint || currentCheckpoint.state !== 'ready' || !currentCheckpoint.archive) {
            throw new ConflictException('Checkpoint is not ready')
          }
          checkpoint = currentCheckpoint
          // The Runner was picked for one policy. A snapshot that was replaced
          // since would restore under another, so nothing is scheduled.
          if (!sameNetworkInputs(checkpoint.environment, selected.environment)) {
            throw new ConflictException('Checkpoint changed during recovery')
          }
          const currentRunner = await manager.findOne(Runner, {
            where: { id: runner.id },
            lock: { mode: 'pessimistic_read' },
          })
          this.assertRunner(currentRunner, checkpoint, networkRateLimit)
        },
        async (manager) => {
          job = await this.schedule(manager, checkpoint, box, manager.create(BoxCheckpointState, { boxId: box.id }))
          await manager.save(Box, box)
        },
      )
      await this.jobs.notifyRunner(job!.runnerId, job!.id)
      return created
    }
    try {
      const created = name === undefined ? await persistWithGeneratedBoxName(box.id, persist) : await persist(name)
      this.eventEmitter
        .emitAsync(BoxEvents.CREATED, new BoxCreatedEvent(created))
        .catch((error) => this.logger.error('Failed to emit BoxCreatedEvent', error))
      return created
    } catch (error) {
      if (name !== undefined && isBoxNameConflict(error)) {
        throw new ConflictException({ message: 'Box name already exists', code: 'already_exists' })
      }
      if (error?.code === '23505' || error instanceof JobConflictError) {
        throw new ServiceUnavailableException('Could not schedule checkpoint recovery, please retry')
      }
      throw error
    }
  }

  private async admit(
    organization: Organization,
    key: string,
  ): Promise<{ checkpoint: Checkpoint; networkRateLimit: BoxNetworkRateLimit | undefined }> {
    this.checkpoints.assertEnabled()
    this.organizations.assertOrganizationIsNotSuspended(organization)
    const checkpoint = await this.checkpoints.get(organization.id, key)
    if (checkpoint.kind === 'full') this.checkpoints.assertMemoryEnabled()
    if (checkpoint.state !== 'ready') throw new ConflictException('Checkpoint is not ready')
    this.assertCheckpointMetadata(checkpoint)
    if (checkpoint.environment.outboundProxy && checkpoint.kind !== 'disk')
      throw new ConflictException('Proxy restore requires a disk checkpoint')
    const limits = await this.limits.resolve(organization, { forCreation: true })
    assertWithinPerBoxLimits(
      checkpoint.environment.cpu,
      memoryGiBOf(checkpoint.environment),
      checkpoint.environment.disk,
      limits,
    )
    // Only the caller's own bandwidth survives a snapshot; bursts and Phase 2
    // values follow the policy of today. A lowered ceiling caps this restore.
    const networkRateLimit = resolveRestoredNetworkRateLimit(
      checkpoint.environment.networkRateLimitRequested,
      checkpoint.environment.outboundEnabled,
      limits,
    )
    await this.images.assert(organization, upstreamRefOf(checkpoint.environment.image))
    return { checkpoint, networkRateLimit }
  }

  private assertCheckpointMetadata(checkpoint: Checkpoint): void {
    if (!checkpoint.archive) {
      this.logger.error(`Ready Checkpoint ${checkpoint.id} is missing its archive`)
      throw new InternalServerErrorException('Checkpoint metadata is incomplete')
    }
    if (!checkpoint.environment?.image) {
      this.logger.error(`Ready Checkpoint ${checkpoint.id} is missing its OCI image`)
      throw new InternalServerErrorException('Checkpoint has no OCI image')
    }
  }

  private assertRunner(
    runner: Runner | null,
    checkpoint: Checkpoint,
    networkRateLimit: BoxNetworkRateLimit | undefined,
  ): asserts runner is Runner {
    const env = checkpoint.environment
    if (
      !runner ||
      (env.outboundProxy && (checkpoint.kind !== 'disk' || !readyForProxy(runner))) ||
      (networkRateLimit && !supportsNetworkRateLimit(runner)) ||
      runner.state !== RunnerState.READY ||
      runner.apiVersion !== '2' ||
      (requiresExtendedOutbound(env) && !supportsExtendedOutbound(runner, env)) ||
      runner.draining ||
      runner.unschedulable ||
      (checkpoint.kind === 'full' && !runner.capabilities?.includes('memory_checkpoint')) ||
      (checkpoint.kind === 'full' &&
        checkpoint.sourceCpuFingerprint &&
        runner.cpuFingerprint !== checkpoint.sourceCpuFingerprint) ||
      runner.region !== env.region ||
      runner.class !== env.class ||
      (env.privileged && !runner.supportsPrivileged) ||
      env.cpu > runner.cpu ||
      memoryGiBOf(env) > runner.memoryGiB ||
      env.disk > runner.diskGiB ||
      env.gpu > (runner.gpu ?? 0)
    )
      throw new ServiceUnavailableException({
        message: 'Target runner cannot accept the checkpoint configuration',
        code: 'upstream_unavailable',
      })
  }

  private async schedule(
    manager: EntityManager,
    checkpoint: Checkpoint,
    box: Box,
    checkpointState: BoxCheckpointState,
  ): Promise<Job> {
    const environment = boxEnvironment(checkpoint)
    const operation = manager.create(CheckpointOperation, {
      id: randomUUID(),
      organizationId: box.organizationId,
      checkpointId: checkpoint.id,
      boxId: box.id,
      runnerId: box.runnerId,
      sequence: checkpointState.sequence + 1,
      mode: 'create',
      environment,
      platformEnv: {
        BOXLITE_BOX_ID: box.id,
        BOXLITE_ORGANIZATION_ID: box.organizationId,
        BOXLITE_REGION_ID: box.region,
      },
      nativeId: null,
    })
    const job = await this.jobs.createJob(manager, JobType.IMPORT_CHECKPOINT, box.runnerId!, ResourceType.BOX, box.id, {
      ...outboundJobFields(checkpoint.environment),
      ...networkRateLimitJobFields(box.networkRateLimit?.effective),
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
