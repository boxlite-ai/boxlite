/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { InjectRedis } from '@nestjs-modules/ioredis'
import {
  ConflictException,
  Injectable,
  InternalServerErrorException,
  Logger,
  NotFoundException,
  OnModuleDestroy,
  RequestTimeoutException,
} from '@nestjs/common'
import Redis from 'ioredis'
import { BOX_EVENT_CHANNEL } from '../../common/constants/constants'
import { DependencyOutageError, isRedisOutage } from '../../exceptions/dependency-outage.exception'
import { CHECKPOINT_CANCELLED_FOR_DELETION } from '../constants/checkpoint-deletion'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxDto, BoxProgressDto } from '../dto/box.dto'
import { Box } from '../entities/box.entity'
import { BoxPreparingImageTimeoutError } from '../errors/box-preparing-image-timeout.error'
import { BoxFailure, BoxReadinessError } from '../errors/box-readiness.error'
import { BoxState } from '../enums/box-state.enum'
import { BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import { BoxService } from './box.service'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'
import { context } from '@opentelemetry/api'

// `admitted` marks a wait that follows an identity this request admitted. From then on a missing
// row is the platform losing the Box, not the caller naming one that never existed.
type InitialWaitBox = BoxFailure & Pick<BoxDto, 'id' | 'state'> & { admitted?: true }
type WaitBox = InitialWaitBox & Partial<Pick<BoxDto, 'desiredState'>>

// What the timeout's diagnostic read answers: the box row, the enrichment it
// needed to explain a mid-pull wait, or the error that lost the race.
type TimedOutDiagnosticRead = {
  box: Box | undefined
  progress: BoxProgressDto | undefined
  error: unknown
}

// Grace period before the post-subscribe fresh PG read. Events normally settle
// the wait well inside it, so the fresh read only fires for stale caches or
// genuinely long transitions.
const FRESH_STATE_READ_FALLBACK_DELAY_MS = 2_000

// Ceiling for the timeout's diagnostic read: it shares the cache lane the wait
// already found hanging, so it must never outlive the timeout it explains.
const TIMED_OUT_DIAGNOSTIC_READ_DEADLINE_MS = 2_000

// What ends a wait before its target: the Box's recorded failure, a state it
// cannot reach the target from, or an admitted Box the platform has lost. A
// failed read is neither.
function isWaitRefusal(error: unknown): boolean {
  return (
    error instanceof BoxReadinessError ||
    error instanceof NotFoundException ||
    error instanceof ConflictException ||
    error instanceof InternalServerErrorException
  )
}

@Injectable()
export class BoxStateWaiterService implements OnModuleDestroy {
  private readonly logger = new Logger(BoxStateWaiterService.name)
  private readonly callbacks = new Map<string, Set<(event: BoxStateUpdatedEvent) => void>>()
  private redisSubscriber?: Redis
  private subscription?: Promise<void>

  constructor(
    private readonly boxService: BoxService,
    @InjectRedis() private readonly redis: Redis,
  ) {}

  async onModuleDestroy() {
    if (this.redisSubscriber) await this.redisSubscriber.quit()
  }

  /**
   * Refuses with the dependency's own error while the Box state subscription
   * is unavailable. A request calls it before it changes a Box, because the
   * wait for the result would otherwise sleep on a dead subscription until
   * its timeout.
   */
  assertSubscribed(): Promise<void> {
    return this.ensureSubscribed()
  }

  @WithInstrumentation('box.state_subscription')
  private ensureSubscribed(): Promise<void> {
    // The subscription outlives its connection: ioredis reconnects and
    // subscribes again on its own, so an existing subscription is only reused
    // while its client is connected.
    if (this.subscription && this.redisSubscriber?.status === 'ready') return this.subscription
    if (!this.redisSubscriber) {
      this.redisSubscriber = this.redis.duplicate()
      this.redisSubscriber.on('message', (channel, message) => {
        if (channel !== BOX_EVENT_CHANNEL) return
        try {
          const event = JSON.parse(message) as BoxStateUpdatedEvent
          for (const callback of this.callbacks.get(event.box.id) ?? []) callback(event)
        } catch (error) {
          this.logger.error('Failed to parse box state updated event:', error)
        }
      })
    }
    this.subscription = this.redisSubscriber
      .subscribe(BOX_EVENT_CHANNEL)
      .then(() => undefined)
      .catch((error) => {
        this.subscription = undefined
        if (isRedisOutage(error)) {
          throw new DependencyOutageError('upstream_unavailable', 'Box state subscription is temporarily unavailable')
        }
        throw error
      })
    return this.subscription
  }

  waitForStarted(
    boxId: string,
    organizationId: string,
    timeoutSeconds: number,
    onStarted?: () => void,
    initialBox?: InitialWaitBox,
    signal?: AbortSignal,
  ): Promise<BoxDto> {
    return this.waitForState(boxId, organizationId, BoxState.STARTED, timeoutSeconds, onStarted, initialBox, signal)
  }

  waitForStopped(boxId: string, organizationId: string, timeoutSeconds: number): Promise<BoxDto> {
    return this.waitForState(boxId, organizationId, BoxState.STOPPED, timeoutSeconds)
  }

  @WithInstrumentation('box.state_wait')
  private async waitForState(
    boxId: string,
    organizationId: string,
    targetState: BoxState,
    timeoutSeconds: number,
    onReached?: () => void,
    initialBox?: InitialWaitBox,
    signal?: AbortSignal,
  ): Promise<BoxDto> {
    if (signal?.aborted) throw this.abortError()
    // Only a fresh read skips the cache; the others may serve it.
    const admitted = initialBox?.admitted ? true : undefined
    const lookup = (fresh = false) => {
      const read = fresh
        ? this.boxService.findOneByIdOrName(boxId, organizationId, admitted, undefined, false)
        : admitted
          ? this.boxService.findOneByIdOrName(boxId, organizationId, admitted)
          : this.boxService.findOneByIdOrName(boxId, organizationId)
      return read.catch((error: unknown) => {
        if (!(error instanceof NotFoundException)) throw error
        if (initialBox?.admitted) {
          throw new InternalServerErrorException({
            message: `Box ${boxId} disappeared after its start was accepted`,
            code: 'internal',
            boxId,
          })
        }
        throw new NotFoundException({ message: error.message, code: 'not_found', boxId })
      })
    }
    // A DTO snapshot cannot supply the cause of a recorded failure.
    const current =
      !initialBox ||
      initialBox.state === targetState ||
      (initialBox.state === BoxState.ERROR && !initialBox.failureCode)
        ? await lookup()
        : initialBox
    await this.assertWaitable(current, targetState)
    if (current.state === targetState) {
      onReached?.()
      // A snapshot skips the pre-subscription read; one that already sits at the
      // target was read again above for the complete representation.
      const box = current as Box
      return this.toBoxDto(box, { lastActivityAt: box.updatedAt })
    }
    await this.ensureSubscribed()

    const waitContext = context.active()
    return new Promise<BoxDto>((resolve, reject) => {
      let finished = false
      let timeout: NodeJS.Timeout
      let freshReadTimer: NodeJS.Timeout | undefined

      const cleanup = () => {
        const callbacks = this.callbacks.get(boxId)
        callbacks?.delete(handleStateUpdated)
        if (callbacks?.size === 0) this.callbacks.delete(boxId)
        clearTimeout(timeout)
        clearTimeout(freshReadTimer)
        signal?.removeEventListener('abort', abort)
      }
      const finish = async (eventBox: BoxStateUpdatedEvent['box']) => {
        if (finished) return
        finished = true
        cleanup()
        try {
          onReached?.()
          resolve(
            await context.with(waitContext, () =>
              this.toBoxDto(eventBox, {
                lastActivityAt: eventBox.updatedAt ? new Date(eventBox.updatedAt) : undefined,
              }),
            ),
          )
        } catch (error) {
          reject(error)
        }
      }
      const fail = (error: unknown) => {
        if (finished) return
        finished = true
        cleanup()
        reject(error)
      }
      const abort = () => fail(this.abortError())
      const handleStateUpdated = (event: BoxStateUpdatedEvent) => {
        try {
          const refused = this.assertWaitable(event.box, targetState)
          if (refused) void refused.catch(fail)
          else if (event.box.state === targetState) void finish(event.box)
        } catch (error) {
          fail(error)
        }
      }

      const callbacks = this.callbacks.get(boxId) ?? new Set()
      callbacks.add(handleStateUpdated)
      this.callbacks.set(boxId, callbacks)
      signal?.addEventListener('abort', abort, { once: true })
      if (signal?.aborted) {
        abort()
        return
      }

      // Re-read from the cache after subscribing so an event between the first
      // read and registration cannot leave this waiter sleeping until timeout.
      // A stale cache entry can survive that race, so one fresh PG read runs
      // only after a short grace period: the optimistic path ends by event
      // without this query, and the stale-cache path trades at most the grace
      // period of extra latency for skipping the query in the common case.
      //
      // The timer is armed synchronously as an independent settlement path:
      // arming it inside the cache read's `.then` would leave the waiter blind
      // when that read never settles (a connected-but-silent Redis behind the
      // TypeORM query cache), which used to hang the whole wait past its
      // timeout. The timer no-ops once the wait has finished, so the optimistic
      // path still pays no query.
      freshReadTimer = setTimeout(() => {
        if (finished) return
        lookup(true)
          .then(async (fresh) => {
            if (finished) return
            await this.assertWaitable(fresh, targetState)
            if (fresh.state === targetState) return finish(fresh)
          })
          .catch((error) => {
            // A failed box the fresh read uncovered is exactly what this
            // read exists to surface, so it fails the wait; only a read
            // error is warn-only, because the event subscription and the
            // timeout still bound the wait.
            if (isWaitRefusal(error)) {
              fail(error)
              return
            }
            this.logger.warn(`Fresh state read for box ${boxId} failed: ${error}`)
          })
      }, FRESH_STATE_READ_FALLBACK_DELAY_MS)

      lookup()
        .then(async (box) => {
          if (finished) return
          await this.assertWaitable(box, targetState)
          if (box.state === targetState) return finish(box)
        })
        .catch(fail)

      timeout = setTimeout(() => {
        // `.catch` as well as `.then`: this is the last thing that can settle
        // the wait, so anything that escapes here leaves the caller's request
        // hanging until it gives up rather than failing it.
        void context
          .with(waitContext, () => this.timedOut(boxId, targetState, lookup))
          .then((outcome) => {
            if (finished) return
            // The target was reached just before the timeout fired.
            if (outcome instanceof RequestTimeoutException) fail(outcome)
            else void finish(outcome)
          })
          .catch(fail)
      }, timeoutSeconds * 1000)
    })
  }

  @WithInstrumentation('box.state_wait_dto')
  private async toBoxDto(box: BoxStateUpdatedEvent['box'], options: { lastActivityAt?: Date } = {}): Promise<BoxDto> {
    return this.boxService.toBoxDto(box, options)
  }

  /**
   * The timeout to report, told apart by what the box was waiting on.
   *
   * A box whose image is still being pulled is the one case where "timed out"
   * on its own misleads: the wait is bounded by this service, not by the box,
   * and the pull carries on after the request is answered. So the failure
   * carries the same `progress` the box's own representation would, and a
   * `Retry-After` derived from it.
   *
   * Reading the box again costs a query, but only on a path that has already
   * spent the full wait and is about to fail. That read and the enrichment it
   * feeds share the cache lane with the wait's own reads, so both race a short
   * deadline — a hung cache read (connected-but-silent Redis), in the lookup
   * or the DTO build, must not extend a timeout that has already fired. Any
   * failure to read it leaves the plain timeout, which was the whole answer
   * before and is still true.
   *
   * A box the read finds at the target answers with that box, and one it finds
   * failed, or unable to reach the target, refuses the wait as any other read
   * would.
   */
  private async timedOut(
    boxId: string,
    targetState: BoxState,
    lookup: (fresh?: boolean) => Promise<Box>,
  ): Promise<Box | RequestTimeoutException> {
    const message = `Timed out waiting for box ${boxId} to reach ${targetState}`
    let deadline: NodeJS.Timeout | undefined
    try {
      // The lookup and its enrichment share the cache lane the wait already
      // found hanging, so both wait inside the same deadline: a hung read —
      // the lookup or the DTO build — must not extend a timeout that has
      // already fired. Each branch resolves its own rejection, so a failure
      // landing after the deadline won cannot surface as unhandled.
      const read = await Promise.race([
        lookup(true).then(
          async (box): Promise<TimedOutDiagnosticRead> => {
            await this.assertWaitable(box, targetState)
            if (box.state === targetState) return { box, progress: undefined, error: undefined }
            return { box, progress: (await this.toBoxDto(box)).progress, error: undefined }
          },
          (error: unknown): TimedOutDiagnosticRead => {
            if (isWaitRefusal(error)) throw error
            return { box: undefined, progress: undefined, error }
          },
        ),
        new Promise<TimedOutDiagnosticRead>((resolve) => {
          deadline = setTimeout(
            () =>
              resolve({
                box: undefined,
                progress: undefined,
                error: new Error(`diagnostic read exceeded its deadline`),
              }),
            TIMED_OUT_DIAGNOSTIC_READ_DEADLINE_MS,
          )
        }),
      ])
      if (read.box?.state === targetState) return read.box
      if (read.box) {
        if (read.progress) {
          return new BoxPreparingImageTimeoutError(message, read.progress, boxId)
        }
      } else {
        this.logger.warn(`Failed to read what box ${boxId} was waiting on at timeout: ${read.error}`)
      }
    } catch (error) {
      if (isWaitRefusal(error)) throw error
      this.logger.warn(`Failed to read what box ${boxId} was waiting on at timeout: ${error}`)
    } finally {
      clearTimeout(deadline)
    }
    // Startup outlives this wait. Keep its identity so callers can inspect it.
    return new RequestTimeoutException({ message, code: 'timeout', boxId })
  }

  private abortError(): Error {
    const error = new Error('Box state wait aborted')
    error.name = 'AbortError'
    return error
  }

  private assertWaitable(box: WaitBox, targetState: BoxState): Promise<void> | undefined {
    const boxId = box.id
    const deleting = box.desiredState === BoxDesiredState.DESTROYED
    if (
      box.state === BoxState.DESTROYED ||
      (deleting && box.state === BoxState.ERROR && box.errorReason === CHECKPOINT_CANCELLED_FOR_DELETION)
    ) {
      throw new NotFoundException({ message: `Box ${boxId} not found`, code: 'not_found', boxId })
    }
    const platformFailure = box.failureCode === 'engine_unavailable' || box.failureCode === 'internal'
    if (box.state === BoxState.ERROR || (box.state === BoxState.ARCHIVED && platformFailure)) {
      if (!deleting) throw new BoxReadinessError(box, boxId)
      return this.boxService.readinessError(box).then((error) => Promise.reject(error))
    }
    if (
      deleting ||
      box.state === BoxState.DESTROYING ||
      box.state === BoxState.ARCHIVING ||
      box.state === BoxState.ARCHIVED ||
      box.state === BoxState.RESIZING ||
      (targetState === BoxState.STARTED && box.desiredState === BoxDesiredState.STOPPED)
    ) {
      throw new ConflictException({ message: `Box ${boxId} cannot reach ${targetState}`, code: 'invalid_state', boxId })
    }
    return undefined
  }
}
