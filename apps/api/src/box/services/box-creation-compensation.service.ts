import { Injectable, Logger, Optional } from '@nestjs/common'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { In } from 'typeorm'
import { Cron, CronExpression } from '@nestjs/schedule'
import { metrics } from '@opentelemetry/api'
import { BoxRepository } from '../repositories/box.repository'
import { Box } from '../entities/box.entity'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxEvents } from '../constants/box-events.constants'
import { BoxDestroyedEvent } from '../events/box-destroyed.event'
import { RedisLockProvider, withRedisLockLease } from '../common/redis-lock.provider'
import { Job } from '../entities/job.entity'
import { JobStatus } from '../enums/job-status.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { TypedConfigService } from '../../config/typed-config.service'
import { BoxCreationQuotaService } from './box-creation-quota.service'

/** Row-lock wait budget for the compensation destroy, mirroring the
 * repository's own per-statement lock_timeout discipline. */
const COMPENSATION_LOCK_TIMEOUT_MS = 5000

@Injectable()
export class BoxCreationCompensationService {
  private readonly logger = new Logger(BoxCreationCompensationService.name)
  private readonly tasks = new Map<string, Promise<void>>()
  private readonly queue: Array<{ boxId: string; done: () => void }> = []
  private active = 0
  private readonly rejectedBacklog = metrics.getMeter('boxlite-api').createGauge('box_creation_rejected_backlog')
  private readonly oldestRejectedAge = metrics
    .getMeter('boxlite-api')
    .createGauge('box_creation_oldest_rejected_age_seconds')

  constructor(
    private readonly boxRepository: BoxRepository,
    private readonly eventEmitter: EventEmitter2,
    private readonly redisLockProvider: RedisLockProvider,
    private readonly creationQuota: BoxCreationQuotaService,
    @Optional() private readonly configService?: TypedConfigService,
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
    return task
  }

  onCreateSettled(boxId: string): Promise<void> {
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

    const updated = await this.boxRepository.updateWhere(box.id, {
      updateData: Box.getSoftDeleteUpdate(box),
      whereCondition: { pending: box.pending, state: box.state },
      lockTimeoutMs: COMPENSATION_LOCK_TIMEOUT_MS,
    })
    this.eventEmitter.emit(BoxEvents.DESTROYED, new BoxDestroyedEvent(updated))
  }

  @Cron(CronExpression.EVERY_10_SECONDS, { name: 'box-creation-compensation', waitForCompletion: true })
  async reconcile(): Promise<void> {
    // The rollout contract drains pending/rejected work before the switches
    // are turned off, so with both off there is nothing this worker may act on.
    if (this.configService) {
      const speculativeEnabled = this.configService.get('boxCreationSpeculativeCreate.enabled') === true
      if (!speculativeEnabled && !this.creationQuota.enabled) return
    }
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
          await this.creationQuota.releaseExisting(box.organizationId, box.id)
          await this.request(box.id)
        } catch (error) {
          this.logger.warn(`Failed to expire speculative Box ${box.id}: ${error}`)
        }
      }

      const rejected = await this.boxRepository.findRejectedForCompensation()
      this.rejectedBacklog.record(await this.boxRepository.countRejectedForCompensation())
      const oldest = rejected[0]?.creationAdmissionUpdatedAt
      this.oldestRejectedAge.record(oldest ? Math.max(0, (Date.now() - oldest.getTime()) / 1000) : 0)
      await Promise.all(rejected.map((box) => this.request(box.id)))
    })
  }
}
