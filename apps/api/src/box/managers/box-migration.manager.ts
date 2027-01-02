// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { stoppedBinding } from '../outbound-proxy/proxy-disk'
import { readyForProxy, supportsProxy } from '../utils/proxy-runner'
import { Injectable, Logger, OnApplicationShutdown } from '@nestjs/common'
import { OnEvent } from '@nestjs/event-emitter'
import { BoxEvents } from '../constants/box-events.constants'
import { Cron, CronExpression } from '@nestjs/schedule'
import { randomUUID } from 'node:crypto'
import { isDeepStrictEqual } from 'node:util'
import {
  DataSource,
  EntityManager,
  FindOptionsWhere,
  In,
  IsNull,
  LessThanOrEqual,
  MoreThanOrEqual,
  Not,
  Raw,
} from 'typeorm'
import { setTimeout } from 'timers/promises'
import { TrackJobExecution } from '../../common/decorators/track-job-execution.decorator'
import { TrackableJobExecutions } from '../../common/interfaces/trackable-job-executions'
import { TypedConfigService } from '../../config/typed-config.service'
import { Box } from '../entities/box.entity'
import { outboundJobFields } from '../utils/extended-outbound'
import { BoxMigration } from '../entities/box-migration.entity'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { Job } from '../entities/job.entity'
import { Runner } from '../entities/runner.entity'
import { BoxMigrationState as State } from '../enums/box-migration-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { JobStatus } from '../enums/job-status.enum'
import { JobType } from '../enums/job-type.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { JobService } from '../services/job.service'
import { RunnerService } from '../services/runner.service'
import { BoxMigrationJobReceiver } from '../services/box-migration-job-receiver.service'
import { FilestoreInstanceResolver } from '../services/filestore-instance.resolver'
import { checkpointPlatformEnv } from '../utils/checkpoint-archive'
import { migrationBindings, MigrationBindings, ownsMigrationVolumes } from '../utils/migration-bindings'
import {
  AGENT_BLOCK,
  CAPTURE_BLOCK,
  MIGRATION_CAPABILITY,
  PROBE_RETRY_MS,
  canReceive,
  exportBlockReason,
  lockMigration,
  migrationAgentTarget,
  migrationTargets,
  pruneMigrationProbes,
  restoreRequest,
  supportsMigration,
} from '../utils/runner-migration'

const NO_TARGET = 'No compatible target runner'
const TRANSFER_BUSY = 'Waiting for migration capacity on the runner'

interface Dispatch {
  type: JobType
  runnerId: string
  payload: Record<string, unknown>
}

@Injectable()
export class BoxMigrationManager implements TrackableJobExecutions, OnApplicationShutdown {
  activeJobs = new Set<string>()
  private readonly logger = new Logger(BoxMigrationManager.name)

  constructor(
    private readonly dataSource: DataSource,
    private readonly runnerService: RunnerService,
    private readonly jobService: JobService,
    private readonly receiver: BoxMigrationJobReceiver,
    private readonly config: TypedConfigService,
    private readonly filestore: FilestoreInstanceResolver,
  ) {}

  async onApplicationShutdown() {
    while (this.activeJobs.size) await setTimeout(1000)
  }

  @OnEvent(BoxEvents.MIGRATION_OPENED)
  @TrackJobExecution()
  async submitStoppedBox(boxId: string) {
    const row = await this.dataSource.getRepository(BoxMigration).findOne({
      where: { boxId, state: State.PENDING_EXPORT },
      relations: { box: true },
      loadEagerRelations: false,
    })
    if (row && !row.activeJobId) await this.advance(row)
  }

