/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  ConflictException,
  HttpException,
  Injectable,
  Logger,
  NotFoundException,
  ServiceUnavailableException,
} from '@nestjs/common'
import { setTimeout as sleep } from 'node:timers/promises'
import { BoxService, ProxyAdmission } from './box.service'
import { BoxStateWaiterService } from './box-state-waiter.service'
import { OrganizationService } from '../../organization/services/organization.service'
import { RedisLockProvider } from '../common/redis-lock.provider'
import { getStateChangeLockKey } from '../utils/lock-key.util'
import { Box } from '../entities/box.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { Organization } from '../../organization/entities/organization.entity'
import { Context } from '../../common/context/context'
import { PlatformReason } from '../../common/context/platform-reason.enum'
import { beginBoxOperation } from '../utils/box-operation.util'
import { RequestTiming, requestTiming } from '../../common/utils/request-timing.util'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'
import { DependencyOutageError, isRedisOutage } from '../../exceptions/dependency-outage.exception'
import { BoxReadinessError } from '../errors/box-readiness.error'
import { reportedBoxState } from '../utils/box-state.util'

export const AUTO_RESUME_TIMEOUT_SECONDS = 30

// These states can reach STARTED by auto-resuming or waiting for an in-flight operation.
export const AUTO_RESUMABLE_STATES: readonly BoxState[] = [
  BoxState.STOPPED,
  BoxState.STOPPING,
  BoxState.STARTING,
  BoxState.CREATING,
  BoxState.RESTORING,
]

type ResumeBox = Pick<Box, 'id' | 'state' | 'desiredState' | 'errorReason' | 'failureCode'>

export function boxResumeRefusal(box: ResumeBox): HttpException | undefined {
  const boxId = box.id
  const state = reportedBoxState(box)
  const platformFailure = box.failureCode === 'engine_unavailable' || box.failureCode === 'internal'
  if (state === BoxState.ERROR || (state === BoxState.ARCHIVED && platformFailure)) {
    return new BoxReadinessError(box, boxId)
  }
  if (state === BoxState.DESTROYED) {
    return new NotFoundException({ message: `Box ${boxId} not found`, code: 'not_found', boxId })
  }
  if (state === BoxState.UNKNOWN && box.desiredState !== BoxDesiredState.DESTROYED) {
    return new ServiceUnavailableException({
      message: `Box ${boxId} cannot be resumed (state: ${state})`,
      code: 'upstream_unavailable',
      boxId,
    })
  }
  if (
    box.desiredState === BoxDesiredState.DESTROYED ||
    (state !== BoxState.STARTED && !AUTO_RESUMABLE_STATES.includes(state))
  ) {
    return new ConflictException({
      message: `Box ${boxId} cannot be resumed (state: ${state})`,
      code: 'invalid_state',
      boxId,
    })
  }
}

function rethrowLockFailure(error: unknown): never {
  if (isRedisOutage(error)) {
    throw new DependencyOutageError('upstream_unavailable', 'Box lifecycle lock is temporarily unavailable')
  }
  throw error
}

function isReady(box: ResumeBox): boolean {
  return box.state === BoxState.STARTED && box.desiredState !== BoxDesiredState.STOPPED
}

@Injectable()
export class BoxAutoResumeService {
  private readonly logger = new Logger(BoxAutoResumeService.name)

  constructor(
    private readonly boxService: BoxService,
    private readonly boxStateWaiter: BoxStateWaiterService,
    private readonly organizationService: OrganizationService,
    private readonly redisLockProvider: RedisLockProvider,
  ) {}

  /** Submit or join Start and return only after the Box is actually STARTED. */
  @WithInstrumentation('box.auto_resume')
  async ensureReady(
    admittedBox: ResumeBox,
    organization: Organization,
    admit?: ProxyAdmission,
    timing: RequestTiming = requestTiming(),
    activeReplacement = false,
  ): Promise<void> {
    // The ready fast path returns before ensureStartedForProxy, so the
    // suspension check that always guards it must run here first: a suspended
    // organization gets the same refusal whether its Box is running or not.
    // Pure in-memory check, no I/O on the fast path.
    this.organizationService.assertOrganizationIsNotSuspended(organization)
    if (isReady(admittedBox)) return

    const boxId = admittedBox.id
    let confirmedAt: number | undefined
    const onStarted = () => {
      confirmedAt = performance.now()
    }
    const finish = beginBoxOperation({
      kind: 'resume',
      organizationId: organization.id,
      ctx: Context.platform(PlatformReason.AUTO_RESUME),
      scope: 'proxy_api',
      boxId,
      timing,
    })
    try {
      let box = await this.submitOrJoinStart(boxId, organization, admit, onStarted, activeReplacement)
      const stopping =
        box.state === BoxState.STOPPING ||
        (box.state === BoxState.STARTED && box.desiredState === BoxDesiredState.STOPPED)
      if (stopping) {
        await this.boxStateWaiter.waitForStopped(box.id, organization.id, AUTO_RESUME_TIMEOUT_SECONDS)
        box = await this.submitOrJoinStart(box.id, organization, admit, onStarted, activeReplacement)
      }
      if (box.state !== BoxState.STARTED) {
        await this.boxStateWaiter.waitForStarted(box.id, organization.id, AUTO_RESUME_TIMEOUT_SECONDS, onStarted)
      }
      finish({ outcome: 'success', boxId: box.id, confirmedAt })
    } catch (error) {
      finish({ outcome: 'exception', error })
      throw error
    }
  }

  @WithInstrumentation('box.auto_resume_start')
  private async submitOrJoinStart(
    boxId: string,
    organization: Organization,
    admit: ProxyAdmission | undefined,
    onStarted: () => void,
    activeReplacement: boolean,
  ): Promise<Box> {
    const lockKey = getStateChangeLockKey(boxId)
    await this.acquireStateChangeLock(lockKey, boxId).catch(rethrowLockFailure)

    try {
      const box = activeReplacement
        ? await this.boxService.ensureStartedForProxy(boxId, organization, admit, true)
        : await this.boxService.ensureStartedForProxy(boxId, organization, admit)
      const refusal = boxResumeRefusal(box)
      if (refusal) throw refusal
      if (isReady(box)) onStarted()
      return box
    } finally {
      try {
        await this.redisLockProvider.unlock(lockKey)
      } catch (error) {
        this.logger.warn(`Failed to release auto-resume lock ${lockKey}: ${error instanceof Error ? error.message : String(error)}`)
      }
    }
  }

  private async acquireStateChangeLock(lockKey: string, boxId: string): Promise<void> {
    const deadline = Date.now() + AUTO_RESUME_TIMEOUT_SECONDS * 1000
    while (!(await this.redisLockProvider.lock(lockKey, AUTO_RESUME_TIMEOUT_SECONDS))) {
      if (Date.now() >= deadline) {
        const ttl = await this.redisLockProvider.remainingTtlMs(lockKey)
        // Lifecycle locks are written with an expiration. A persistent lock cannot recover on its own.
        if (ttl === -1) {
          throw new ServiceUnavailableException({
            message: `Box ${boxId} lifecycle lock has no expiration`,
            code: 'upstream_unavailable',
            boxId,
          })
        }
        // The lock can expire between the failed acquisition and the TTL read.
        if (ttl === -2 && (await this.redisLockProvider.lock(lockKey, AUTO_RESUME_TIMEOUT_SECONDS))) return
        throw new ConflictException({
          message: `Box ${boxId} lifecycle operation is already in progress`,
          code: 'invalid_state',
          boxId,
        })
      }
      await sleep(50)
    }
  }
}
