/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Logger } from '@nestjs/common'
import { RunnerService } from '../../services/runner.service'
import { RunnerAdapterFactory } from '../../runner-adapter/runnerAdapter'
import { Box } from '../../entities/box.entity'
import { BoxRepository } from '../../repositories/box.repository'
import { BoxState } from '../../enums/box-state.enum'
import { getStateChangeLockKey } from '../../utils/lock-key.util'
import { LockCode, RedisLockProvider } from '../../common/redis-lock.provider'
import type { BoxStateRequest } from '../../events/box-state-updated.event'

export const SYNC_AGAIN = 'sync-again'
export const DONT_SYNC_AGAIN = 'dont-sync-again'
export type SyncState = typeof SYNC_AGAIN | typeof DONT_SYNC_AGAIN
export type BoxActionResult = { syncState: SyncState; runnerApiVersion?: string }
export type BoxActionContext = { lockCode: LockCode; request?: BoxStateRequest; leaseSignal?: AbortSignal }

@Injectable()
export abstract class BoxAction {
  protected readonly logger = new Logger(BoxAction.name)

  constructor(
    protected readonly runnerService: RunnerService,
    protected runnerAdapterFactory: RunnerAdapterFactory,
    protected readonly boxRepository: BoxRepository,
    protected readonly redisLockProvider: RedisLockProvider,
  ) {}

  abstract run(box: Box, context: BoxActionContext): Promise<SyncState | BoxActionResult>

  protected async canDispatch(box: Box, { lockCode, leaseSignal }: BoxActionContext): Promise<boolean> {
    if (!leaseSignal) return true
    if (leaseSignal.aborted) return false
    // A paused process can miss renewal and resume before its timer fires.
    const owner = await this.redisLockProvider.getCode(getStateChangeLockKey(box.id))
    return !leaseSignal.aborted && owner?.getCode() === lockCode.getCode()
  }

  protected async updateBoxState(
    box: Box,
    state: BoxState,
    { lockCode, request, leaseSignal }: BoxActionContext,
    options: { errorReason?: string; daemonVersion?: string; failureCode?: string } = {},
  ) {
    //  check if the lock code is still valid
    const lockKey = getStateChangeLockKey(box.id)
    const currentLockCode = await this.redisLockProvider.getCode(lockKey)
    if (leaseSignal?.aborted) return

    if (currentLockCode === null) {
      this.logger.warn(
        `no lock code found - state update action expired - skipping - boxId: ${box.id} - state: ${state}`,
      )
      return
    }

    if (lockCode.getCode() !== currentLockCode.getCode()) {
      this.logger.warn(
        `lock code mismatch - state update action expired - skipping - boxId: ${box.id} - state: ${state}`,
      )
      return
    }

    if (!box.pending) {
      const err = new Error(`box ${box.id} is not in a pending state`)
      this.logger.error(err)
      return
    }

    const updateData: Partial<Box> = { state }
    if (state === BoxState.ERROR) {
      updateData.recoverable = false
      updateData.failureCode = options.failureCode ?? null
    }
    if (options.errorReason !== undefined) updateData.errorReason = options.errorReason
    if (box.state === BoxState.ERROR && !box.errorReason) {
      updateData.errorReason = 'Box is in error state during update'
      updateData.recoverable = false
    }
    if (options.daemonVersion !== undefined) updateData.daemonVersion = options.daemonVersion

    await this.boxRepository.update(box.id, { updateData, entity: box, cause: request?.causeFor(box) })
  }
}