  @Cron(CronExpression.EVERY_10_SECONDS, { name: 'box-migration-submit', waitForCompletion: true })
  @TrackJobExecution()
  async submitMigrationJobs() {
    // Filter before LIMIT and before the per-Box target lookup. Receipts,
    // pinned retries and cancellations of real captures stay on the fast path.
    const state = In([State.PENDING_EXPORT, State.PENDING_IMPORT])
    await this.sweep([
      { state, blockReason: IsNull() },
      { state: State.PENDING_EXPORT, blockReason: TRANSFER_BUSY },
      { state, checkedAt: LessThanOrEqual(new Date(Date.now() - 60_000)) },
      { state: State.PENDING_EXPORT, exportJobId: Not(IsNull()) },
      { state: State.PENDING_IMPORT, blockReason: Not(In([NO_TARGET, AGENT_BLOCK])) },
    ])
  }

  @Cron(CronExpression.EVERY_MINUTE, { name: 'box-migration-rollback-submit' })
  @TrackJobExecution()
  async submitRollbackJobs() {
    await this.sweep([{ state: In([State.PENDING_ROLLBACK, State.PENDING_DISCARD_EXPORTED]) }])
  }

  private async sweep(where: FindOptionsWhere<BoxMigration>[]) {
    const rows = await this.dataSource.getRepository(BoxMigration).find({
      where,
      relations: { box: true },
      loadEagerRelations: false,
      order: { checkedAt: 'ASC', boxId: 'ASC' },
      take: 100,
    })
    for (const row of rows) {
      try {
        await this.advance(row)
      } catch (error) {
        this.logger.error(`Migration ${row.operationId} for Box ${row.boxId} could not advance`, error)
      }
    }
  }

  private async fullRunners(em: EntityManager, ids: string[]): Promise<Set<string>> {
    // Probes use the same job types but never own a migration's active job.
    const rows = await em.query<{ runnerId: string }[]>(
      `SELECT j."runnerId" FROM job j
       JOIN box_migration m ON m."boxId" = j."resourceId" AND m."activeJobId" = j.id
       WHERE j."runnerId" = ANY($1::varchar[]) AND j."resourceType" = 'BACKUP'
         AND j.type IN ('EXPORT_BOX', 'IMPORT_BOX') AND j.status IN ('PENDING', 'IN_PROGRESS')
       GROUP BY j."runnerId" HAVING count(*) >= $2`,
      [ids, this.config.get('maxConcurrentMigrationsPerRunner')],
    )
    return new Set(rows.map((row) => row.runnerId))
  }

  private async admitTransfer(em: EntityManager, m: BoxMigration, runnerId: string): Promise<boolean> {
    const [lock] = await em.query<{ acquired: boolean }[]>(
      'SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0)) AS acquired',
      [`migration-dispatch:${runnerId}`],
    )
    // A separate READ COMMITTED statement sees the previous dispatcher's commit.
    if (lock.acquired && !(await this.fullRunners(em, [runnerId])).has(runnerId)) return true
    m.blockReason = TRANSFER_BUSY
    return false
  }

  private async chooseTarget(row: BoxMigration, runners: Runner[]): Promise<string | null> {
    if (runners.length < 2) return runners[0]?.id ?? null
    // Skip recently reclaimed targets for this Box version. Looking back at
    // most N - 1 cleanups leaves at least one of the N candidates available.
    const reclaimed = await this.dataSource.getRepository(Job).find({
      select: { runnerId: true },
      where: {
        resourceType: ResourceType.BACKUP,
        resourceId: row.boxId,
        runnerId: In(runners.map((runner) => runner.id)),
        type: JobType.ROLLBACK_IMPORT_BOX,
        status: JobStatus.COMPLETED,
        createdAt: MoreThanOrEqual(row.updatedAt),
      },
      order: { createdAt: 'DESC' },
      take: runners.length - 1,
    })
    const recent = new Set(reclaimed.map((job) => job.runnerId))
    return runners.find((runner) => !recent.has(runner.id))?.id ?? null
  }

  private async failUnclaimed(em: EntityManager, id: string, reason: string) {
    // Polling competes for the same PENDING row. Only the winner may change ownership.
    const result = await em.update(
      Job,
      { id, status: JobStatus.PENDING, startedAt: IsNull() },
      { status: JobStatus.FAILED, completedAt: new Date(), errorMessage: reason },
    )
    return !!result.affected
  }

