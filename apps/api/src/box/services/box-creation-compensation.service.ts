import { Injectable, Logger } from '@nestjs/common'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { In } from 'typeorm'
import { Cron, CronExpression } from '@nestjs/schedule'
import { metrics } from '@opentelemetry/api'
import { trackFlight, waitForFlight } from '../../common/utils/singleflight.util'
import { BoxRepository } from '../repositories/box.repository'
import { BoxConflictError } from '../errors/box-conflict.error'
import { Box } from '../entities/box.entity'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxEvents } from '../constants/box-events.constants'
import { BoxDestroyedEvent } from '../events/box-destroyed.event'
import { RedisLockProvider, withRedisLockLease } from '../common/redis-lock.provider'
import { Job } from '../entities/job.entity'
import { JobStatus } from '../enums/job-status.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { BoxCreationQuotaService } from './box-creation-quota.service'

/** Row-lock wait budget for the compensation destroy, mirroring the
 * repository's own per-statement lock_timeout discipline. */
const COMPENSATION_LOCK_TIMEOUT_MS = 5000

/** States whose transition to DESTROYED is refused by
 * validateDesiredStateTransition; compensation marks them errored instead of
 * stranding the row. */
const COMPENSATION_INTERMEDIATE_STATES: BoxState[] = [
  BoxState.UNKNOWN,
  BoxState.CREATING,
  BoxState.STARTING,
  BoxState.RESTORING,
  BoxState.STOPPING,
]

/** Rows scanned per reconcile pass. */
const COMPENSATION_SCAN_LIMIT = 100

@Injectable()
export class BoxCreationCompensationService {
  private readonly logger = new Logger(BoxCreationCompensationService.name)
  private readonly tasks = new Map<string, Promise<void>>()
  private readonly queue: Array<{ boxId: string; done: () => void }> = []
  private active = 0
  private rejectedScanCursor?: { updatedAtMicros: string; id: string }
  private readonly rejectedBacklog = metrics.getMeter('boxlite-api').createGauge('box_creation_rejected_backlog')
  private readonly oldestRejectedAge = metrics
    .getMeter('boxlite-api')
    .createGauge('box_creation_oldest_rejected_age_seconds')

  constructor(
    private readonly boxRepository: BoxRepository,
    private readonly eventEmitter: EventEmitter2,
    private readonly redisLockProvider: RedisLockProvider,
    private readonly creationQuota: BoxCreationQuotaService,
  ) {}

  request(boxId: string): Promise<void> {
    const existing = this.tasks.get(boxId)
    if (existing) return existing
    if (this.queue.length >= 128) {
      this.logger.warn(`Deferring compensation for ${boxId} because the local queue is full`)
      return Promise.resolve()
    }

    const task = new Promise<void>((resolve) => {
      this.queue.push({ boxId, done: resolve })
      this.drain()
    }).finally(() => this.tasks.delete(boxId))
    this.tasks.set(boxId, task)
    return trackFlight(task)
  }

  onCreateSettled(boxId: string, delivery: 'async' | 'awaited' = 'async'): Promise<void> {
    if (delivery === 'awaited') {
      const existing = this.tasks.get(boxId)
      if (existing) return waitForFlight('box.creation_compensation_sf_wait', existing)
    }
    return this.request(boxId)
  }

  private drain(): void {
    while (this.active < 16 && this.queue.length) {
      const item = this.queue.shift()!
      this.active++
      void this.compensate(item.boxId)
        .catch((error) => this.logger.error(`Failed to compensate rejected Box ${item.boxId}: ${error}`))
        .finally(() => {
          this.active--
          item.done()
          this.drain()
        })
    }
  }

