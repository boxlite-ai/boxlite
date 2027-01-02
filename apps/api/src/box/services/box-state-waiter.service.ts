/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { InjectRedis } from '@nestjs-modules/ioredis'
import {
  ConflictException,
  HttpException,
  InternalServerErrorException,
  NotFoundException,
  Injectable,
  Logger,
  OnModuleDestroy,
  OnModuleInit,
  RequestTimeoutException,
} from '@nestjs/common'
import { context } from '@opentelemetry/api'
import Redis from 'ioredis'
import { BOX_EVENT_CHANNEL } from '../../common/constants/constants'
import { runTimedOperation, WithInstrumentation } from '../../common/decorators/otel.decorator'
import { type FlightWaitOwner, startFlightWait, trackFlight } from '../../common/utils/singleflight.util'
import { TypedConfigService } from '../../config/typed-config.service'
import { BadRequestError } from '../../exceptions/bad-request.exception'
import { BoxDto } from '../dto/box.dto'
import { Box } from '../entities/box.entity'
import { CHECKPOINT_CANCELLED_FOR_DELETION } from '../constants/checkpoint-deletion'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxPreparingImageTimeoutError } from '../errors/box-preparing-image-timeout.error'
import { BoxFailure, BoxReadinessError } from '../errors/box-readiness.error'
import { BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import { BoxService } from './box.service'

const HEARTBEAT_INTERVAL_MS = 5000
const SUBSCRIBER_COMMAND_TIMEOUT_MS = 1000
const FRESH_STATE_READ_FALLBACK_DELAY_MS = 2_000
const TIMED_OUT_DIAGNOSTIC_READ_DEADLINE_MS = 2_000

export type BoxStateWaitCaller = 'create' | 'start' | 'resume'
type SubscriptionJoin = (pending: Promise<boolean>) => void

// `admitted` marks a wait that follows an identity this request admitted. From then on a missing
// row is the platform losing the Box, not the caller naming one that never existed.
type InitialWaitBox = BoxFailure &
  Pick<BoxDto, 'id'> &
  Partial<Pick<BoxDto, 'state'>> & { admitted?: true; freshFromInsert?: boolean; speculative?: true }
type WaitBox = InitialWaitBox & Partial<Pick<BoxDto, 'desiredState'>>

// What ends a wait before its target: the Box's recorded failure, a state it
// cannot reach the target from, or an admitted Box the platform has lost. A
// failed read is neither.
function isWaitRefusal(error: unknown): error is HttpException {
  return (
    error instanceof BoxReadinessError ||
    error instanceof NotFoundException ||
    error instanceof ConflictException ||
    error instanceof InternalServerErrorException
  )
}

// A timeout diagnosis supplies a public status without acting as a live state
// event that would abort pending admission or stop the preview proxy polling.
export class WaitTimeoutDiagnosis extends HttpException {}

class AdmittedBoxMissing extends InternalServerErrorException {}
interface WaitOptions extends FlightWaitOwner {
  onReached?: () => void
  initialBox?: InitialWaitBox
  recoveryBox?: BoxDto
  signal?: AbortSignal
}

@Injectable()
export class BoxStateWaiterService implements OnModuleInit, OnModuleDestroy {
  private readonly logger = new Logger(BoxStateWaiterService.name)
  private readonly callbacks = new Map<string, Set<(box: Box) => void>>()
  private redisSubscriber?: Redis
  private subscriptionReady = false
  private awaitSubscription?: (onJoin?: SubscriptionJoin) => Promise<boolean>
  private heartbeat?: NodeJS.Timeout

  constructor(
    private readonly boxService: BoxService,
    @InjectRedis() private readonly redis: Redis,
    private readonly config: TypedConfigService,
  ) {}

  onModuleInit(): void {
    if (this.config.get('skipConnections')) return
    void this.ensureSubscribed().catch((error) =>
      this.logger.warn(`Failed to start the Box event subscriber: ${error}`),
    )
  }

  onModuleDestroy() {
    clearInterval(this.heartbeat)
    const subscriber = this.redisSubscriber
    this.redisSubscriber = undefined
    this.subscriptionReady = false
    subscriber?.disconnect()
  }

  @WithInstrumentation('box.state_subscription')
  private async ensureSubscribed(onJoin?: SubscriptionJoin): Promise<boolean> {
    if (this.awaitSubscription) return this.awaitSubscription(onJoin)
    const subscriber = this.redis.duplicate({
      lazyConnect: true,
      enableAutoPipelining: false,
      enableOfflineQueue: false,
      autoResubscribe: false,
      autoResendUnfulfilledCommands: false,
      connectTimeout: SUBSCRIBER_COMMAND_TIMEOUT_MS,
      commandTimeout: SUBSCRIBER_COMMAND_TIMEOUT_MS,
      disconnectTimeout: 0,
    })
    this.redisSubscriber = subscriber
    let probe: Promise<boolean> | undefined
    let subscriptionDenied = false

    const check = (fromHeartbeat = false, onJoin?: SubscriptionJoin): Promise<boolean> => {
      if (subscriber !== this.redisSubscriber || subscriber.status !== 'ready') return Promise.resolve(false)
      if (probe) {
        onJoin?.(probe)
        return probe
      }
      if (subscriptionDenied && !fromHeartbeat) return Promise.resolve(false)

      const connection = subscriber.stream
      const command = this.subscriptionReady ? subscriber.ping() : subscriber.subscribe(BOX_EVENT_CHANNEL)
      const attempt = command
        .then(() => {
          if (probe !== attempt || subscriber.stream !== connection || subscriber.status !== 'ready') return false
          subscriptionDenied = false
          this.subscriptionReady = true
          return true
        })
        .catch((error) => {
          // A failed probe belongs to the stream that sent it.
          if (probe === attempt && subscriber.stream === connection && subscriber.status === 'ready') {
            if (!this.subscriptionReady && error instanceof Error && /^NOPERM\b/.test(error.message)) {
              if (!subscriptionDenied) this.logger.warn(`Redis denied the Box event subscription: ${error.message}`)
              subscriptionDenied = true
              return false
            }
            this.logger.warn(`Box event subscriber did not respond: ${error}`)
            connection.destroy()
          }
          return false
        })
        .finally(() => {
          if (probe === attempt) probe = undefined
        })
      probe = trackFlight(attempt)
      return attempt
    }

    subscriber.on('ready', () => void check())
    subscriber.on('close', () => {
      probe = undefined
      subscriptionDenied = false
      this.subscriptionReady = false
    })
    subscriber.on('error', (error) => this.logger.warn(`Box event subscriber connection failed: ${error.message}`))
    subscriber.on('message', (channel, message) => {
      if (channel !== BOX_EVENT_CHANNEL) return
      try {
        const { box } = JSON.parse(message) as BoxStateUpdatedEvent
        for (const callback of this.callbacks.get(box.id) ?? []) callback(box)
      } catch (error) {
        this.logger.error('Failed to process box state updated event:', error)
      }
    })
    this.heartbeat = setInterval(() => void check(true), HEARTBEAT_INTERVAL_MS).unref()
    const initialSubscription = subscriber.connect().then(
      () => check(),
      () => false,
    )
    // Every later caller awaits the same promise, even after it has settled.
    let connecting = true
    const connected = () => {
      connecting = false
    }
    void trackFlight(initialSubscription).then(connected, connected)
    this.awaitSubscription = async (onJoin) => {
      if (connecting) onJoin?.(initialSubscription)
      await initialSubscription
      return subscriber.status === 'ready' && (this.subscriptionReady || (await check(false, onJoin)))
    }
    return initialSubscription
  }

  waitForStarted(
    boxId: string,
    organizationId: string,
    timeoutSeconds: number,
    onStarted?: () => void,
    initialBox?: InitialWaitBox,
    signal?: AbortSignal,
    caller?: BoxStateWaitCaller,
  ): Promise<BoxDto> {
    return this.timedWait(caller, () =>
      this.waitForState(boxId, organizationId, BoxState.STARTED, timeoutSeconds, {
        onReached: onStarted,
        initialBox,
        signal,
      }),
    )
  }

  waitForStopped(
    boxId: string,
    organizationId: string,
    timeoutSeconds: number,
    caller?: BoxStateWaitCaller,
  ): Promise<BoxDto> {
    return this.timedWait(caller, () => this.waitForState(boxId, organizationId, BoxState.STOPPED, timeoutSeconds))
  }

  waitForStartedOrCurrent(box: BoxDto, organizationId: string, timeoutSeconds: number): Promise<BoxDto> {
    return this.timedWait(undefined, () =>
      this.waitForState(box.id, organizationId, BoxState.STARTED, timeoutSeconds, { recoveryBox: box }),
    )
  }

  private timedWait(caller: BoxStateWaitCaller | undefined, fn: () => Promise<BoxDto>): Promise<BoxDto> {
    const attrs = { component: BoxStateWaiterService.name, method: 'waitForState', ...(caller ? { caller } : {}) }
    return runTimedOperation('box.state_wait', attrs, fn)
  }

  private async waitForState(
    boxId: string,
    organizationId: string,
    targetState: BoxState,
    timeoutSeconds: number,
    options: WaitOptions = {},
  ): Promise<BoxDto> {
    const { onReached, initialBox, recoveryBox, signal } = options
    if (signal?.aborted) throw this.abortError()
    // Only a fresh read skips the cache; the others stay on the normal returnDestroyed=false lane.
    const lookup = async (fresh = false) => {
      if (initialBox?.speculative) return this.boxService.findCreatingBox(boxId, organizationId)
      try {
        if (!initialBox?.admitted) {
          return fresh
            ? await this.boxService.findOneByIdOrName(boxId, organizationId, undefined, undefined, false)
            : await this.boxService.findOneByIdOrName(
                boxId,
                organizationId,
                undefined,
                undefined,
                true,
                'id-or-name',
                options,
              )
        }
        const box = await this.boxService.findOneByIdOrName(
          boxId,
          organizationId,
          undefined,
          undefined,
          !fresh,
          'id',
          options,
        )
        if (box.id !== boxId) throw new NotFoundException()
        return box
      } catch (error) {
        if (!(error instanceof NotFoundException)) throw error
        if (initialBox?.admitted) {
          const persisted = await this.probeAdmittedBox(boxId, organizationId)
          await this.assertWaitable(persisted, targetState)
          throw error
        }
        throw new NotFoundException({ message: error.message, code: 'not_found', boxId })
      }
    }
    let current = recoveryBox ?? initialBox
    if (recoveryBox?.state === targetState) return recoveryBox

    if (!current?.state || current.state === targetState) {
      const box = await lookup()
      if (signal?.aborted) throw this.abortError()
      if (box.state === targetState) {
        onReached?.()
        return this.toBoxDto(box, { lastActivityAt: box.updatedAt })
      }
      current = box
    }
    if (!recoveryBox) {
      if (current === initialBox && initialBox.state === BoxState.ERROR && !initialBox.failureCode) {
        const persisted = await lookup()
        if (persisted.state === BoxState.ERROR) await this.assertWaitable(persisted, targetState)
      }
      const refusal = this.assertWaitable(current, targetState)
      if (refusal) await refusal
    }

    const waitContext = context.active()
    return new Promise<BoxDto>((resolve, reject) => {
      let finished = false
      let diagnosingFailure = false
      let latestBox: Box | undefined
      let freshReadTimer: NodeJS.Timeout | undefined
      let subscriptionWait: ReturnType<typeof startFlightWait> | undefined

      const claimResult = (status: 'success' | 'error' | 'timeout' = 'success') => {
        if (finished) return false
        finished = true
        subscriptionWait?.finish(status)
        options.finishFlightWait?.(status)
        const callbacks = this.callbacks.get(boxId)
        callbacks?.delete(handleBox)
        if (callbacks?.size === 0) this.callbacks.delete(boxId)
        clearTimeout(timeout)
        clearTimeout(freshReadTimer)
        signal?.removeEventListener('abort', abort)
        return true
      }
      const fail = (error: unknown) => {
        if (claimResult('error')) reject(error)
      }
      const abort = () => fail(this.abortError())
      const handleBox = (box: Box) => {
        if (finished || diagnosingFailure) return
        latestBox = box
        if (box.state === targetState) {
          if (claimResult()) {
            resolve(
              context.with(waitContext, async () => {
                onReached?.()
                return this.toBoxDto(box, {
                  lastActivityAt: !recoveryBox && box.updatedAt ? new Date(box.updatedAt) : undefined,
                })
              }),
            )
          }
          return
        }
        try {
          const refusal = context.with(waitContext, () => this.assertWaitable(box, targetState, Boolean(recoveryBox)))
          if (refusal) {
            diagnosingFailure = true
            void refusal.catch(fail)
          }
        } catch (error) {
          fail(error)
        }
      }

      const timeout = setTimeout(() => {
        if (!claimResult('timeout')) return
        resolve(
          context.with(waitContext, () => this.atDeadline(boxId, organizationId, targetState, options, latestBox)),
        )
      }, timeoutSeconds * 1000)

      const callbacks = this.callbacks.get(boxId) ?? new Set()
      callbacks.add(handleBox)
      this.callbacks.set(boxId, callbacks)
      signal?.addEventListener('abort', abort, { once: true })
      if (signal?.aborted) {
        abort()
        return
      }

      if (!recoveryBox) {
        // Arm the fresh read independently of the subscription and cached read.
        // A fast notification cancels it. A stalled Redis connection cannot delay it.
        freshReadTimer = setTimeout(() => {
          lookup(true)
            .then(handleBox)
            .catch((error) => {
              if (finished) return
              if (isWaitRefusal(error)) {
                fail(error)
                return
              }
              this.logger.warn(`Fresh state read for box ${boxId} failed: ${error}`)
            })
        }, FRESH_STATE_READ_FALLBACK_DELAY_MS)

        // A newly inserted Box has no cache entry. Skip the immediate read only
        // when the subscription was already active as we registered the callback.
        if (initialBox?.freshFromInsert && this.subscriptionReady && this.redisSubscriber?.status === 'ready') return
      }

      // Close the gap between the initial read and subscription on the event path.
      // The request's deadline also applies while Redis is connecting.
      void this.ensureSubscribed((pending) => {
        if (finished) return
        const wait = startFlightWait('box.state_subscription_sf_wait', pending)
        subscriptionWait = wait
        void pending.then(
          (subscribed) => wait.finish(subscribed ? 'success' : 'error'),
          () => wait.finish('error'),
        )
      })
        .then(async (subscribed) => {
          if (!subscribed || finished || recoveryBox) return
          handleBox(await lookup())
        })
        .catch(fail)
    })
  }

  @WithInstrumentation('box.state_wait_dto')
  private async toBoxDto(box: Box, options: { lastActivityAt?: Date | null } = {}): Promise<BoxDto> {
    return this.boxService.toBoxDto(box, options)
  }

  private async probeAdmittedBox(boxId: string, organizationId: string): Promise<Box> {
    try {
      const box = await this.boxService.findOneByIdOrName(boxId, organizationId, true, undefined, false)
      if (box.id === boxId) return box
    } catch (error) {
      if (!(error instanceof NotFoundException)) throw error
    }
    throw new AdmittedBoxMissing({
      message: `Box ${boxId} disappeared after its start was accepted`,
      code: 'internal',
      boxId,
    })
  }

  private async atDeadline(
    boxId: string,
    organizationId: string,
    targetState: BoxState,
    options: WaitOptions,
    latestBox?: Box,
  ): Promise<BoxDto> {
    const { onReached, recoveryBox, signal } = options
    const observation = this.readDeadlineState(boxId, organizationId, targetState, options, latestBox)
    if (recoveryBox) return (await observation).dto

    // Keep the REST diagnostic read and DTO enrichment under the same deadline.
    let deadline: NodeJS.Timeout | undefined
    try {
      const result = await Promise.race([
        observation,
        new Promise<never>((_, reject) => {
          deadline = setTimeout(() => {
            options.finishFlightWait?.('timeout')
            this.logger.warn(`Deadline lookup for box ${boxId} exceeded its diagnostic deadline`)
            reject(
              new RequestTimeoutException({
                message: `Timed out waiting for box ${boxId} to reach ${targetState}`,
                code: 'timeout',
                boxId,
              }),
            )
          }, TIMED_OUT_DIAGNOSTIC_READ_DEADLINE_MS)
        }),
      ])
      if (result.reached && !signal?.aborted) onReached?.()
      return result.dto
    } finally {
      clearTimeout(deadline)
    }
  }

  private async readDeadlineState(
    boxId: string,
    organizationId: string,
    targetState: BoxState,
    options: WaitOptions,
    latestBox?: Box,
  ): Promise<{ dto: BoxDto; reached: boolean }> {
    const { recoveryBox, initialBox } = options
    let box: Box | undefined
    try {
      const lookup = initialBox?.speculative
        ? this.boxService.findCreatingBox(boxId, organizationId)
        : this.boxService.findOneByIdOrName(boxId, organizationId, true, undefined, true, 'id-or-name', options)
      const found = await lookup.catch((error) => {
        if (initialBox?.speculative) throw error
        if (initialBox?.admitted && error instanceof NotFoundException) return undefined
        throw error
      })
      if (found?.id === boxId) box = found
      else if (initialBox?.admitted) box = await this.probeAdmittedBox(boxId, organizationId)
    } catch (error) {
      if (error instanceof AdmittedBoxMissing) {
        throw new WaitTimeoutDiagnosis(error.getResponse(), error.getStatus(), { cause: error })
      }
      this.logger.warn(`Failed to read box ${boxId} at the state wait deadline: ${error}`)
    }

    const reached = box?.state === targetState
    const message = `Timed out waiting for box ${boxId} to reach ${targetState}`
    if (box && !reached) {
      try {
        await this.assertWaitable(box, targetState, Boolean(recoveryBox))
        if (!recoveryBox && box.state === BoxState.ARCHIVED) {
          throw new ConflictException({ message, code: 'invalid_state', boxId })
        }
      } catch (error) {
        if (isWaitRefusal(error)) {
          throw new WaitTimeoutDiagnosis(error.getResponse(), error.getStatus(), { cause: error })
        }
        throw error
      }
    }

    if (recoveryBox) {
      const observed = box ?? latestBox
      if (!observed) return { dto: recoveryBox, reached: false }
      const lastActivityAt = recoveryBox.lastActivityAt ? new Date(recoveryBox.lastActivityAt) : null
      return { dto: await this.toBoxDto(observed, { lastActivityAt }), reached }
    }

    if (box) {
      const options = { lastActivityAt: box.updatedAt }
      if (reached) return { dto: await this.toBoxDto(box, options), reached }

      const dto = await this.toBoxDto(box, options).catch((error) => {
        this.logger.warn(`Failed to read what box ${boxId} was waiting on at timeout: ${error}`)
        return undefined
      })
      if (dto?.progress) throw new BoxPreparingImageTimeoutError(message, dto.progress, boxId)
    }
    throw new RequestTimeoutException({ message, code: 'timeout', boxId })
  }

  private abortError(): Error {
    const error = new Error('Box state wait aborted')
    error.name = 'AbortError'
    return error
  }

  private assertWaitable(box: WaitBox, targetState: BoxState, dashboardRecovery = false): Promise<void> | undefined {
    if (dashboardRecovery) {
      if (box.state === BoxState.ERROR) throw new BadRequestError(`Box failed to start: ${box.errorReason}`)
      return undefined
    }
    const boxId = box.id
    const deleting = box.desiredState === BoxDesiredState.DESTROYED
    if (box.state === BoxState.DESTROYED) {
      throw new NotFoundException({ message: `Box ${boxId} not found`, code: 'not_found', boxId })
    }
    if (deleting && box.state === BoxState.ERROR && box.errorReason === CHECKPOINT_CANCELLED_FOR_DELETION) {
      throw new ConflictException({ message: `Box ${boxId} is being deleted`, code: 'invalid_state', boxId })
    }
    if (box.state === BoxState.ERROR) {
      if (!deleting) throw new BoxReadinessError(box, boxId)
      return this.boxService.readinessError(box).then((error) => Promise.reject(error))
    }
    if (box.state === BoxState.DESTROYING) {
      throw new ConflictException({ message: `Box ${boxId} cannot reach ${targetState}`, code: 'invalid_state', boxId })
    }
    return undefined
  }
}
