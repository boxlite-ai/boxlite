/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ProxyWorkStore } from '../../outbound-proxy/proxy-work.store'
import { Injectable } from '@nestjs/common'
import { Box } from '../../entities/box.entity'
import { BoxState } from '../../enums/box-state.enum'
import { BoxDesiredState } from '../../enums/box-desired-state.enum'
import {
  DONT_SYNC_AGAIN,
  BoxAction,
  BoxActionContext,
  SyncState,
  SYNC_AGAIN,
  BoxActionResult,
  ownsBoxLock,
} from './box.action'
import { RunnerState } from '../../enums/runner-state.enum'
import { RunnerService } from '../../services/runner.service'
import { RunnerAdapterFactory } from '../../runner-adapter/runnerAdapter'
import { BoxRepository } from '../../repositories/box.repository'
import { RedisLockProvider } from '../../common/redis-lock.provider'
import { WithSpan } from '../../../common/decorators/otel.decorator'

@Injectable()
export class BoxDestroyAction extends BoxAction {
  constructor(
    protected runnerService: RunnerService,
    protected runnerAdapterFactory: RunnerAdapterFactory,
    protected boxRepository: BoxRepository,
    protected redisLockProvider: RedisLockProvider,
    private readonly proxyWork?: ProxyWorkStore,
  ) {
    super(runnerService, runnerAdapterFactory, boxRepository, redisLockProvider)
  }

  @WithSpan()
  async run(box: Box, context: BoxActionContext, fenceCommittedSnapshot = false): Promise<BoxActionResult> {
    if (box.state === BoxState.DESTROYED) {
      return { syncState: DONT_SYNC_AGAIN }
    }

    if (await this.proxyWork?.blocksOrdinaryLifecycle(box.id, box.runnerId)) return { syncState: DONT_SYNC_AGAIN }

    if (box.state === BoxState.ARCHIVED) {
      await this.updateBoxState(box, BoxState.DESTROYED, context)
      return { syncState: DONT_SYNC_AGAIN }
    }

    const runner = await this.runnerService.findOneOrFail(box.runnerId)
    const result = (syncState: SyncState): BoxActionResult => ({ syncState, runnerApiVersion: runner.apiVersion })
    if (runner.state !== RunnerState.READY) {
      return result(DONT_SYNC_AGAIN)
    }
    if (fenceCommittedSnapshot && runner.apiVersion !== '2') {
      const live = await this.boxRepository.findWithCheckpointState(box.id)
      Object.assign(box, live.box)
      if (live.checkpointState?.activeJobId || box.desiredState !== BoxDesiredState.DESTROYED) {
        return result(DONT_SYNC_AGAIN)
      }
      return this.run(box, context)
    }

    const runnerAdapter = await this.runnerAdapterFactory.create(runner)

    try {
      const boxInfo = await runnerAdapter.boxInfo(box.id)

      if (boxInfo.state === BoxState.DESTROYED) {
        await this.updateBoxState(box, BoxState.DESTROYED, context)
        return result(DONT_SYNC_AGAIN)
      }

      const needsTransition = box.state !== BoxState.DESTROYING
      if (needsTransition || boxInfo.failedDestroyJob) {
        if (context.leaseSignal && !(await ownsBoxLock(this.redisLockProvider, box.id, context)))
          return result(DONT_SYNC_AGAIN)
        if (fenceCommittedSnapshot || context.leaseSignal) await runnerAdapter.destroyBox(box.id, box)
        else await runnerAdapter.destroyBox(box.id)
        if (needsTransition) await this.updateBoxState(box, BoxState.DESTROYING, context)
      }

      return result(SYNC_AGAIN)
    } catch (error) {
      //  if the box is not found on runner, it is already destroyed
      if (error.response?.status === 404 || error.statusCode === 404) {
        await this.updateBoxState(box, BoxState.DESTROYED, context)
        return result(DONT_SYNC_AGAIN)
      }

      throw error
    }
  }
}