  private async compensate(boxId: string): Promise<void> {
    const box = await this.boxRepository.findOne({ where: { id: boxId } })
    if (!box || box.creationAdmission !== BoxCreationAdmission.REJECTED) return
    const activeJob = await this.boxRepository.manager.getRepository(Job).exists({
      where: {
        resourceType: ResourceType.BOX,
        resourceId: box.id,
        status: In([JobStatus.PENDING, JobStatus.IN_PROGRESS]),
      },
    })
    // Any in-flight lifecycle job owns the box's transition — create, start,
    // checkpoint restore, stop, destroy — so compensation waits for it to
    // settle. With no job at all, an intermediate state is an orphaned
    // transition (dispatch lost to a process exit or a failed dispatch): the
    // rejection stands and the box must be destroyed rather than waited on.
    if (activeJob) return
    // An already-destroyed row must not re-run the soft delete:
    // getSoftDeleteUpdate mints a fresh name each pass and would grow the
    // unique (organizationId, name) index until PostgreSQL refuses the row.
    if (box.state === BoxState.DESTROYED) return
    if (box.desiredState === BoxDesiredState.DESTROYED) {
      // The soft delete already committed and the destroy job owns the rest;
      // re-emit so downstream cleanup that missed the first event still runs.
      this.eventEmitter.emit(BoxEvents.DESTROYED, new BoxDestroyedEvent(box))
      return
    }

    const updateData = Box.getSoftDeleteUpdate(box)
    if (COMPENSATION_INTERMEDIATE_STATES.includes(box.state)) {
      // validateDesiredStateTransition refuses DESTROYED from these states, so
      // the soft delete alone would fail assertValid and strand the row; an
      // unadmitted box never served the tenant, so record the failure on the
      // row (as deleteCheckpointTarget does) and let the destroy proceed.
      updateData.state = BoxState.ERROR
      updateData.recoverable = false
      updateData.failureCode = null
    }
    const updated = await this.boxRepository.updateWhere(box.id, {
      updateData,
      onLocked: async (tx, current) => {
        // A boot can reserve a Job between the scan and this lock.
        if (current.creationAdmission !== BoxCreationAdmission.REJECTED) throw new BoxConflictError()
        const pending = await tx.query(
          `SELECT 1 FROM job WHERE "resourceType"='BOX' AND "resourceId"=$1 AND "completedAt" IS NULL LIMIT 1`,
          [current.id],
        )
        if (pending.length) throw new BoxConflictError()
      },
      // Pin the desired state the scan read: the soft delete flips it to
      // DESTROYED, so a second pass that read the row before the first commit
      // matches nothing here and exits as a BoxConflictError instead of
      // minting a second soft-delete name.
      whereCondition: { pending: box.pending, state: box.state, desiredState: box.desiredState },
      lockTimeoutMs: COMPENSATION_LOCK_TIMEOUT_MS,
    })
    this.eventEmitter.emit(BoxEvents.DESTROYED, new BoxDestroyedEvent(updated))
  }

  @Cron(CronExpression.EVERY_10_SECONDS, { name: 'box-creation-compensation', waitForCompletion: true })
  async reconcile(): Promise<void> {
    // This worker keeps running regardless of the feature switches: an
    // emergency rollback must not strand in-flight pending/rejected rows, and
    // the quota release below no-ops safely once the quota keys are gone.
    const lease = await this.redisLockProvider.acquireLease('box-creation-compensation', 60)
    if (!lease) return
    await withRedisLockLease(lease, async (signal) => {
      const expired = await this.boxRepository.findExpiredPendingAdmission(new Date(Date.now() - 5 * 60 * 1000))
      for (const box of expired) {
        signal.throwIfAborted()
        try {
          await this.boxRepository.transitionCreationAdmission(
            box.id,
            BoxCreationAdmission.PENDING,
            BoxCreationAdmission.REJECTED,
            'Commercial admission did not complete',
          )
          if (this.creationQuota.enabled) {
            await this.creationQuota.releaseExisting(box.organizationId, box.id)
          }
          await this.request(box.id)
        } catch (error) {
          this.logger.warn(`Failed to expire speculative Box ${box.id}: ${error}`)
        }
      }

      // Rotate the scan window: rows that cannot be cleaned yet must not hide
      // newer rejections behind the oldest-first page. The lease guarantees a
      // single scanner, so an in-process cursor is enough. The cursor is the
      // raw microsecond timestamp the repository returned — re-hydrating it
      // through a JS Date would truncate it and replay the same page.
      const atHead = this.rejectedScanCursor === undefined
      const { boxes: rejected, cursor } = await this.boxRepository.findRejectedForCompensation(
        COMPENSATION_SCAN_LIMIT,
        this.rejectedScanCursor,
      )
      if (rejected.length > 0) this.rejectedScanCursor = cursor
      if (rejected.length < COMPENSATION_SCAN_LIMIT) this.rejectedScanCursor = undefined
      this.rejectedBacklog.record(await this.boxRepository.countRejectedForCompensation())
      if (atHead) {
        // A metric in whole seconds; the hydrated millisecond Date is precise enough.
        const oldest = rejected[0]?.creationAdmissionUpdatedAt
        this.oldestRejectedAge.record(oldest ? Math.max(0, (Date.now() - oldest.getTime()) / 1000) : 0)
      }
      await Promise.all(rejected.map((box) => this.request(box.id)))
    })
  }
}
