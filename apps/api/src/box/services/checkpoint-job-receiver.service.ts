// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { restoreBinding } from '../outbound-proxy/proxy-disk'
import { Injectable, Logger, Optional } from '@nestjs/common'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { Cron, CronExpression } from '@nestjs/schedule'
import { DataSource } from 'typeorm'
import { v5 } from 'uuid'
import { recordBusinessEvent } from '../../common/utils/business-event.util'
import { InjectRedis } from '@nestjs-modules/ioredis'
import { Redis } from 'ioredis'
import { validateArchive } from '../utils/checkpoint-archive'
import { Checkpoint } from '../entities/checkpoint.entity'
import { Job } from '../entities/job.entity'
import { Box } from '../entities/box.entity'
import { outboundJobFields } from '../utils/extended-outbound'
import { memoryMibOf } from '../utils/memory-allocation'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { CheckpointOperation } from '../entities/checkpoint-operation.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxEvents } from '../constants/box-events.constants'
import { BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import { JobStatus } from '../enums/job-status.enum'
import { JobType } from '../enums/job-type.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { BoxLookupCacheInvalidationService } from './box-lookup-cache-invalidation.service'
import { runnerJobQueueKey } from '../constants/runner-job-queue'
import { recordBoxJobOutcome } from '../utils/box-business-event.util'
import { BOX_MONOTONIC_UPDATED_AT_SQL, EXEC_SNAPSHOT_PROJECTION } from '../utils/box-monotonic-updated-at'
import { failureCodeOf, sanitizeBoxError } from '../utils/sanitize-error.util'

/** Both arms are capped per tick so a flood of stuck rows cannot grow without bound. */
const RECONCILE_BATCH = 100
const MAX_CHECKPOINT_ERROR_SUMMARY_LENGTH = 240

function redactCheckpointErrorSummary(raw: string | null | undefined): string | null {
  if (!raw) return null
  const reason = sanitizeBoxError(raw).errorReason
  if (typeof reason !== 'string') return null
  const redacted = reason
    .replace(/\b(authorization)\s*[:=]\s*(?:(?:bearer|basic|token)\s+)?(?:"[^"]*"|'[^']*'|[^\s,;]+)/gi, '$1=[redacted]')
    .replace(
      /\b(arc_?path|archive|bucket|key|object|path|token|secret|password)\s*[:=]\s*(?:"[^"]*"|'[^']*'|[^\s,;]+)/gi,
      '$1=[redacted]',
    )
    .replace(/\b(upload|download)\s+[^\s"']+\s+to\s+[^\s"']+/gi, '$1 [redacted] to [redacted]')
    .replace(/\b(?:s3|gs|https?|file):\/\/[^\s"'<>]+/gi, '[redacted-uri]')
    .replace(/(?<![\w.-])\/(?:[\w.@+-]+\/)+[\w.@+-]*/g, '[redacted-path]')
    .replace(/(?<![\w.-])\/[\w.-]+\.[\w.-]+/g, '[redacted-path]')
    .replace(/\s+/g, ' ')
    .trim()
  if (!redacted) return null
  return redacted.length > MAX_CHECKPOINT_ERROR_SUMMARY_LENGTH
    ? redacted.slice(0, MAX_CHECKPOINT_ERROR_SUMMARY_LENGTH)
    : redacted
}

export function isCheckpointJobType(type: JobType): boolean {
  return type === JobType.EXPORT_CHECKPOINT || type === JobType.UPLOAD_CHECKPOINT || type === JobType.IMPORT_CHECKPOINT
}

@Injectable()
export class CheckpointJobReceiver {
  private readonly logger = new Logger(CheckpointJobReceiver.name)

  constructor(
    private readonly dataSource: DataSource,
    private readonly cache: BoxLookupCacheInvalidationService,
    @Optional() private readonly events: EventEmitter2,
    @InjectRedis() private readonly redis: Redis,
  ) {}

  async handleJobCompletion(notification: Job): Promise<void> {
    if (notification.type === JobType.IMPORT_CHECKPOINT) {
      await this.handleImportCompletion(notification.id)
      return
    }
    let source: Box | null = null
    let boxPendingCleared = false
    let queuedUpload: Job | null = null
    const ready = await this.dataSource.transaction(async (manager) => {
      // The persisted job is authoritative. A delayed caller must not replace
      // current terminal metadata or advance a different checkpoint operation.
      const job = await manager.findOneBy(Job, { id: notification.id })
      if (!job || !isCheckpointJobType(job.type) || ![JobStatus.COMPLETED, JobStatus.FAILED].includes(job.status))
        return
      const checkpoint = await manager.findOne(Checkpoint, {
        where: { activeJobId: job.id, state: 'creating' },
        lock: { mode: 'pessimistic_write' },
      })
      if (!checkpoint || job.runnerId !== checkpoint.sourceRunnerId) return
      const exporting = job.type === JobType.EXPORT_CHECKPOINT
      if (exporting) {
        if (
          job.resourceType !== ResourceType.BOX ||
          job.resourceId !== checkpoint.sourceBoxId ||
          checkpoint.exportJobId !== job.id
        )
          return
        source = await manager.findOne(Box, {
          where: { id: checkpoint.sourceBoxId },
          lock: { mode: 'pessimistic_write' },
        })
        if (source) {
          const checkpointState = await manager.findOne(BoxCheckpointState, {
            where: { boxId: source.id },
            lock: { mode: 'pessimistic_write' },
          })
          if (checkpointState?.activeJobId === job.id) {
            const unchanged =
              source.state === checkpoint.sourceState && String(source.desiredState) === String(checkpoint.sourceState)
            checkpointState.activeJobId = null
            await manager.save(BoxCheckpointState, checkpointState)
            if (unchanged) {
              const stamped = await manager
                .createQueryBuilder()
                .update(Box)
                .set({ pending: false, updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL })
                .where('id = :id', { id: source.id })
                .returning(['updatedAt'])
                .execute()
              source.pending = false
              source.updatedAt = (stamped.raw as Array<{ updatedAt: Date }>)[0]?.updatedAt ?? source.updatedAt
              boxPendingCleared = true
            }
          }
        }
      } else if (job.resourceType !== ResourceType.CHECKPOINT || job.resourceId !== checkpoint.id) return

      const archive = validateArchive(job.getResultMetadata(), checkpoint)
      const unchangedArchive =
        archive &&
        checkpoint.archive &&
        archive.sizeBytes === checkpoint.archive.sizeBytes &&
        archive.sha256 === checkpoint.archive.sha256 &&
        archive.pinnedImage === checkpoint.archive.pinnedImage &&
        archive.kind === (checkpoint.archive.kind ?? 'disk') &&
        archive.memorySizeBytes === checkpoint.archive.memorySizeBytes
      if (job.status === JobStatus.FAILED || !archive || (!exporting && !unchangedArchive)) {
        checkpoint.state = 'failed'
        checkpoint.activeJobId = null
        checkpoint.errorReason =
          job.status === JobStatus.FAILED
            ? `Checkpoint ${exporting ? 'export' : 'upload'} failed`
            : 'Checkpoint job returned invalid archive metadata'
        await manager.save(Checkpoint, checkpoint)
        const sanitized = job.errorMessage ? sanitizeBoxError(job.errorMessage) : null
        const failureCode = sanitized ? (failureCodeOf(sanitized) ?? null) : null
        const errorMessage = redactCheckpointErrorSummary(job.errorMessage)
        this.logger.warn({
          event: 'checkpoint_job_failed',
          checkpointId: checkpoint.id,
          jobId: job.id,
          jobType: job.type,
          runnerId: job.runnerId ?? 'unknown',
          status: job.status,
          errorReason: checkpoint.errorReason,
          failureCode,
          errorMessage,
        })
        return
      }
      if (exporting) {
        checkpoint.archive = archive
        checkpoint.memorySizeBytes = archive.memorySizeBytes ?? null
        const upload = new Job({
          type: JobType.UPLOAD_CHECKPOINT,
          runnerId: checkpoint.sourceRunnerId,
          resourceType: ResourceType.CHECKPOINT,
          resourceId: checkpoint.id,
          payload: JSON.stringify({ ...archive, ...outboundJobFields(checkpoint.environment) }),
        })
        await manager.insert(Job, upload)
        checkpoint.activeJobId = upload.id
        queuedUpload = upload
      } else {
        checkpoint.state = 'ready'
        checkpoint.activeJobId = null
      }
      await manager.save(Checkpoint, checkpoint)
      if (checkpoint.state === 'ready') return { job, checkpoint }
    })
    if (ready)
      this.recordCheckpointUse(
        ready.job,
        ready.checkpoint.organizationId,
        ready.checkpoint.sourceBoxId,
        'archive_ready',
      )
    // Write the pending:false projection through before the runner
    // notification: an await in between (LPUSH) is exactly the window where a
    // concurrent STOP/DELETE write-through would land, and the snapshot guard
    // orders by the committed DB-monotonic timestamps, so the projection must
    // carry the stamp returned by the box write itself.
    // Only the committed pending:false write must reach the snapshot; an
    // unchanged Box row is already represented by whoever wrote it last.
    if (source && boxPendingCleared) {
      await this.cache.invalidateAndWait({
        id: source.id,
        organizationId: source.organizationId,
        name: source.name,
        runnerId: source.runnerId,
        state: source.state,
        desiredState: source.desiredState,
        pending: false,
        autoResume: source.autoResume,
        autoStop: source.autoStop,
        creationAdmission: source.creationAdmission,
        updatedAt: source.updatedAt,
      })
    }
    if (queuedUpload) {
      try {
        await this.redis.lpush(runnerJobQueueKey(queuedUpload.runnerId), queuedUpload.id)
      } catch (error) {
        // The committed job remains discoverable by fallback polling.
        this.logger.warn(`Failed to notify runner about checkpoint upload ${queuedUpload.id}: ${error.message}`)
      }
    }
  }

  // Only committed job receipts supply both the occurrence time and a replay-stable identity.
  private recordCheckpointUse(
    job: Job,
    organizationId: string,
    boxId: string,
    evidence: 'archive_ready' | 'box_restored',
  ): void {
    if (!(job.completedAt instanceof Date) || !Number.isFinite(job.completedAt.getTime())) return
    try {
      recordBusinessEvent({
        name: 'cloud.feature.use',
        outcome: 'success',
        organizationId,
        correlationId: boxId,
        occurredAt: job.completedAt,
        eventId: v5('boxlite:checkpoint:' + evidence + ':' + job.id, v5.URL),
        feature: { name: 'checkpoint', evidence, source: 'api' },
      })
    } catch {
      this.logger.warn('Checkpoint usage capture failed')
    }
  }

  /** Commit only the owned import receipt; report its logical outcome after commit. */
  private async handleImportCompletion(jobId: string): Promise<void> {
    const changed = await this.dataSource.transaction(async (manager) => {
      const job = await manager.findOneBy(Job, { id: jobId, type: JobType.IMPORT_CHECKPOINT })
      if (!job || ![JobStatus.COMPLETED, JobStatus.FAILED].includes(job.status)) return
      const selected = await manager.findOneBy(CheckpointOperation, { jobId, state: 'pending' })
      if (!selected) return
      // Match admission/deletion: checkpoint, target, coordination, operation.
      const checkpoint = await manager.findOne(Checkpoint, {
        where: { id: selected.checkpointId, organizationId: selected.organizationId },
        lock: { mode: 'pessimistic_write' },
      })
      if (!checkpoint || checkpoint.state !== 'ready') return
      const box = await manager.findOne(Box, {
        where: { id: selected.boxId, organizationId: selected.organizationId },
        lock: { mode: 'pessimistic_write' },
      })
      const checkpointState = await manager.findOne(BoxCheckpointState, {
        where: { boxId: selected.boxId },
        lock: { mode: 'pessimistic_write' },
      })
      const operation = await manager.findOne(CheckpointOperation, {
        where: { id: selected.id, jobId, state: 'pending' },
        lock: { mode: 'pessimistic_write' },
      })
      if (
        !operation ||
        !box ||
        !checkpointState ||
        checkpointState.activeJobId !== job.id ||
        checkpointState.sequence !== operation.sequence ||
        box.runnerId !== operation.runnerId ||
        job.runnerId !== operation.runnerId ||
        job.resourceType !== ResourceType.BOX ||
        job.resourceId !== box.id
      )
        return
      if (box.desiredState === BoxDesiredState.DESTROYED) {
        operation.state = 'cancelled'
        await manager.save(CheckpointOperation, operation)
        return
      }
      const result = job.getResultMetadata()
      const accepted =
        job.status === JobStatus.COMPLETED &&
        result?.operationId === operation.id &&
        result?.targetSequence === operation.sequence &&
        typeof result?.nativeId === 'string' &&
        /^[A-Za-z0-9_-]{1,128}$/.test(result.nativeId)
      const previousState = box.state
      let setValues: Record<string, unknown>
      if (accepted) {
        checkpointState.activeJobId = null
        await manager.save(BoxCheckpointState, checkpointState)
        Object.assign(box, operation.environment, {
          memoryMib: memoryMibOf(operation.environment),
          state: BoxState.STOPPED,
          pending: false,
          errorReason: null,
          failureCode: null,
          recoverable: false,
        })
        box.assertValid()
        const invariantChanges = box.enforceInvariants()
        setValues = {
          ...operation.environment,
          memoryMib: memoryMibOf(operation.environment),
          ...invariantChanges,
        }
        operation.state = 'completed'
        operation.nativeId = result.nativeId as string
        if (checkpoint.environment?.outboundProxy)
          await restoreBinding(manager, box, checkpoint, operation.id, operation.sequence, operation.nativeId)
        operation.errorReason = null
      } else {
        // Keep the use reservation and ownership until the Box is deleted.
        // Deliberately no invariant enforcement here: pending must stay true
        // so the failed import keeps its reservation.
        operation.state = 'failed'
        operation.errorReason = 'Checkpoint import failed; delete the Box and create another from the checkpoint'
        box.state = BoxState.ERROR
        box.errorReason = operation.errorReason
        box.failureCode =
          job.status === JobStatus.FAILED ? (failureCodeOf(sanitizeBoxError(job.errorMessage)) ?? null) : null
        box.recoverable = false
        setValues = {}
      }
      // One statement instead of save()+re-stamp: save() would first overwrite
      // the row's monotonic watermark with a client clock and the follow-up
      // GREATEST floor would then read that clobbered value.
      setValues = {
        ...setValues,
        state: box.state,
        pending: box.pending,
        errorReason: box.errorReason,
        failureCode: box.failureCode,
        recoverable: box.recoverable,
      }
      for (const key of Object.keys(setValues)) {
        if (setValues[key] === undefined) delete setValues[key]
      }
      const stamped = await manager
        .createQueryBuilder()
        .update(Box)
        .set({ ...setValues, updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL } as never)
        .where('id = :id', { id: box.id })
        .returning(EXEC_SNAPSHOT_PROJECTION)
        .execute()
      const stampedRow = stamped.raw?.[0] as Partial<Box> | undefined
      if (stampedRow) Object.assign(box, stampedRow)
      await manager.save(CheckpointOperation, operation)
      return { box, previousState, outcome: accepted ? JobStatus.COMPLETED : JobStatus.FAILED, job }
    })
    if (changed) {
      recordBoxJobOutcome('box.create', changed.outcome, changed.box, changed.job)
      if (changed.outcome === JobStatus.COMPLETED)
        this.recordCheckpointUse(changed.job, changed.box.organizationId, changed.box.id, 'box_restored')
      await this.cache.invalidateAndWait({
        id: changed.box.id,
        organizationId: changed.box.organizationId,
        name: changed.box.name,
        runnerId: changed.box.runnerId,
        state: changed.box.state,
        desiredState: changed.box.desiredState,
        pending: changed.box.pending,
        autoResume: changed.box.autoResume,
        autoStop: changed.box.autoStop,
        creationAdmission: changed.box.creationAdmission,
        updatedAt: changed.box.updatedAt,
      })
      if (changed.previousState !== changed.box.state)
        this.events?.emit(
          BoxEvents.STATE_UPDATED,
          new BoxStateUpdatedEvent(changed.box, changed.previousState, changed.box.state, {
            reason: changed.outcome === JobStatus.COMPLETED ? 'checkpoint_restored' : 'checkpoint_import_failed',
          }),
        )
    }
  }

  // JobService persists terminal status before delivering its callback. Replay
  // those durable results after a lost callback or API restart; ownership
  // changes in the transaction make concurrent cron/callback delivery harmless.
  //
  // The sweep drives from the small pending sides instead of the job table:
  // checkpoint_active_job_key and checkpoint_operation_job_key pin one row per
  // job, so with checkpoint_creating_job_idx and
  // checkpoint_operation_pending_job_idx in place each arm below reads a
  // handful of index entries and probes the job primary key. Driving from the
  // job side — the previous LEFT JOIN over both tables — cannot reorder a
  // filter that ORs across two LEFT JOINs, so it walked every COMPLETED/FAILED
  // job every tick while almost always reading zero rows.
  @Cron(CronExpression.EVERY_10_SECONDS, { name: 'checkpoint-job-reconciliation' })
  async reconcile(): Promise<void> {
    const statuses = [JobStatus.COMPLETED, JobStatus.FAILED]
    const jobs = await this.reconcileCandidates(statuses, RECONCILE_BATCH)
    for (const job of jobs) {
      try {
        await this.handleJobCompletion(job)
      } catch (error) {
        this.logger.error(`Could not reconcile checkpoint job ${job.id}`, error)
      }
    }
  }

  /** Terminal checkpoint jobs whose checkpoint capture or checkpoint use never received the completion callback. */
  private async reconcileCandidates(statuses: JobStatus[], limit: number): Promise<Job[]> {
    const jobRepository = this.dataSource.getRepository(Job)
    const capturing = await jobRepository
      .createQueryBuilder('job')
      .innerJoin(Checkpoint, 'checkpoint', 'checkpoint."activeJobId" = job.id')
      .where('checkpoint.state = :captureState', { captureState: 'creating' })
      .andWhere('job.status IN (:...statuses)', { statuses })
      .orderBy('job.completedAt', 'ASC')
      .limit(limit)
      .getMany()
    const using = await jobRepository
      .createQueryBuilder('job')
      .innerJoin(CheckpointOperation, 'operation', 'operation."jobId" = job.id')
      .where('operation.state = :useState', { useState: 'pending' })
      .andWhere('job.status IN (:...statuses)', { statuses })
      .orderBy('job.completedAt', 'ASC')
      .limit(limit)
      .getMany()
    const merged: Job[] = []
    const seen = new Set<string>()
    for (const job of [...capturing, ...using]) {
      if (!seen.has(job.id)) {
        seen.add(job.id)
        merged.push(job)
      }
    }
    return merged
      .sort(
        (a, b) =>
          (a.completedAt?.getTime() ?? Number.POSITIVE_INFINITY) -
          (b.completedAt?.getTime() ?? Number.POSITIVE_INFINITY),
      )
      .slice(0, limit)
  }
}
