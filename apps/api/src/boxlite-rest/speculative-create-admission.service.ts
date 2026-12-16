import { randomUUID } from 'node:crypto'
import { InjectRedis } from '@nestjs-modules/ioredis'
import { HttpException, Injectable, Logger } from '@nestjs/common'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { Redis } from 'ioredis'
import { CommerceBoxLimitService } from './commerce-box-limit.service'
import { OrganizationBoxLimitsService } from '../organization/services/organization-box-limits.service'
import { Organization } from '../organization/entities/organization.entity'
import { BoxCreationQuotaService } from '../box/services/box-creation-quota.service'
import { BoxRepository } from '../box/repositories/box.repository'
import { BoxCreationCompensationService } from '../box/services/box-creation-compensation.service'
import { Box } from '../box/entities/box.entity'
import { BoxCreationAdmission } from '../box/enums/box-creation-admission.enum'
import { BoxConflictError } from '../box/errors/box-conflict.error'
import { BoxCreationLimitExceededError } from '../box/errors/box-creation-limit.error'
import { BoxCreationAdmissionUnavailableError } from '../box/errors/box-creation-limit.error'
import { BoxEvents } from '../box/constants/box-events.constants'
import { BoxCreatedEvent } from '../box/events/box-create.event'
import { assertWithinPerBoxLimits } from '../box/services/per-box-limits'
import { isB2000Stage } from '../box/services/b2000-stage'
import { SpeculativeAdmissionWork } from '../box/services/box.service'
import { TypedConfigService } from '../config/typed-config.service'

const INFLIGHT_STALE_MS = 10 * 60 * 1000
// The acquire EVAL and the cleanup ZREM both sit on the create request path —
// the controller awaits done() in its finally before answering — and a
// connected-but-silent Redis never rejects either command. Aligned with the
// quota eval deadline in box-creation-quota.service.ts and the catalog-epoch
// read in image-resolver.service.ts.
// A connected-but-silent Redis never rejects the acquire/release EVALs, so
// their waits are bounded below. The ADMITTED transition's own lock wait is
// bounded at 5s inside the repository (CREATION_ADMISSION_LOCK_TIMEOUT_MS),
// and its post-commit cache invalidation is bounded in kind, so a commit that
// outlives this deadline has stuck on something those bounds do not cover.
const ADMISSION_COMMIT_DEADLINE_MS = 10_000
const SPECULATIVE_REDIS_WAIT_MS = 1000
const ACQUIRE_INFLIGHT = `
local now = tonumber(ARGV[1])
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now - tonumber(ARGV[2]))
local current = redis.call('ZCARD', KEYS[1])
if ARGV[3] ~= 'count-only' and current >= tonumber(ARGV[3]) then return {0, current} end
if redis.call('ZSCORE', KEYS[1], ARGV[4]) then return {1, current} end
redis.call('ZADD', KEYS[1], now, ARGV[4])
return {1, current + 1}`

@Injectable()
export class SpeculativeCreateAdmissionService {
  private readonly logger = new Logger(SpeculativeCreateAdmissionService.name)

  constructor(
    private readonly commerce: CommerceBoxLimitService,
    private readonly organizationBoxLimits: OrganizationBoxLimitsService,
    private readonly creationQuota: BoxCreationQuotaService,
    private readonly boxRepository: BoxRepository,
    private readonly compensation: BoxCreationCompensationService,
    private readonly configService: TypedConfigService,
    private readonly eventEmitter: EventEmitter2,
    @InjectRedis() private readonly redis: Redis,
  ) {}

  isEnabled(): boolean {
    return this.creationQuota.enabled && this.configService.get('boxCreationSpeculativeCreate.enabled') === true
  }

  async start(organization: Organization): Promise<SpeculativeAdmissionWork> {
    const maxCreatedBoxes = this.commerce.resolveMaxCreatedBoxes(organization.id)
    // Read the limits as a creation does: a spec only Commerce could verify is
    // refused as unavailable when Commerce cannot be asked, not as exceeded.
    const resourceLimits = this.organizationBoxLimits.resolve(organization, { forCreation: true })
    // Both reads race the Redis admission below. A rejection landing before the
    // controller attaches its handlers would surface as an unhandledRejection
    // and take the process down; mark them handled here — finalize still
    // awaits the original promises and observes the rejection.
    void maxCreatedBoxes.catch(() => undefined)
    void resourceLimits.catch(() => undefined)
    const token = randomUUID()
    await this.acquireInflight(organization.id, token)

    let released = false
    return {
      maxCreatedBoxes,
      resourceLimits,
      done: () => {
        if (released) return Promise.resolve()
        released = true
        return this.releaseInflight(organization.id, token)
      },
    }
  }

