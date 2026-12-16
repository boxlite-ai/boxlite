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
import { LockCode, RedisLockProvider, withRedisTimeout } from '../../common/redis-lock.provider'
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

  protected async canDispatch(box: Box, context: BoxActionContext): Promise<boolean> {
    // A paused process can miss renewal and resume before its timer fires.
    return !context.leaseSignal || this.ownsLock(box.id, context)
  }

  private async ownsLock(boxId: string, { lockCode, leaseSignal }: BoxActionContext): Promise<boolean> {
    if (leaseSignal?.aborted) return false
    const key = getStateChangeLockKey(boxId)
    let owner: LockCode | null
    if (leaseSignal) {
      try {
        owner = await withRedisTimeout(
          this.redisLockProvider.getCode(key),
          1_000,
          'Box ownership read timed out',
          leaseSignal,
        )
      } catch {
        // An unavailable lease check says nothing about the Box or its runner.
        if (!leaseSignal.aborted)
          this.logger.warn(`Cannot verify restore lock for Box ${boxId}, skipping reconciliation`)
        return false
      }
      if (leaseSignal.aborted) return false
    } else {
      owner = await this.redisLockProvider.getCode(key)
    }

    if (owner?.getCode() === lockCode.getCode()) return true
    this.logger.warn(`Box ${boxId} lock expired or changed owners, skipping action`)
    return false
  }

  protected async updateBoxState(
    box: Box,
    state: BoxState,
    context: BoxActionContext,
    options: { errorReason?: string; daemonVersion?: string; failureCode?: string } = {},
  ) {
    if (!(await this.ownsLock(box.id, context))) return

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

    await this.boxRepository.update(box.id, { updateData, entity: box, cause: context.request?.causeFor(box) })
  }
}
