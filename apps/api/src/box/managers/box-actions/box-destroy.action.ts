/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable } from '@nestjs/common'
import { Box } from '../../entities/box.entity'
import { BoxState } from '../../enums/box-state.enum'
import { DONT_SYNC_AGAIN, BoxAction, SyncState, SYNC_AGAIN } from './box.action'
import { RunnerState } from '../../enums/runner-state.enum'
import { RunnerService } from '../../services/runner.service'
import { RunnerAdapterFactory } from '../../runner-adapter/runnerAdapter'
import { BoxRepository } from '../../repositories/box.repository'
import { LockCode, RedisLockProvider } from '../../common/redis-lock.provider'
import { WithSpan } from '../../../common/decorators/otel.decorator'
import { ManagedOutboundBootstrap } from '../../services/managed-outbound-bootstrap'

@Injectable()
export class BoxDestroyAction extends BoxAction {
  constructor(
    protected runnerService: RunnerService,
    protected runnerAdapterFactory: RunnerAdapterFactory,
    protected boxRepository: BoxRepository,
    protected redisLockProvider: RedisLockProvider,
    private readonly outboundBootstrap?: ManagedOutboundBootstrap,
  ) {
    super(runnerService, runnerAdapterFactory, boxRepository, redisLockProvider)
  }

  @WithSpan()
  async run(box: Box, lockCode: LockCode): Promise<SyncState> {
    if (box.state === BoxState.DESTROYED) {
      return DONT_SYNC_AGAIN
    }
    if (await this.outboundBootstrap?.isProtected(box)) {
      if (await this.outboundBootstrap.hasClosedAllocation(box)) {
        await this.updateBoxState(box, BoxState.DESTROYED, lockCode)
        return DONT_SYNC_AGAIN
      }
      const runnerId = box.prevRunnerId ?? box.runnerId
      const runner = runnerId ? await this.runnerService.findOne(runnerId) : undefined
      if (!runner || runner.state !== RunnerState.READY) return DONT_SYNC_AGAIN
      const adapter = await this.runnerAdapterFactory.create(runner)
      const previous = !!box.prevRunnerId
      if ((await this.outboundBootstrap.retire(box, adapter, previous ? 'previous' : 'destroy')) && !previous) {
        await this.updateBoxState(box, BoxState.DESTROYED, lockCode)
      }
      return DONT_SYNC_AGAIN
    }

    if (box.state === BoxState.ARCHIVED) {
      await this.updateBoxState(box, BoxState.DESTROYED, lockCode)
      return DONT_SYNC_AGAIN
    }

    const runner = await this.runnerService.findOneOrFail(box.runnerId)
    if (runner.state !== RunnerState.READY) {
      return DONT_SYNC_AGAIN
    }

    const runnerAdapter = await this.runnerAdapterFactory.create(runner)

    try {
      const boxInfo = await runnerAdapter.boxInfo(box.id)

      if (boxInfo.state === BoxState.DESTROYED) {
        await this.updateBoxState(box, BoxState.DESTROYED, lockCode)
        return DONT_SYNC_AGAIN
      }

      const needsTransition = box.state !== BoxState.DESTROYING
      if (needsTransition || boxInfo.failedDestroyJob) {
        await runnerAdapter.destroyBox(box.id, lockCode)
        if (needsTransition) await this.updateBoxState(box, BoxState.DESTROYING, lockCode)
      }

      return SYNC_AGAIN
    } catch (error) {
      //  if the box is not found on runner, it is already destroyed
      if (error.response?.status === 404 || error.statusCode === 404) {
        await this.updateBoxState(box, BoxState.DESTROYED, lockCode)
        return DONT_SYNC_AGAIN
      }

      throw error
    }
  }
}