  private async releaseUnclaimed(em: EntityManager, m: BoxMigration, box: Box, job: Job, undisturbed: boolean) {
    if (job.status !== JobStatus.PENDING || job.startedAt) return false
    if (job.type === JobType.EXPORT_BOX) {
      if (
        m.state !== State.PENDING_EXPORT ||
        m.exportJobId !== job.id ||
        m.sourceRunnerId !== job.runnerId ||
        job.getPayload()?.checkpointId !== m.operationId
      )
        return false
      const source = await em.findOneBy(Runner, { id: m.sourceRunnerId })
      if (undisturbed && source?.draining) {
        if (!supportsMigration(source)) m.blockReason = CAPTURE_BLOCK
        return false
      }
      const reason = undisturbed ? 'Drain canceled before export was claimed' : 'Box changed before export was claimed'
      if (!(await this.failUnclaimed(em, job.id, reason))) return false
      // The source never received this capture. There is no archive to roll back.
      await em.delete(BoxMigration, m.boxId)
      return true
    }

    // A previous import may have committed on the target before its response was lost.
    if (
      m.state !== State.PENDING_IMPORT ||
      job.type !== JobType.IMPORT_BOX ||
      job.runnerId !== m.runnerId ||
      job.getPayload()?.operationId !== m.operationId
    )
      return false
    const target = await em.findOneBy(Runner, { id: job.runnerId })
    if (undisturbed && canReceive(box, target)) return false

    const prior = await em.existsBy(Job, {
      id: Not(job.id),
      type: JobType.IMPORT_BOX,
      runnerId: job.runnerId,
      resourceType: ResourceType.BACKUP,
      resourceId: m.boxId,
      payload: Raw((column) => `CAST(${column} AS jsonb) ->> 'operationId' = :operation`, { operation: m.operationId }),
    })
    if (prior) return false

    const reason = undisturbed
      ? 'Target became ineligible before the first import was claimed'
      : 'Box changed before the first import was claimed'
    if (!(await this.failUnclaimed(em, job.id, reason))) return false
    m.runnerId = null
    m.activeJobId = null
    m.blockReason = reason
    m.state = State.PENDING_ROLLBACK
    await em.save(BoxMigration, m)
    return true
  }

  private async advance(row: BoxMigration) {
    const bindings =
      row.box && !row.activeJobId && (row.state === State.PENDING_EXPORT || row.state === State.PENDING_IMPORT)
        ? await migrationBindings(this.dataSource.manager, row.box, this.config, this.filestore)
        : undefined
    // Scheduling uses its own repository connection. Resolve candidates before
    // opening the transaction, then recheck the chosen runner under its lock.
    let candidates: string[] = []
    let busy: string[] = []
    if (!row.activeJobId && !row.runnerId && row.state === State.PENDING_IMPORT && row.box) {
      let runners = await this.runnerService.findAvailableRunners(migrationTargets(row.box))
      if (runners.length > 1) {
        const full = await this.fullRunners(
          this.dataSource.manager,
          runners.map((runner) => runner.id),
        )
        const available = runners.filter((runner) => !full.has(runner.id))
        if (available.length) {
          busy = runners.map((runner) => runner.id).filter((id) => full.has(id))
          runners = available
        }
      }
      const preferred = await this.chooseTarget(row, runners)
      if (preferred) candidates = [preferred, ...runners.map((r) => r.id).filter((id) => id !== preferred)]
    }
    const next = await this.dataSource.transaction('READ COMMITTED', async (em) => {
      const locked = await lockMigration(em, row.boxId, 'skip_locked')
      if (!locked || locked.migration.operationId !== row.operationId || locked.migration.state !== row.state) return
      const { box, migration: m, undisturbed } = locked
      // A staggered replica may already have checked this same snapshot
      // while candidate selection was in progress outside the transaction.
      if (m.checkedAt?.getTime() !== row.checkedAt?.getTime()) return
      m.checkedAt = new Date()
      if (m.activeJobId) {
        const receipt = await em.findOneByOrFail(Job, { id: m.activeJobId })
        // A pending capture can become claimable again, or be claimed
        // between scans. Only clear the temporary capability warning.
        if (m.state === State.PENDING_EXPORT && m.blockReason === CAPTURE_BLOCK) m.blockReason = null
        if (await this.releaseUnclaimed(em, m, box, receipt, undisturbed)) return
        await em.update(BoxMigration, m.boxId, { checkedAt: m.checkedAt, blockReason: m.blockReason })
        return { receipt }
      }
      const action = await this.nextAction(em, m, box, undisturbed, { candidates, busy }, bindings)
      if (!action && m.state === State.PENDING_ROLLBACK && !m.arcPath && !m.runnerId) {
        await em.delete(BoxMigration, m.boxId)
        return
      }
      let job: Job
      if (action) {
        job = await this.jobService.createJob(
          em,
          action.type,
          action.runnerId,
          ResourceType.BACKUP,
          box.id,
          action.payload,
        )
        await pruneMigrationProbes(em, job)
        // A probe cannot publish a candidate. Only a restore owns a target sequence.
        if (!action.payload.checkAgentsFor) {
          m.activeJobId = job.id
          if (action.type === JobType.EXPORT_BOX) m.exportJobId = job.id
          if (m.state !== State.PENDING_ROLLBACK) m.blockReason = null
        }
      }
      await em.save(BoxMigration, m)
      return { job }
    })
    if (next?.receipt) await this.receiver.handleJobCompletion(next.receipt, 'skip_locked')
    if (next?.job) await this.jobService.notifyRunner(next.job.runnerId, next.job.id)
  }