  async finalize(
    box: Pick<Box, 'id' | 'organizationId'>,
    work: SpeculativeAdmissionWork,
    requested: { cpu: number; mem: number; disk: number },
    signal?: AbortSignal,
  ): Promise<Box> {
    let reserved = false
    let transitionStarted = false
    try {
      signal?.throwIfAborted()
      // A fast startup failure aborts this signal while the Commerce reads are
      // still in flight; observe the abort as soon as it fires instead of
      // after the reads settle, so a slow Commerce round-trip does not hold
      // the rejection (and its reject() record) hostage.
      const reads = Promise.all([work.maxCreatedBoxes, work.resourceLimits])
      // The abort path may abandon this aggregate mid-flight; the underlying
      // promises are already marked handled in start(), and this keeps the
      // aggregate itself from reporting its own late rejection.
      reads.catch(() => undefined)
      const [maxCreatedBoxes, limits] = await this.raceAbort(signal, reads)
      // A startup failure may settle while slow Commerce work is in flight.
      // Never reserve or commit admission after that failure is observed.
      signal?.throwIfAborted()
      assertWithinPerBoxLimits(requested.cpu, requested.mem, requested.disk, limits)
      if (maxCreatedBoxes !== undefined) {
        await this.creationQuota.reserveExisting(box.organizationId, box.id, maxCreatedBoxes)
        reserved = true
      }
      signal?.throwIfAborted()

      transitionStarted = true
      const admitted = await this.raceCommitDeadline(
        this.boxRepository.transitionCreationAdmission(
          box.id,
          BoxCreationAdmission.PENDING,
          BoxCreationAdmission.ADMITTED,
        ),
      )
      await this.creationQuota.trackCommitted(box.organizationId, box.id)
      // ADMITTED is the decision commit point. Later observation or notification
      // failures must not roll back the decision or release its valid quota.
      //
      // The fire-and-forget emit accepts one unrecoverable loss: if this
      // process crashes, or the transition's commit acknowledgment is lost and
      // the request aborts before reaching the emit, the ADMITTED event is
      // never sent and the single BOX_CREATED webhook it drives is missing for
      // good. That gap is not backfilled and the notification side accepts it;
      // an outbox was rejected here to keep the fire-and-forget precedent this
      // emit already has. Later writes still emit STATE_UPDATED, so subscribers
      // keep tracking the box's lifecycle.
      void this.eventEmitter.emitAsync(BoxEvents.ADMITTED, new BoxCreatedEvent(admitted)).catch((error) => {
        this.logger.warn(`Failed to emit admitted Box event for ${box.id}: ${this.errorMessage(error)}`)
      })
      return admitted
    } catch (error) {
      // Once the conditional UPDATE is attempted, its commit outcome may be
      // unknown. Keep the reservation for PG/reconciliation instead of freeing
      // a Box that may actually be ADMITTED.
      if (reserved && !transitionStarted) await this.creationQuota.releaseExisting(box.organizationId, box.id)
      throw this.postDispatchError(error)
    }
  }

  async reject(box: Pick<Box, 'id' | 'organizationId'>, reason: unknown): Promise<void> {
    try {
      await this.boxRepository.transitionCreationAdmission(
        box.id,
        BoxCreationAdmission.PENDING,
        BoxCreationAdmission.REJECTED,
        reason instanceof Error ? reason.toString() : String(reason),
      )
    } catch (error) {
      if (error instanceof BoxConflictError) {
        const current = await this.boxRepository.findOne({ where: { id: box.id } }).catch(() => null)
        if (current?.creationAdmission === BoxCreationAdmission.ADMITTED) return
      }
      // The persistent pending/rejected worker retains ownership when this
      // request cannot prove which decision committed.
      this.logger.warn(`Failed to reject speculative Box ${box.id}: ${this.errorMessage(error)}`)
      return
    }

    await this.creationQuota.releaseExisting(box.organizationId, box.id)
    void this.compensation.request(box.id)
  }

  // The work settles on its own, or rejects as soon as the signal aborts; the
  // listener is detached on either exit.
  private async raceAbort<T>(signal: AbortSignal | undefined, work: Promise<T>): Promise<T> {
    if (!signal) return work
    let onAbort!: () => void
    try {
      return await Promise.race([
        work,
        new Promise<never>((_, reject) => {
          onAbort = () => reject(signal.reason)
          signal.addEventListener('abort', onAbort, { once: true })
        }),
      ])
    } finally {
      signal.removeEventListener('abort', onAbort)
    }
  }

