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
export const SYNC_BUDGET_MS = 10_000
export type BoxActionContext = {
  lockCode: LockCode
  request?: BoxStateRequest
  leaseSignal?: AbortSignal
  deadline?: number
}

// A paused process can lose either kind of lock before the renewal timer runs.
export async function ownsBoxLock(
  locks: RedisLockProvider,
  boxId: string,
  { lockCode, leaseSignal, deadline }: BoxActionContext,
  nextState?: BoxState,
): Promise<boolean> {
  if (leaseSignal?.aborted) return false
  const key = getStateChangeLockKey(boxId)
  let owner: LockCode | null
  if (!leaseSignal && nextState && nextState !== BoxState.ERROR) {
    owner = await locks.getCode(key)
  } else {
    try {
      const timeout = deadline === undefined ? 1_000 : Math.min(1_000, deadline - Date.now())
      if (timeout <= 0) return false
      owner = await withRedisTimeout(locks.getCode(key), timeout, 'Box ownership read timed out', leaseSignal)
    } catch {
      if (!leaseSignal?.aborted) Logger.warn(`Cannot verify lock for Box ${boxId}, skipping sync`, BoxAction.name)
      return false
    }
    if (leaseSignal?.aborted || (deadline !== undefined && Date.now() >= deadline)) return false
  }
  if (owner?.getCode() === lockCode.getCode()) return true
  Logger.warn(`Box ${boxId} lock expired or changed owners, skipping sync`, BoxAction.name)
  return false
}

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

  protected async updateBoxState(
    box: Box,
    state: BoxState,
    context: BoxActionContext,
    options: { errorReason?: string; daemonVersion?: string; failureCode?: string } = {},
  ) {
    if (!(await ownsBoxLock(this.redisLockProvider, box.id, context, state))) return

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
