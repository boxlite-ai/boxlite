import { Injectable, Logger } from '@nestjs/common'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { Cron, CronExpression } from '@nestjs/schedule'
import { metrics } from '@opentelemetry/api'
import { BoxRepository } from '../repositories/box.repository'
import { Box } from '../entities/box.entity'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxEvents } from '../constants/box-events.constants'
import { BoxDestroyedEvent } from '../events/box-destroyed.event'
import { RedisLockProvider } from '../common/redis-lock.provider'
import { BoxCreationQuotaService } from './box-creation-quota.service'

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
    if (
      box.pending ||
      [BoxState.UNKNOWN, BoxState.CREATING, BoxState.STARTING, BoxState.RESTORING].includes(box.state)
    ) {
      return
    }
    if (![BoxState.STARTED, BoxState.STOPPED, BoxState.ERROR, BoxState.ARCHIVED].includes(box.state)) return

    const updated = await this.boxRepository.updateWhere(box.id, {
      updateData: Box.getSoftDeleteUpdate(box),
      whereCondition: { pending: box.pending, state: box.state },
    })
    this.eventEmitter.emit(BoxEvents.DESTROYED, new BoxDestroyedEvent(updated))
  }

  @Cron(CronExpression.EVERY_10_SECONDS, { name: 'box-creation-compensation', waitForCompletion: true })
  async reconcile(): Promise<void> {
    if (!(await this.redisLockProvider.lock('box-creation-compensation', 60))) return
    try {
      const expired = await this.boxRepository.findExpiredPendingAdmission(new Date(Date.now() - 5 * 60 * 1000))
      for (const box of expired) {
        await this.boxRepository.transitionCreationAdmission(
          box.id,
          BoxCreationAdmission.PENDING,
          BoxCreationAdmission.REJECTED,
          'Commercial admission did not complete',
        )
        await this.creationQuota.releaseExisting(box.organizationId, box.id)
        await this.request(box.id)
      }

      const rejected = await this.boxRepository.findRejectedForCompensation()
      this.rejectedBacklog.record(rejected.length)
      const oldest = rejected[0]?.creationAdmissionUpdatedAt
      this.oldestRejectedAge.record(oldest ? Math.max(0, (Date.now() - oldest.getTime()) / 1000) : 0)
      await Promise.all(rejected.map((box) => this.request(box.id)))
    } finally {
      await this.redisLockProvider.unlock('box-creation-compensation')
    }
  }
}
