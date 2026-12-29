/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Logger } from '@nestjs/common'
import { Cron, CronExpression } from '@nestjs/schedule'
import { InjectRepository } from '@nestjs/typeorm'
import { Not, Repository } from 'typeorm'

import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { isDeepStrictEqual } from 'node:util'
import { Runner } from '../entities/runner.entity'
import { Box } from '../entities/box.entity'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { BoxMigration } from '../entities/box-migration.entity'
import { BoxMigrationState } from '../enums/box-migration-state.enum'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { JobType } from '../enums/job-type.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { BoxConflictError } from '../errors/box-conflict.error'
import { Context } from '../../common/context/context'
import { PlatformReason } from '../../common/context/platform-reason.enum'
import { TypedConfigService } from '../../config/typed-config.service'
import { recordBoxRequested } from '../utils/box-business-event.util'
import {
  canReceive,
  MIGRATION_CAPABILITY,
  DRAIN_AFTER_SECONDS,
  exportBlockReason,
  migrationImageChecks,
  migrationAgentTarget,
  pruneMigrationProbes,
  SourceCheck,
  migrationTargets,
} from '../utils/runner-migration'
import { JobService } from './job.service'
import { FilestoreInstanceResolver } from './filestore-instance.resolver'
import { migrationBindings, ownsMigrationVolumes } from '../utils/migration-bindings'
import { RunnerService } from './runner.service'
import { RunnerState } from '../enums/runner-state.enum'
import { BoxRepository } from '../repositories/box.repository'
import { RedisLockProvider } from '../common/redis-lock.provider'
import { LogExecution } from '../../common/decorators/log-execution.decorator'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'

// One name for the loop: the cron entry, the execution log line, and the Redis
// key that keeps two workers off the same tick.
const MARKER_LOOP = 'migration-marker'

// One tick's worth of headroom: long enough that a slow tick keeps its lock to
// the end, short enough that a worker lost mid-tick does not park the loop for
// more than the tick after it.
const MARKER_LOOP_LOCK_TTL_SECONDS = 120

/**
 * Drives boxes off draining runners.
 *
 * Stop completion registers migrations in its own transaction. This sweep
 * catches Boxes already stopped when drain begins, queues idle error Boxes
 * for source verification and retries after rollback.
 */
@Injectable()
export class BoxMigrationService {
  private readonly logger = new Logger(BoxMigrationService.name)

  constructor(
    @InjectRepository(Runner)
    private readonly runnerRepository: Repository<Runner>,
    private readonly boxRepository: BoxRepository,
    private readonly redisLockProvider: RedisLockProvider,
    private readonly runnerService: RunnerService,
    private readonly jobService: JobService,
    private readonly configService: TypedConfigService,
    private readonly filestore: FilestoreInstanceResolver,
  ) {}

  @Cron(CronExpression.EVERY_MINUTE, { name: MARKER_LOOP })
  @LogExecution(MARKER_LOOP)
  @WithInstrumentation()
  private async markBoxesOnDrainingRunners(): Promise<void> {
    // Share a scan across API replicas. Each write still checks the locked Box.
    if (!(await this.redisLockProvider.lock(MARKER_LOOP, MARKER_LOOP_LOCK_TTL_SECONDS))) {
      return
    }

    try {
      const runnerIds = await this.findDrainingRunnerIds()
      if (runnerIds.length === 0) {
        return
      }

      const marked = await this.boxRepository.markParkedBoxesForExport(runnerIds)
      if (marked > 0) {
        this.logger.log(`Marked ${marked} parked boxes on ${runnerIds.length} draining runners for migration`)
      }
      const boxes = await this.longRunningBoxes(runnerIds)
      const checks = await migrationImageChecks(this.runnerRepository.manager, boxes)
      for (const box of boxes) {
        const checked = checks.get(box.id)
        if (checked === 'blocked' || checked === 'mounts' || checked === 'checking') continue
        if (typeof checked === 'object' && 'retryAt' in checked && Date.now() < checked.retryAt) continue
        try {
          await this.stopForDrain(box, checked)
        } catch (error) {
          if (!(error instanceof BoxConflictError)) this.logger.error(`Could not stop Box ${box.id} for drain`, error)
        }
      }
    } catch (error) {
      this.logger.error('Error marking boxes on draining runners for migration', error)
    } finally {
      await this.redisLockProvider.unlock(MARKER_LOOP)
    }
  }

  // The daily usage rollover closes and opens compute periods at the same
  // instant. A gap, disk-only period or missing history cannot prove uptime.
  private longRunningBoxes(runnerIds: string[]): Promise<Box[]> {
    return this.runnerRepository.manager
      .createQueryBuilder(Box, 'b')
      .where('b.runnerId IN (:...runnerIds)', { runnerIds })
      .andWhere({ organizationId: Not(BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) })
      .andWhere({
        state: BoxState.STARTED,
        desiredState: BoxDesiredState.STARTED,
        pending: false,
        creationAdmission: BoxCreationAdmission.ADMITTED,
      })
      .andWhere(
        `(
        SELECT bool_or(p."endAt" IS NULL) AND
          range_agg(tstzrange(p."startAt", p."endAt")) FILTER (WHERE p."endAt" IS NULL OR p."endAt" > p."startAt") @> tstzrange(now() - :seconds * interval '1 second', now())
        FROM (
          SELECT "startAt", "endAt" FROM box_usage_periods
          WHERE "boxId" = b.id AND "organizationId" = b."organizationId"::text AND cpu > 0
          UNION ALL
          SELECT "startAt", "endAt" FROM box_usage_periods_archive
          WHERE "boxId" = b.id AND "organizationId" = b."organizationId"::text AND cpu > 0
            AND "endAt" >= now() - :seconds * interval '1 second'
        ) p
      )`,
        { seconds: DRAIN_AFTER_SECONDS },
      )
      .getMany()
  }

