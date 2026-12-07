/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { InjectRedis } from '@nestjs-modules/ioredis'
import { BadRequestException, Injectable, Logger, OnModuleDestroy, RequestTimeoutException } from '@nestjs/common'
import Redis from 'ioredis'
import { BOX_EVENT_CHANNEL } from '../../common/constants/constants'
import { BoxDto } from '../dto/box.dto'
import { Box } from '../entities/box.entity'
import { BoxPreparingImageTimeoutError } from '../errors/box-preparing-image-timeout.error'
import { BoxReadinessError } from '../errors/box-readiness.error'
import { BoxState } from '../enums/box-state.enum'
import { BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import { BoxService } from './box.service'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'
import { context, trace } from '@opentelemetry/api'

type InitialWaitBox = Pick<BoxDto, 'id' | 'state' | 'errorReason'>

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

  @WithInstrumentation('box.state_subscription')
  private ensureSubscribed(): Promise<void> {
    if (this.subscription) return this.subscription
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
    this.subscription = this.redisSubscriber
      .subscribe(BOX_EVENT_CHANNEL)
      .then(() => undefined)
      .catch((error) => {
        this.subscription = undefined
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
    initialBox?: InitialWaitBox,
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
    initialBox?: InitialWaitBox,
  ): Promise<BoxDto> {
    if (signal?.aborted) throw this.abortError()
    const current = initialBox ?? (await this.boxService.findOneByIdOrName(boxId, organizationId))
    const current = await this.boxService.findOneByIdOrName(boxId, organizationId)
    const waitSpan = trace.getSpan(context.active())
    waitSpan?.setAttributes({
      'box.initial_state': current.state,
      'box.initial_desired_state': current.desiredState,
      'box.initial_pending': current.pending,
    })
    if (current.state === targetState) {
      onReached?.()
      // A snapshot skips the pre-subscription read; one that already sits at the
      // target re-reads for the complete representation.
      const box: Box = initialBox ? await this.boxService.findOneByIdOrName(boxId, organizationId) : (current as Box)
      return this.toBoxDto(box)
    }
    await this.ensureSubscribed()
    this.assertNotFailed(current.id, current.state, current.errorReason)

    const waitContext = context.active()
    return new Promise<BoxDto>((resolve, reject) => {
      let finished = false
      let timeout: NodeJS.Timeout

      const cleanup = () => {
        const callbacks = this.callbacks.get(boxId)
        callbacks?.delete(handleStateUpdated)
        if (callbacks?.size === 0) this.callbacks.delete(boxId)
        clearTimeout(timeout)
        signal?.removeEventListener('abort', abort)
      }
      const finish = async (eventBox: BoxStateUpdatedEvent['box']) => {
        if (finished) return
        finished = true
        cleanup()
        try {
          onReached?.()
          resolve(await context.with(waitContext, () => this.toBoxDto(eventBox)))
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
        waitSpan?.setAttributes({
          'box.event_state': event.box.state,
          'box.event_desired_state': event.box.desiredState,
          'box.event_pending': event.box.pending,
          'box.event_received_at': Date.now(),
        })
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

      // Re-read after subscribing so an event between the first read and
      // registration cannot leave this waiter sleeping until timeout.
      this.boxService
        .findOneByIdOrName(boxId, organizationId, undefined, undefined, false)
        .then((box) => {
          waitSpan?.setAttributes({
            'box.reread_state': box.state,
            'box.reread_desired_state': box.desiredState,
            'box.reread_pending': box.pending,
            'box.reread_cache': false,
          })
          if (box.state === targetState) return finish(box)
          this.assertNotFailed(box.id, box.state, box.errorReason)
        })
        .catch(fail)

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
  private async toBoxDto(box: BoxStateUpdatedEvent['box']): Promise<BoxDto> {
    return this.boxService.toBoxDto(box, { lastActivityAt: box.updatedAt ? new Date(box.updatedAt) : undefined })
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
   * spent the full wait and is about to fail. Any failure to read it leaves
   * the plain timeout, which was the whole answer before and is still true.
   */
  private async timedOut(
    boxId: string,
    organizationId: string,
    targetState: BoxState,
  ): Promise<RequestTimeoutException> {
    const message = `Timed out waiting for box ${boxId} to reach ${targetState}`
    try {
      const box = await this.boxService.findOneByIdOrName(boxId, organizationId)
      const { progress } = await this.toBoxDto(box)
      if (progress) {
        return new BoxPreparingImageTimeoutError(message, progress, boxId)
      }
    } catch (error) {
      this.logger.warn(`Failed to read what box ${boxId} was waiting on at timeout: ${error}`)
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
