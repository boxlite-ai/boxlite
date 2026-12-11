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
import { BoxDto } from '../dto/box.dto'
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
type WaitBox = InitialWaitBox & Pick<BoxDto, 'desiredState'>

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
  ): Promise<BoxDto> {
    return this.waitForState(boxId, organizationId, BoxState.STARTED, timeoutSeconds, onStarted, initialBox)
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
  ): Promise<BoxDto> {
    const readBox = async () => {
      try {
        return initialBox?.admitted
          ? await this.boxService.findOneByIdOrName(boxId, organizationId, true)
          : await this.boxService.findOneByIdOrName(boxId, organizationId)
      } catch (error) {
        if (!(error instanceof NotFoundException)) throw error
        if (initialBox?.admitted) {
          throw new InternalServerErrorException({
            message: `Box ${boxId} disappeared after its start was accepted`,
            code: 'internal',
            boxId,
          })
        }
        throw new NotFoundException({ message: error.message, code: 'not_found', boxId })
      }
    }
    // A DTO snapshot cannot supply the cause of a recorded failure.
    const current =
      !initialBox ||
      initialBox.state === targetState ||
      (initialBox.state === BoxState.ERROR && !initialBox.failureCode)
        ? await readBox()
        : initialBox
    await this.assertWaitable(current, targetState)
    if (current.state === targetState) {
      onReached?.()
      return this.toBoxDto(current as Box)
    }
    await this.ensureSubscribed()

    const waitContext = context.active()
    return new Promise<BoxDto>((resolve, reject) => {
      let finished = false
      let timeout: NodeJS.Timeout

      const cleanup = () => {
        const callbacks = this.callbacks.get(boxId)
        callbacks?.delete(handleStateUpdated)
        if (callbacks?.size === 0) this.callbacks.delete(boxId)
        clearTimeout(timeout)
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

      // Re-read after subscribing so an event between the first read and
      // registration cannot leave this waiter sleeping until timeout.
      readBox()
        .then(async (box) => {
          await this.assertWaitable(box, targetState)
          if (box.state === targetState) return finish(box)
        })
        .catch(fail)

      timeout = setTimeout(() => {
        void context
          .with(waitContext, async () => {
            if (finished) return
            const box = await readBox()
            if (finished) return
            await this.assertWaitable(box, targetState)
            if (box.state === targetState) return finish(box)
            fail(await this.timedOut(box, targetState))
          })
          .catch(fail)
      }, timeoutSeconds * 1000)
    })
  }

  @WithInstrumentation('box.state_wait_dto')
  private async toBoxDto(box: BoxStateUpdatedEvent['box']): Promise<BoxDto> {
    return this.boxService.toBoxDto(box)
  }

  private async timedOut(box: Box, targetState: BoxState): Promise<RequestTimeoutException> {
    const boxId = box.id
    const message = `Timed out waiting for box ${boxId} to reach ${targetState}`
    try {
      const { progress } = await this.toBoxDto(box)
      if (progress) {
        return new BoxPreparingImageTimeoutError(message, progress, boxId)
      }
    } catch (error) {
      this.logger.warn(`Failed to read what box ${boxId} was waiting on at timeout: ${error}`)
    }
    // Startup outlives this wait. Keep its identity so callers can inspect it.
    return new RequestTimeoutException({ message, code: 'timeout', boxId })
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
  }
}
