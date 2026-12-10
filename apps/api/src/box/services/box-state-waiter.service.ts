/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { InjectRedis } from '@nestjs-modules/ioredis'
import { BadRequestException, Injectable, Logger, OnModuleDestroy, RequestTimeoutException } from '@nestjs/common'
import { context } from '@opentelemetry/api'
import Redis from 'ioredis'
import { BOX_EVENT_CHANNEL } from '../../common/constants/constants'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'
import { BadRequestError } from '../../exceptions/bad-request.exception'
import { BoxDto } from '../dto/box.dto'
import { Box } from '../entities/box.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxPreparingImageTimeoutError } from '../errors/box-preparing-image-timeout.error'
import { BoxReadinessError } from '../errors/box-readiness.error'
import { BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import { reportedBoxState } from '../utils/box-state.util'
import { BoxService } from './box.service'

const HEARTBEAT_INTERVAL_MS = 5000
const SUBSCRIBER_COMMAND_TIMEOUT_MS = 1000

type InitialWaitBox = Pick<BoxDto, 'id' | 'state' | 'errorReason'>
interface WaitOptions {
  onReached?: () => void
  initialBox?: InitialWaitBox
  recoveryBox?: BoxDto
}

@Injectable()
export class BoxStateWaiterService implements OnModuleDestroy {
  private readonly logger = new Logger(BoxStateWaiterService.name)
  private readonly callbacks = new Map<string, Set<(box: Box) => void>>()
  private redisSubscriber?: Redis
  private awaitSubscription?: () => Promise<boolean>
  private heartbeat?: NodeJS.Timeout

  constructor(
    private readonly boxService: BoxService,
    @InjectRedis() private readonly redis: Redis,
  ) {}

  onModuleDestroy() {
    clearInterval(this.heartbeat)
    const subscriber = this.redisSubscriber
    this.redisSubscriber = undefined
    subscriber?.disconnect()
  }

  @WithInstrumentation('box.state_subscription')
  private ensureSubscribed(): Promise<boolean> {
    if (this.awaitSubscription) return this.awaitSubscription()
    const subscriber = this.redis.duplicate({
      lazyConnect: true,
      enableOfflineQueue: false,
      autoResubscribe: false,
      autoResendUnfulfilledCommands: false,
      connectTimeout: SUBSCRIBER_COMMAND_TIMEOUT_MS,
      commandTimeout: SUBSCRIBER_COMMAND_TIMEOUT_MS,
      disconnectTimeout: 0,
    })
    this.redisSubscriber = subscriber
    let subscribed = false
    let probe: Promise<boolean> | undefined

    const check = (): Promise<boolean> => {
      if (subscriber !== this.redisSubscriber || subscriber.status !== 'ready') return Promise.resolve(false)
      if (probe) return probe

      const connection = subscriber.stream
      const command = subscribed ? subscriber.ping() : subscriber.subscribe(BOX_EVENT_CHANNEL)
      const attempt = command
        .then(() => {
          if (probe !== attempt || subscriber.stream !== connection || subscriber.status !== 'ready') return false
          subscribed = true
          return true
        })
        .catch((error) => {
          // A failed probe belongs to the stream that sent it.
          if (probe === attempt && subscriber.stream === connection && subscriber.status === 'ready') {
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
      subscribed = false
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
    this.heartbeat = setInterval(() => void check(), HEARTBEAT_INTERVAL_MS).unref()
    const initialSubscription = subscriber.connect().then(check, () => false)
    this.awaitSubscription = async () => {
      await initialSubscription
      return subscriber.status === 'ready' && (subscribed || (await check()))
    }
    return initialSubscription
  }

  waitForStarted(
    boxId: string,
    organizationId: string,
    timeoutSeconds: number,
    onStarted?: () => void,
    initialBox?: InitialWaitBox,
  ): Promise<BoxDto> {
    return this.waitForState(boxId, organizationId, BoxState.STARTED, timeoutSeconds, {
      onReached: onStarted,
      initialBox,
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
    const { onReached, initialBox, recoveryBox } = options
    let current = recoveryBox ?? initialBox
    if (recoveryBox?.state === targetState) return recoveryBox

    if (!current || current.state === targetState) {
      const box = await this.boxService.findOneByIdOrName(boxId, organizationId)
      const state = reportedBoxState(box)
      if (state === targetState) {
        onReached?.()
        return this.toBoxDto(box)
      }
      current = { id: box.id, state, errorReason: box.errorReason }
    }
    if (!recoveryBox) this.assertNotFailed(current.id, current.state, current.errorReason)

    const waitContext = context.active()
    return new Promise<BoxDto>((resolve, reject) => {
      let finished = false
      let latestBox: Box | undefined

      const claimResult = () => {
        if (finished) return false
        finished = true
        const callbacks = this.callbacks.get(boxId)
        callbacks?.delete(handleBox)
        if (callbacks?.size === 0) this.callbacks.delete(boxId)
        clearTimeout(timeout)
        return true
      }
      const fail = (error: unknown) => {
        if (claimResult()) reject(error)
      }
      const handleBox = (box: Box) => {
        if (finished) return
        latestBox = box
        const state = reportedBoxState(box)
        if (state === targetState) {
          if (claimResult()) {
            resolve(
              context.with(waitContext, async () => {
                onReached?.()
                return this.toBoxDto(box)
              }),
            )
          }
          return
        }
        try {
          this.assertNotFailed(box.id, state, box.errorReason, Boolean(recoveryBox))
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
  private async toBoxDto(box: Box): Promise<BoxDto> {
    return this.boxService.toBoxDto(box)
  }

  private async atDeadline(
    boxId: string,
    organizationId: string,
    targetState: BoxState,
    { onReached, recoveryBox }: WaitOptions,
    latestBox?: Box,
  ): Promise<BoxDto> {
    let box: Box | undefined
    try {
      const found = await this.boxService.findOneByIdOrName(boxId, organizationId, true)
      if (found.id === boxId) box = found
    } catch (error) {
      this.logger.warn(`Failed to read box ${boxId} at the state wait deadline: ${error}`)
    }

    if (box) {
      const state = reportedBoxState(box)
      if (state === targetState) {
        onReached?.()
        return this.toBoxDto(box)
      }
      this.assertNotFailed(box.id, state, box.errorReason, Boolean(recoveryBox))
    }
    if (recoveryBox) {
      const observed = box ?? latestBox
      return observed ? this.toBoxDto(observed) : recoveryBox
    }

    const message = `Timed out waiting for box ${boxId} to reach ${targetState}`
    if (box) {
      const dto = await this.toBoxDto(box).catch((error) => {
        this.logger.warn(`Failed to read what box ${boxId} was waiting on at timeout: ${error}`)
        return undefined
      })
      if (dto?.progress) throw new BoxPreparingImageTimeoutError(message, dto.progress, boxId)
    }
    throw new RequestTimeoutException({ message, boxId })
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