  private async nextAction(
    em: EntityManager,
    m: BoxMigration,
    box: Box,
    undisturbed: boolean,
    { candidates, busy }: { candidates: string[]; busy: string[] },
    bindings: MigrationBindings | string | undefined,
  ): Promise<Dispatch | null> {
    const ref = {
      checkpointId: m.operationId,
      exportJobId: m.exportJobId,
      sourceBoxId: box.id,
      arcPath: m.arcPath,
      kind: 'disk',
    }
    if (m.state === State.PENDING_DISCARD_EXPORTED)
      return { type: JobType.DISCARD_EXPORTED_BOX, runnerId: m.sourceRunnerId, payload: ref }
    if (m.state === State.PENDING_ROLLBACK) {
      if (m.runnerId)
        return { type: JobType.ROLLBACK_IMPORT_BOX, runnerId: m.runnerId, payload: restoreRequest(m, box, true) }
      if (m.arcPath) return { type: JobType.ROLLBACK_EXPORT_BOX, runnerId: m.sourceRunnerId, payload: ref }
      return null
    }

    const source = await em.findOne(Runner, { where: { id: m.sourceRunnerId }, lock: { mode: 'pessimistic_read' } })
    // A completed in-flight import is evaluated by the receiver. Every new
    // dispatch, including a retry after failure, still requires a drain.
    if (!undisturbed || !source?.draining) {
      m.state = State.PENDING_ROLLBACK
      return null
    }
    const pin = await stoppedBinding(em, box)
    if (pin && !supportsProxy(source)) {
      m.blockReason = 'Source runner cannot verify proxy ownership'
      return null
    }
    if (typeof bindings === 'string' || !(await ownsMigrationVolumes(em, box))) {
      m.blockReason = typeof bindings === 'string' ? bindings : 'Box volume authorization changed'
      if (m.runnerId) m.state = State.PENDING_ROLLBACK
      return null
    }
    if (m.state === State.PENDING_EXPORT) {
      if (m.exportJobId && !m.arcPath) {
        const prior = await em.findOneBy(Job, { id: m.exportJobId })
        if (!supportsMigration(source)) return null
        const refusal = prior?.getResultMetadata()
        const block =
          refusal?.operationId === m.operationId && prior?.status === JobStatus.FAILED ? refusal.sourceBlock : undefined
        const retryable = block === 'image' || (box.state === BoxState.ERROR && block !== 'mounts')
        if (
          prior?.getPayload()?.capability === MIGRATION_CAPABILITY &&
          (!retryable || !prior.completedAt || Date.now() < prior.completedAt.getTime() + PROBE_RETRY_MS)
        )
          return null
        // Start a fresh capture after cleanup, even when the disk was repaired in place.
        m.operationId = randomUUID()
        m.exportJobId = null
      }
      const prefix = this.config.get('checkpoint.archivePrefix')
      m.blockReason = exportBlockReason(box, source, prefix)
      if (!m.blockReason) {
        if (!(await this.admitTransfer(em, m, m.sourceRunnerId))) return null
        m.arcPath = `${prefix}migrations/${box.organizationId}/${m.operationId}/archive.boxlite`
        return {
          type: JobType.EXPORT_BOX,
          runnerId: m.sourceRunnerId,
          payload: {
            ...ref,
            ...outboundJobFields(box),
            checkpointId: m.operationId,
            exportJobId: null,
            arcPath: m.arcPath,
            capability: MIGRATION_CAPABILITY,
            bindings,
          },
        }
      }
      return null
    }

    if (!m.archive || !m.arcPath || !isDeepStrictEqual(m.archive.bindings, bindings)) {
      m.state = State.PENDING_ROLLBACK
      return null
    }
    if (pin && !m.runnerId && candidates.length) {
      const eligible = await em.findBy(Runner, { id: In(candidates) })
      const ids = new Set(eligible.filter(readyForProxy).map((r) => r.id))
      candidates = candidates.filter((id) => ids.has(id))
    }
    let pinned = m.runnerId ?? candidates[0]
    let probe = false
    let expiresAt: number | undefined
    if (!m.runnerId && (m.archive.requiresAgents || m.archive.requiresImage || bindings) && candidates.length) {
      let check = await migrationAgentTarget(em, box.id, candidates, m.archive.exportJobId, bindings)
      // A busy Runner can still verify its bindings while free targets are in backoff.
      if (check.state === 'wait' && busy.length) {
        const other = await migrationAgentTarget(em, box.id, busy, m.archive.exportJobId, bindings)
        if (other.state !== 'wait' || other.reason !== AGENT_BLOCK) check = other
      }
      m.blockReason = check.reason
      if (check.state === 'wait') return null
      pinned = check.id
      probe = check.state === 'probe'
      if (check.state === 'ready') expiresAt = check.expiresAt
    }
    const target = pinned && (await em.findOne(Runner, { where: { id: pinned }, lock: { mode: 'pessimistic_read' } }))
    if (!canReceive(box, target || null) || (pin && (!target || !readyForProxy(target)))) {
      if (m.runnerId) m.state = State.PENDING_ROLLBACK
      m.blockReason = NO_TARGET
      return null
    }
    if (probe) {
      return {
        type: JobType.IMPORT_BOX,
        runnerId: pinned,
        payload: {
          checkAgentsFor: m.archive.exportJobId,
          requiresAgents: m.archive.requiresAgents,
          restartPin: m.archive.requiresImage ? m.archive.pinnedImage : undefined,
          bindings,
        },
      }
    }
    if (!(await this.admitTransfer(em, m, pinned))) return null
    if (!m.runnerId) {
      const checkpoint =
        (await em.findOneBy(BoxCheckpointState, { boxId: box.id })) ?? em.create(BoxCheckpointState, { boxId: box.id })
      if (checkpoint.activeJobId) {
        m.blockReason = 'Box has an active checkpoint job'
        return null
      }
      if (expiresAt !== undefined && Date.now() >= expiresAt) {
        m.blockReason = 'Destination migration check expired before assignment'
        return null
      }
      m.targetSequence = ++checkpoint.sequence
      await em.save(BoxCheckpointState, checkpoint)
      m.runnerId = pinned
      m.archive.platformEnv = checkpointPlatformEnv(box, this.config.get('boxOtel.endpointUrl'))
    }
    return { type: JobType.IMPORT_BOX, runnerId: m.runnerId, payload: restoreRequest(m, box) }
  }
}