  // The ADMITTED decision commit must answer within this deadline: a database
  // that hangs past it otherwise holds the create request forever. The
  // deadline rejects the wait, not the transaction — by then the caller has
  // marked transitionStarted and its catch keeps the reservation, because the
  // commit outcome may be unknown. The race consumes work's rejection while it
  // races below; this handle only covers a deadline that outlives the
  // caller's await, where the rejection would otherwise surface as an
  // unhandledRejection.
  private async raceCommitDeadline<T>(work: Promise<T>): Promise<T> {
    let timer: ReturnType<typeof setTimeout> | undefined
    void work.catch(() => undefined)
    try {
      return await Promise.race([
        work,
        new Promise<never>((_, reject) => {
          timer = setTimeout(() => {
            reject(new BoxCreationAdmissionUnavailableError('Box creation admission commit outcome is unknown', 5))
          }, ADMISSION_COMMIT_DEADLINE_MS)
        }),
      ])
    } finally {
      clearTimeout(timer)
    }
  }

  private async acquireInflight(organizationId: string, token: string): Promise<void> {
    const limit = this.configService.get('boxCreationSpeculativeCreate.inflightLimit')
    if (!Number.isSafeInteger(limit) || limit <= 0) throw new Error('Speculative in-flight limit must be positive')
    try {
      const [admitted] = (await this.boundedRedisWait(
        this.redis.eval(
          ACQUIRE_INFLIGHT,
          1,
          this.inflightKey(organizationId),
          String(Date.now()),
          String(INFLIGHT_STALE_MS),
          isB2000Stage() ? 'count-only' : String(limit),
          token,
        ),
        'Speculative in-flight acquisition timed out',
      )) as [number, number]
      if (admitted === 0) {
        throw new BoxCreationAdmissionUnavailableError('Too many speculative Box creations are in flight', 1)
      }
    } catch (error) {
      if (error instanceof BoxCreationAdmissionUnavailableError) throw error
      // The EVAL's outcome is unknown — it may have admitted this token
      // server-side. Schedule the stale-token cleanup so an unknown admission
      // cannot hold a slot until the sorted set's staleness window expires.
      void this.releaseInflight(organizationId, token)
      throw new BoxCreationAdmissionUnavailableError('Speculative creation capacity is unavailable', 1)
    }
  }

  // A bounded ZREM with the same failure semantics the release always had: a
  // failed (or timed out) removal expires from the sorted set during later
  // admission. The deadline keeps a silent Redis from holding the caller — the
  // controller awaits done() in its finally before answering the create.
  private releaseInflight(organizationId: string, token: string): Promise<void> {
    return this.boundedRedisWait(
      this.redis.zrem(this.inflightKey(organizationId), token),
      'Speculative in-flight release timed out',
    ).then(
      () => undefined,
      (error) => {
        this.logger.warn(`Failed to release speculative in-flight reservation: ${this.errorMessage(error)}`)
      },
    )
  }

  private async boundedRedisWait<T>(work: Promise<T>, timeoutMessage: string): Promise<T> {
    let timer: ReturnType<typeof setTimeout> | undefined
    // Promise.race already consumes work's rejection while it races below;
    // this handle only covers a future refactor that creates the promise
    // without ever passing it to the race, where the rejection would otherwise
    // surface as unhandledRejection.
    void work.catch(() => undefined)
    try {
      return await Promise.race([
        work,
        new Promise<never>((_, reject) => {
          timer = setTimeout(() => reject(new Error(timeoutMessage)), SPECULATIVE_REDIS_WAIT_MS)
        }),
      ])
    } finally {
      clearTimeout(timer)
    }
  }

  private inflightKey(organizationId: string): string {
    return `box:speculative-inflight:{${encodeURIComponent(organizationId)}}`
  }

  private postDispatchError(error: unknown): unknown {
    if (error instanceof BoxCreationLimitExceededError) {
      // The request already persisted and dispatched a Box. Preserve the HTTP
      // response without marking it safe for the replay layer to execute again.
      return new HttpException(error.getResponse(), error.getStatus(), { cause: error })
    }
    return error
  }

  private errorMessage(error: unknown): string {
    return error instanceof Error ? error.message : String(error)
  }
}
