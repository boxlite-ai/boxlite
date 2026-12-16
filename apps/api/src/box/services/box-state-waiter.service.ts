/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { InjectRedis } from '@nestjs-modules/ioredis'
import {
  BadRequestException,
  Injectable,
  Logger,
  OnModuleDestroy,
  OnModuleInit,
  RequestTimeoutException,
} from '@nestjs/common'
import { context } from '@opentelemetry/api'
import Redis from 'ioredis'
import { BOX_EVENT_CHANNEL } from '../../common/constants/constants'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'
import { TypedConfigService } from '../../config/typed-config.service'
import { BadRequestError } from '../../exceptions/bad-request.exception'
import { BoxDto } from '../dto/box.dto'
import { Box } from '../entities/box.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxPreparingImageTimeoutError } from '../errors/box-preparing-image-timeout.error'
import { BoxReadinessError } from '../errors/box-readiness.error'
import { BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import { BoxService } from './box.service'

const HEARTBEAT_INTERVAL_MS = 5000
const SUBSCRIBER_COMMAND_TIMEOUT_MS = 1000
const FRESH_STATE_READ_FALLBACK_DELAY_MS = 2_000
const TIMED_OUT_DIAGNOSTIC_READ_DEADLINE_MS = 2_000

type InitialWaitBox = Pick<BoxDto, 'id' | 'state' | 'errorReason'> & { freshFromInsert?: boolean }
interface WaitOptions {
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
  private awaitSubscription?: () => Promise<boolean>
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
  private async ensureSubscribed(): Promise<boolean> {
    if (this.awaitSubscription) return this.awaitSubscription()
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

    const check = (fromHeartbeat = false): Promise<boolean> => {
      if (subscriber !== this.redisSubscriber || subscriber.status !== 'ready') return Promise.resolve(false)
      if (probe) return probe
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
      probe = attempt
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
    this.awaitSubscription = async () => {
      await initialSubscription
      return subscriber.status === 'ready' && (this.subscriptionReady || (await check()))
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
  ): Promise<BoxDto> {
    return this.waitForState(boxId, organizationId, BoxState.STARTED, timeoutSeconds, {
      onReached: onStarted,
      initialBox,
      signal,
    })
  }

  waitForStopped(boxId: string, organizationId: string, timeoutSeconds: number): Promise<BoxDto> {
    return this.waitForState(boxId, organizationId, BoxState.STOPPED, timeoutSeconds)
  }

  waitForStartedOrCurrent(box: BoxDto, organizationId: string, timeoutSeconds: number): Promise<BoxDto> {
    return this.waitForState(box.id, organizationId, BoxState.STARTED, timeoutSeconds, { recoveryBox: box })
  }

  @WithInstrumentation('box.state_wait')
  private async waitForState(
    boxId: string,
    organizationId: string,
    targetState: BoxState,
    timeoutSeconds: number,
    options: WaitOptions = {},
  ): Promise<BoxDto> {
    const { onReached, initialBox, recoveryBox, signal } = options
    if (signal?.aborted) throw this.abortError()
    let current = recoveryBox ?? initialBox
    if (recoveryBox?.state === targetState) return recoveryBox

    if (!current || current.state === targetState) {
      const box = await this.boxService.findOneByIdOrName(boxId, organizationId)
      if (signal?.aborted) throw this.abortError()
      if (box.state === targetState) {
        onReached?.()
        return this.toBoxDto(box, { lastActivityAt: box.updatedAt })
      }
      current = box
    }
    if (!recoveryBox) this.assertNotFailed(current.id, current.state, current.errorReason)

    const waitContext = context.active()
    return new Promise<BoxDto>((resolve, reject) => {
      let finished = false
      let latestBox: Box | undefined
      let freshReadTimer: NodeJS.Timeout | undefined

      const claimResult = () => {
        if (finished) return false
        finished = true
        const callbacks = this.callbacks.get(boxId)
        callbacks?.delete(handleBox)
        if (callbacks?.size === 0) this.callbacks.delete(boxId)
        clearTimeout(timeout)
        clearTimeout(freshReadTimer)
        signal?.removeEventListener('abort', abort)
        return true
      }
      const fail = (error: unknown) => {
        if (claimResult()) reject(error)
      }
      const abort = () => fail(this.abortError())
      const handleBox = (box: Box) => {
        if (finished) return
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
          this.assertNotFailed(box.id, box.state, box.errorReason, Boolean(recoveryBox))
        } catch (error) {
          fail(error)
        }
      }

      const timeout = setTimeout(() => {
        if (!claimResult()) return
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
          this.boxService
            .findOneByIdOrName(boxId, organizationId, undefined, undefined, false)
            .then(handleBox)
            .catch((error) => {
              if (finished) return
              if (error instanceof BoxReadinessError || error instanceof BadRequestException) {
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
      void this.ensureSubscribed()
        .then(async (subscribed) => {
          if (!subscribed || finished || recoveryBox) return
          handleBox(await this.boxService.findOneByIdOrName(boxId, organizationId))
        })
        .catch(fail)
    })
  }

  @WithInstrumentation('box.state_wait_dto')
  private async toBoxDto(box: Box, options: { lastActivityAt?: Date | null } = {}): Promise<BoxDto> {
    return this.boxService.toBoxDto(box, options)
  }

  private async atDeadline(
    boxId: string,
    organizationId: string,
    targetState: BoxState,
    { onReached, recoveryBox, signal }: WaitOptions,
    latestBox?: Box,
  ): Promise<BoxDto> {
    const observation = this.readDeadlineState(boxId, organizationId, targetState, recoveryBox, latestBox)
    if (recoveryBox) return (await observation).dto

    // Keep the REST diagnostic read and DTO enrichment under the same deadline.
    let deadline: NodeJS.Timeout | undefined
    try {
      const result = await Promise.race([
        observation,
        new Promise<never>((_, reject) => {
          deadline = setTimeout(() => {
            this.logger.warn(`Deadline lookup for box ${boxId} exceeded its diagnostic deadline`)
            reject(
              new RequestTimeoutException({
                message: `Timed out waiting for box ${boxId} to reach ${targetState}`,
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
    recoveryBox?: BoxDto,
    latestBox?: Box,
  ): Promise<{ dto: BoxDto; reached: boolean }> {
    let box: Box | undefined
    try {
      const found = await this.boxService.findOneByIdOrName(boxId, organizationId, true)
      if (found.id === boxId) box = found
    } catch (error) {
      this.logger.warn(`Failed to read box ${boxId} at the state wait deadline: ${error}`)
    }

    const reached = box?.state === targetState
    if (box && !reached) this.assertNotFailed(box.id, box.state, box.errorReason, Boolean(recoveryBox))

    if (recoveryBox) {
      const observed = box ?? latestBox
      if (!observed) return { dto: recoveryBox, reached: false }
      const lastActivityAt = recoveryBox.lastActivityAt ? new Date(recoveryBox.lastActivityAt) : null
      return { dto: await this.toBoxDto(observed, { lastActivityAt }), reached }
    }

    const message = `Timed out waiting for box ${boxId} to reach ${targetState}`
    if (box) {
      const options = { lastActivityAt: box.updatedAt }
      if (reached) return { dto: await this.toBoxDto(box, options), reached }

      const dto = await this.toBoxDto(box, options).catch((error) => {
        this.logger.warn(`Failed to read what box ${boxId} was waiting on at timeout: ${error}`)
        return undefined
      })
      if (dto?.progress) throw new BoxPreparingImageTimeoutError(message, dto.progress, boxId)
    }
    throw new RequestTimeoutException({ message, boxId })
  }

  private abortError(): Error {
    const error = new Error('Box state wait aborted')
    error.name = 'AbortError'
    return error
  }

  private assertNotFailed(boxId: string, state: BoxState, errorReason?: string | null, dashboardRecovery = false) {
    if (state === BoxState.ERROR) {
      if (dashboardRecovery) throw new BadRequestError(`Box failed to start: ${errorReason}`)
      throw new BoxReadinessError({
        message: `Box state transition failed: ${errorReason || 'Unknown error'}`,
        code: 'BOX_STATE_TRANSITION_FAILED',
        boxId,
      })
    }
    if (!dashboardRecovery && (state === BoxState.DESTROYED || state === BoxState.DESTROYING)) {
      throw new BadRequestException('Box has been destroyed and cannot be resumed')
    }
  }
}
