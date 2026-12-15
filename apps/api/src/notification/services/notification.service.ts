/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Logger } from '@nestjs/common'
import { OnEvent } from '@nestjs/event-emitter'
import { NotificationEmitter } from '../gateways/notification-emitter.abstract'
import { BoxEvents } from '../../box/constants/box-events.constants'
import { BoxCreatedEvent } from '../../box/events/box-create.event'
import { isBoxCommerciallyAdmitted } from '../../box/utils/box-admission.util'
import { BoxStateUpdatedEvent } from '../../box/events/box-state-updated.event'
import { BoxState } from '../../box/enums/box-state.enum'
import { VolumeEvents } from '../../box/constants/volume-events'
import { VolumeCreatedEvent } from '../../box/events/volume-created.event'
import { VolumeDto } from '../../box/dto/volume.dto'
import { VolumeStateUpdatedEvent } from '../../box/events/volume-state-updated.event'
import { VolumeLastUsedAtUpdatedEvent } from '../../box/events/volume-last-used-at-updated.event'
import { BoxDesiredStateUpdatedEvent } from '../../box/events/box-desired-state-updated.event'
import { RunnerEvents } from '../../box/constants/runner-events'
import { RunnerDto } from '../../box/dto/runner.dto'
import { RunnerCreatedEvent } from '../../box/events/runner-created.event'
import { RunnerStateUpdatedEvent } from '../../box/events/runner-state-updated.event'
import { RunnerUnschedulableUpdatedEvent } from '../../box/events/runner-unschedulable-updated.event'
import { RegionService } from '../../region/services/region.service'
import { BoxService } from '../../box/services/box.service'
import { InjectRedis } from '@nestjs-modules/ioredis'
import { Redis } from 'ioredis'
import { context } from '@opentelemetry/api'
import { BOX_EVENT_CHANNEL } from '../../common/constants/constants'
import { OnAsyncEvent } from '../../common/decorators/on-async-event.decorator'
import { OrganizationEvents } from '../../organization/constants/organization-events.constant'
import { OrganizationUserRemovedEvent } from '../../organization/events/organization-user-removed.event'
import { startTimedOperation, WithInstrumentation } from '../../common/decorators/otel.decorator'

@Injectable()
export class NotificationService {
  private readonly logger = new Logger(NotificationService.name)

  constructor(
    private readonly notificationEmitter: NotificationEmitter,
    private readonly regionService: RegionService,
    private readonly boxService: BoxService,
    @InjectRedis() private readonly redis: Redis,
  ) {}

  @OnEvent(BoxEvents.CREATED)
  async handleBoxCreated(event: BoxCreatedEvent) {
    if (!isBoxCommerciallyAdmitted(event.box)) return
    await this.publishBoxCreated(event)
  }

  @OnEvent(BoxEvents.ADMITTED)
  async handleBoxAdmitted(event: BoxCreatedEvent) {
    await this.publishBoxCreated(event)
  }

  private async publishBoxCreated(event: BoxCreatedEvent) {
    const dto = await this.boxService.toBoxDto(event.box)
    this.notificationEmitter.emitBoxCreated(dto)
  }

  @OnEvent(BoxEvents.STATE_UPDATED)
  @WithInstrumentation('box.state_notification')
  async handleBoxStateUpdated(event: BoxStateUpdatedEvent) {
    // Readiness waiters need the event before the dashboard DTO is built.
    const { box, oldState, newState } = event
    void this.publishBoxTransition({ box, oldState, newState })
    // External dashboards must not observe a Box they never received a
    // created/admitted event for.
    if (!isBoxCommerciallyAdmitted(event.box)) return
    const terminal = [BoxState.DESTROYING, BoxState.DESTROYED].includes(event.newState)
    const dto = terminal
      ? await this.toBoxDto(event.box)
      : await this.toBoxDto(event.box, { lastActivityAt: event.box.updatedAt })
    this.notificationEmitter.emitBoxStateUpdated(dto, event.oldState, event.newState)
  }

  @WithInstrumentation('box.state_notification_dto')
  private async toBoxDto(box: BoxStateUpdatedEvent['box'], options?: { lastActivityAt?: Date }) {
    return options === undefined ? this.boxService.toBoxDto(box) : this.boxService.toBoxDto(box, options)
  }

