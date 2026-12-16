/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { InjectRedis } from '@nestjs-modules/ioredis'
import { BadRequestException, Injectable, Logger, OnModuleDestroy, RequestTimeoutException } from '@nestjs/common'
import Redis from 'ioredis'
import { BOX_EVENT_CHANNEL } from '../../common/constants/constants'
import { BoxDto, BoxProgressDto } from '../dto/box.dto'
import { Box } from '../entities/box.entity'
import { BoxPreparingImageTimeoutError } from '../errors/box-preparing-image-timeout.error'
import { BoxReadinessError } from '../errors/box-readiness.error'
import { BoxState } from '../enums/box-state.enum'
import { BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import { BoxService } from './box.service'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'
import { context } from '@opentelemetry/api'

// A caller that passes the row it just INSERTed sets freshFromInsert: that box
// cannot have a cache entry yet, so the waiter skips the post-subscribe cached
// re-read — on the create path that read is a guaranteed TypeORM cache miss
// plus a backfill SET. The skip applies only when the event subscription was
// already established when the wait began: a warm subscription receives
// everything published after the snapshot, while a subscription that still has
// to be set up (first wait after boot, or after a failed subscription) loses
// events published before its SUBSCRIBE lands, and only the re-read recovers
// those promptly. The 2s fresh-read timer below stays armed as the backstop,
// so even a mislabeled box settles on its true state.
type InitialWaitBox = Pick<BoxDto, 'id' | 'state' | 'errorReason'> & { freshFromInsert?: boolean }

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

@Injectable()
export class BoxStateWaiterService implements OnModuleDestroy {
  private readonly logger = new Logger(BoxStateWaiterService.name)
  private readonly callbacks = new Map<string, Set<(event: BoxStateUpdatedEvent) => void>>()
  private redisSubscriber?: Redis
  private subscription?: Promise<void>
  // Flipped on by the SUBSCRIBE acknowledgement, back off by a failed
  // subscription. A freshFromInsert wait may only skip its post-subscribe
  // re-read when this was already true before the wait began.
  private subscriptionReady = false

  constructor(
    private readonly boxService: BoxService,
    @InjectRedis() private readonly redis: Redis,
  ) {}

  async onModuleDestroy() {
    if (this.redisSubscriber) await this.redisSubscriber.quit()
  }

  @WithInstrumentation('box.state_subscription')
  private ensureSubscribed(): Promise<void> {
    if (this.subscription) return this.subscription
    this.redisSubscriber = this.redis.duplicate()
    this.redisSubscriber.on('error', (error: Error) =>
      this.logger.warn(`box state subscriber connection error: ${error.message}`),
    )
    this.redisSubscriber.on('message', (channel, message) => {
      if (channel !== BOX_EVENT_CHANNEL) return
      try {
        const event = JSON.parse(message) as BoxStateUpdatedEvent
        for (const callback of this.callbacks.get(event.box.id) ?? []) callback(event)
      } catch (error) {
        this.logger.error('Failed to parse box state updated event:', error)
      }
    })
    this.subscription = this.redisSubscriber
      .subscribe(BOX_EVENT_CHANNEL)
      .then(() => {
        this.subscriptionReady = true
      })
      .catch((error) => {
        this.subscription = undefined
        this.subscriptionReady = false
        // The abandoned duplicate keeps its reconnect loop alive forever; tear
        // it down so a failed subscription doesn't leak a socket per attempt.
        this.redisSubscriber?.disconnect()
        this.redisSubscriber = undefined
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
    const current = initialBox ?? (await this.boxService.findOneByIdOrName(boxId, organizationId))
    if (current.state === targetState) {
      onReached?.()
      // A snapshot skips the pre-subscription read; one that already sits at the
      // target re-reads for the complete representation.
      const box: Box = initialBox ? await this.boxService.findOneByIdOrName(boxId, organizationId) : (current as Box)
      return this.toBoxDto(box, { lastActivityAt: box.updatedAt })
    }
    const subscriptionWasReady = this.subscriptionReady
    await this.ensureSubscribed()
    this.assertNotFailed(current.id, current.state, current.errorReason)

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
        if (event.box.state === targetState) {
          finish(event.box).catch(fail)
          return
        }
        try {
          this.assertNotFailed(event.box.id, event.box.state, event.box.errorReason)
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
      // A box handed over as freshFromInsert skips this read only when the
      // subscription was already established before the wait: it was INSERTed
      // by this very request, so the shared cache cannot hold an entry yet,
      // and a warm subscription receives every event published after the
      // snapshot. When the subscription still had to be set up, events
      // published before its SUBSCRIBE acknowledgement are lost for good, so
      // the read runs — it is the only prompt recovery inside that window.
      // The fresh-read timer below stays armed as the backstop for either
      // race.
      //
      // The timer is armed synchronously as an independent settlement path:
      // arming it inside the cache read's `.then` would leave the waiter blind
      // when that read never settles (a connected-but-silent Redis behind the
      // TypeORM query cache), which used to hang the whole wait past its
      // timeout. The timer no-ops once the wait has finished, so the optimistic
      // path still pays no query.
      freshReadTimer = setTimeout(() => {
        if (finished) return
        this.boxService
          .findOneByIdOrName(boxId, organizationId, undefined, undefined, false)
          .then((fresh) => {
            if (finished) return
            if (fresh.state === targetState) return finish(fresh)
            this.assertNotFailed(fresh.id, fresh.state, fresh.errorReason)
          })
          .catch((error) => {
            // A failed box the fresh read uncovered is exactly what this
            // read exists to surface, so it fails the wait; only a read
            // error is warn-only, because the event subscription and the
            // timeout still bound the wait.
            if (error instanceof BoxReadinessError || error instanceof BadRequestException) {
              fail(error)
              return
            }
            this.logger.warn(`Fresh state read for box ${boxId} failed: ${error}`)
          })
      }, FRESH_STATE_READ_FALLBACK_DELAY_MS)

      if (!initialBox?.freshFromInsert || !subscriptionWasReady) {
        this.boxService
          .findOneByIdOrName(boxId, organizationId)
          .then((box) => {
            if (finished) return
            if (box.state === targetState) return finish(box)
            this.assertNotFailed(box.id, box.state, box.errorReason)
          })
          .catch(fail)
      }

      timeout = setTimeout(() => {
        // `.catch` as well as `.then`: this is the last thing that can settle
        // the wait, so anything that escapes here leaves the caller's request
        // hanging until it gives up rather than failing it.
        void context
          .with(waitContext, () => this.timedOut(boxId, organizationId, targetState))
          .then(fail)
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
   */
  private async timedOut(
    boxId: string,
    organizationId: string,
    targetState: BoxState,
  ): Promise<RequestTimeoutException> {
    const message = `Timed out waiting for box ${boxId} to reach ${targetState}`
    let deadline: NodeJS.Timeout | undefined
    try {
      // The lookup and its enrichment share the cache lane the wait already
      // found hanging, so both wait inside the same deadline: a hung read —
      // the lookup or the DTO build — must not extend a timeout that has
      // already fired. Each branch resolves its own rejection, so a failure
      // landing after the deadline won cannot surface as unhandled.
      const read = await Promise.race([
        this.boxService.findOneByIdOrName(boxId, organizationId).then(
          async (box): Promise<TimedOutDiagnosticRead> => ({
            box,
            progress: (await this.toBoxDto(box)).progress,
            error: undefined,
          }),
          (error): TimedOutDiagnosticRead => ({ box: undefined, progress: undefined, error }),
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
      if (read.box) {
        if (read.progress) {
          return new BoxPreparingImageTimeoutError(message, read.progress, boxId)
        }
      } else {
        this.logger.warn(`Failed to read what box ${boxId} was waiting on at timeout: ${read.error}`)
      }
    } catch (error) {
      this.logger.warn(`Failed to read what box ${boxId} was waiting on at timeout: ${error}`)
    } finally {
      clearTimeout(deadline)
    }
    // Startup outlives this wait. Keep its identity even if the progress read
    // failed so callers can inspect the existing box without creating another.
    return new RequestTimeoutException({ message, boxId })
  }

  private abortError(): Error {
    const error = new Error('Box state wait aborted')
    error.name = 'AbortError'
    return error
  }

  private assertNotFailed(boxId: string, state: BoxState, errorReason?: string | null) {
    if (state === BoxState.ERROR) {
      throw new BoxReadinessError({
        message: `Box state transition failed: ${errorReason || 'Unknown error'}`,
        code: 'BOX_STATE_TRANSITION_FAILED',
        boxId,
      })
    }
    if (state === BoxState.DESTROYED || state === BoxState.DESTROYING) {
      throw new BadRequestException('Box has been destroyed and cannot be resumed')
    }
  }
}