  private async stopForDrain(box: Box, checked?: SourceCheck) {
    const prefix = this.configService.get('checkpoint.archivePrefix')
    if (!prefix) return
    const bindings = await migrationBindings(this.runnerRepository.manager, box, this.configService, this.filestore)
    if (typeof bindings === 'string') return
    // Resolve candidates before taking the single transaction connection.
    const candidates = (await this.runnerService.findAvailableRunners(migrationTargets(box))).filter((r) =>
      canReceive(box, r),
    )
    if (!candidates.length) return
    let targetId = candidates[0].id
    let expiresAt: number | undefined
    const verified =
      typeof checked === 'object' && 'source' in checked && isDeepStrictEqual(checked.bindings, bindings)
        ? checked
        : undefined
    if (!verified || verified.agentsFor) {
      const em = this.runnerRepository.manager
      const source = await em.findOneBy(Runner, { id: box.runnerId })
      if (!source?.draining || exportBlockReason(box, source, prefix)) return
      if ((await em.findOneBy(BoxCheckpointState, { boxId: box.id }))?.activeJobId) return
      if (await em.existsBy(BoxMigration, { boxId: box.id, state: Not(BoxMigrationState.COMPLETED) })) return
      if (verified?.agentsFor) {
        const target = await migrationAgentTarget(
          em,
          box.id,
          candidates.map((r) => r.id),
          verified.agentsFor,
          bindings,
        )
        if (target.state === 'probe') {
          const probe = await this.jobService.createJob(
            null,
            JobType.IMPORT_BOX,
            target.id,
            ResourceType.BACKUP,
            box.id,
            {
              checkAgentsFor: verified.agentsFor,
              requiresAgents: verified.source.agentMounts === 'required',
              restartPin: verified.source.requiresImage ? verified.source.pinnedImage : undefined,
              bindings,
            },
            { boxSnapshot: box },
          )
          await pruneMigrationProbes(em, probe)
        }
        if (target.state !== 'ready') return
        targetId = target.id
        expiresAt = target.expiresAt
      } else {
        const probe = await this.jobService.createJob(
          null,
          JobType.EXPORT_BOX,
          box.runnerId,
          ResourceType.BACKUP,
          box.id,
          { checkImageAt: box.updatedAt.toISOString(), capability: MIGRATION_CAPABILITY, bindings },
          { boxSnapshot: box },
        )
        await pruneMigrationProbes(em, probe)
        return
      }
    }
    const ctx = Context.platform(PlatformReason.RUNNER_DRAIN)
    const cause = { ...ctx, drainStopJobId: '' }
    const stopping = await this.boxRepository.updateWhere(box.id, {
      whereCondition: {
        runnerId: box.runnerId,
        state: BoxState.STARTED,
        desiredState: BoxDesiredState.STARTED,
        pending: false,
        creationAdmission: BoxCreationAdmission.ADMITTED,
      },
      updateData: { state: BoxState.STOPPING, desiredState: BoxDesiredState.STOPPED, pending: true },
      cause,
      onLocked: async (em, current) => {
        if (current.updatedAt.getTime() !== box.updatedAt.getTime()) throw new BoxConflictError()
        if (!(await ownsMigrationVolumes(em, current))) throw new BoxConflictError()
        const lock = { mode: 'pessimistic_read' as const }
        const source = await em.findOne(Runner, { where: { id: current.runnerId }, lock })
        if (!source?.draining || exportBlockReason(current, source, prefix)) throw new BoxConflictError()
        const target = await em.findOne(Runner, { where: { id: targetId }, lock })
        if (
          !target ||
          (expiresAt !== undefined && Date.now() >= expiresAt) ||
          !canReceive(current, target) ||
          target.availabilityScore < this.configService.getOrThrow('runnerScore.thresholds.availability')
        ) {
          throw new BoxConflictError()
        }
        const checkpoint = await em.findOneBy(BoxCheckpointState, { boxId: current.id })
        const migration = await em.findOneBy(BoxMigration, { boxId: current.id })
        if (checkpoint?.activeJobId || (migration && migration.state !== BoxMigrationState.COMPLETED)) {
          throw new BoxConflictError()
        }
        const job = await this.jobService.createJob(em, JobType.STOP_BOX, source.id, ResourceType.BOX, current.id, {
          force: true,
          reason: PlatformReason.RUNNER_DRAIN,
          source: verified.source,
          bindings,
          expiresAt,
        })
        cause.drainStopJobId = job.id
      },
    })
    await this.jobService.notifyRunner(box.runnerId, cause.drainStopJobId)
    recordBoxRequested('box.stop', stopping, ctx)
  }

  /**
   * Runners being emptied, excluding the ones already gone — a decommissioned
   * runner cannot export the box it no longer serves.
   */
  private async findDrainingRunnerIds(): Promise<string[]> {
    const runners = await this.runnerRepository.find({
      where: {
        draining: true,
        state: Not(RunnerState.DECOMMISSIONED),
      },
      select: ['id'],
    })

    return runners.map((runner) => runner.id)
  }
}