  @OnEvent(BoxEvents.DESIRED_STATE_UPDATED)
  async handleBoxDesiredStateUpdated(event: BoxDesiredStateUpdatedEvent) {
    void this.publishBoxTransition(event)
    if (!isBoxCommerciallyAdmitted(event.box)) return
    const dto = await this.boxService.toBoxDto(event.box)
    this.notificationEmitter.emitBoxDesiredStateUpdated(dto, event.oldDesiredState, event.newDesiredState)
  }

  private async publishBoxTransition(event: BoxStateUpdatedEvent | BoxDesiredStateUpdatedEvent): Promise<void> {
    const attributes = { component: NotificationService.name, method: 'publishBoxTransition' }
    const timed = startTimedOperation('box.state_notification_publish', attributes, attributes)
    // Readiness waiters need the state as soon as it is observed, before dashboard metadata is loaded.
    return context.with(timed.ctx, async () => {
      try {
        await this.redis.publish(BOX_EVENT_CHANNEL, JSON.stringify(event))
        timed.finish()
      } catch (error) {
        timed.finish('error', error)
        this.logger.error('Failed to publish box state for readiness waiters', error)
      }
    })
  }

  @OnEvent(VolumeEvents.CREATED)
  async handleVolumeCreated(event: VolumeCreatedEvent) {
    const dto = VolumeDto.fromVolume(event.volume)
    this.notificationEmitter.emitVolumeCreated(dto)
  }

  @OnEvent(VolumeEvents.STATE_UPDATED)
  async handleVolumeStateUpdated(event: VolumeStateUpdatedEvent) {
    const dto = VolumeDto.fromVolume(event.volume)
    this.notificationEmitter.emitVolumeStateUpdated(dto, event.oldState, event.newState)
  }

  @OnEvent(VolumeEvents.LAST_USED_AT_UPDATED)
  async handleVolumeLastUsedAtUpdated(event: VolumeLastUsedAtUpdatedEvent) {
    const dto = VolumeDto.fromVolume(event.volume)
    this.notificationEmitter.emitVolumeLastUsedAtUpdated(dto)
  }

  @OnEvent(RunnerEvents.CREATED)
  async handleRunnerCreated(event: RunnerCreatedEvent) {
    const dto = RunnerDto.fromRunner(event.runner)
    const organizationId = await this.regionService.getOrganizationId(event.runner.region)
    if (organizationId !== undefined) {
      this.notificationEmitter.emitRunnerCreated(dto, organizationId)
    }
  }

  @OnEvent(RunnerEvents.STATE_UPDATED)
  async handleRunnerStateUpdated(event: RunnerStateUpdatedEvent) {
    const dto = RunnerDto.fromRunner(event.runner)
    const organizationId = await this.regionService.getOrganizationId(event.runner.region)
    if (organizationId !== undefined) {
      this.notificationEmitter.emitRunnerStateUpdated(dto, organizationId, event.oldState, event.newState)
    }
  }

  // After commit, so a socket that reconnects after the eviction fails the gateway's
  // membership check. One whose check ran just before the commit can still join the
  // room afterwards, and stays until it disconnects. Best-effort: the removal has
  // committed, so an eviction failure is logged, not thrown.
  @OnAsyncEvent({ event: OrganizationEvents.USER_REMOVED })
  async handleOrganizationUserRemoved(event: OrganizationUserRemovedEvent) {
    event.afterCommit(async () => {
      try {
        this.notificationEmitter.leaveOrganizationRoom(event.userId, event.organizationId)
      } catch (error) {
        this.logger.error(`Failed to evict user ${event.userId} from organization room ${event.organizationId}:`, error)
      }
    })
  }

  @OnEvent(RunnerEvents.UNSCHEDULABLE_UPDATED)
  async handleRunnerUnschedulableUpdated(event: RunnerUnschedulableUpdatedEvent) {
    const dto = RunnerDto.fromRunner(event.runner)
    const organizationId = await this.regionService.getOrganizationId(event.runner.region)
    if (organizationId !== undefined) {
      this.notificationEmitter.emitRunnerUnschedulableUpdated(dto, organizationId)
    }
  }
}
