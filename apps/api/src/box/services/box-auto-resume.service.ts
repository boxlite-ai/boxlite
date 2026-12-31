/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  ConflictException,
  HttpException,
  Injectable,
  NotFoundException,
  ServiceUnavailableException,
} from '@nestjs/common'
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
import { runTimedOperation } from '../../common/decorators/otel.decorator'
import { BoxReadinessError } from '../errors/box-readiness.error'

export class ResumeLockTimeoutError extends ConflictException {}

export type AutoResumeEntry = 'ensure_ready' | 'exec' | 'attach'

export const AUTO_RESUME_TIMEOUT_SECONDS = 30

// These states can reach STARTED by auto-resuming or waiting for an in-flight operation.
export const AUTO_RESUMABLE_STATES: readonly BoxState[] = [
  BoxState.STOPPED,
  BoxState.STOPPING,
  BoxState.STARTING,
  BoxState.CREATING,
  BoxState.RESTORING,
]

export function requireTunnelReadiness(box: Box): void {
  if (box.state !== BoxState.STARTED && (!box.autoResume || !AUTO_RESUMABLE_STATES.includes(box.state))) {
    throw new ConflictException(`Box ${box.id} is not running (state: ${box.state})`)
  }
}

type ResumeBox = Pick<Box, 'id' | 'state' | 'desiredState' | 'errorReason' | 'failureCode'>

export function boxResumeRefusal(box: ResumeBox): HttpException | undefined {
  const boxId = box.id
  const state = box.state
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
  if (state !== BoxState.STARTED && !AUTO_RESUMABLE_STATES.includes(state)) {
    return new ConflictException({
      message: `Box ${boxId} cannot be resumed (state: ${state})`,
      code: 'invalid_state',
      boxId,
    })
  }
}

function isReady(box: ResumeBox): boolean {
  return box.state === BoxState.STARTED && box.desiredState !== BoxDesiredState.STOPPED
}

@Injectable()
export class BoxAutoResumeService {
  constructor(
    private readonly boxService: BoxService,
    private readonly boxStateWaiter: BoxStateWaiterService,
    private readonly organizationService: OrganizationService,
    private readonly redisLockProvider: RedisLockProvider,
  ) {}

  /** Submit or join Start and return only after the Box is actually STARTED. */
  async ensureReady(
    admittedBox: ResumeBox,
    organization: Organization,
    admit?: ProxyAdmission,
    timing: RequestTiming = requestTiming(),
    activeReplacement = false,
    entry?: AutoResumeEntry,
  ): Promise<void> {
    const resumeAttrs = { component: BoxAutoResumeService.name, method: 'ensureReady', ...(entry ? { entry } : {}) }
    return runTimedOperation('box.auto_resume', resumeAttrs, async () => {
      // The ready fast path skips ensureStartedForProxy, including its suspension check.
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
      const submit = (id: string) =>
        this.submitOrJoinStart(id, organization, admit, onStarted, activeReplacement, entry)
      const timeout = AUTO_RESUME_TIMEOUT_SECONDS
      try {
        let box = await submit(boxId)
        const stopping =
          box.state === BoxState.STOPPING ||
          (box.state === BoxState.STARTED && box.desiredState === BoxDesiredState.STOPPED)
        if (stopping) {
          await runTimedOperation('box.auto_resume_wait_stopped', resumeAttrs, () =>
            this.boxStateWaiter.waitForStopped(box.id, organization.id, timeout, 'resume'),
          )
          box = await submit(box.id)
        }
        if (box.state !== BoxState.STARTED) {
          await this.boxStateWaiter.waitForStarted(
            box.id,
            organization.id,
            timeout,
            onStarted,
            undefined,
            undefined,
            'resume',
          )
        }
        finish({ outcome: 'success', boxId: box.id, confirmedAt })
      } catch (error) {
        finish({ outcome: 'exception', error })
        throw error
      }
    })
  }

  private async submitOrJoinStart(
    boxId: string,
    organization: Organization,
    admit: ProxyAdmission | undefined,
    onStarted: () => void,
    activeReplacement: boolean,
    entry?: AutoResumeEntry,
  ): Promise<Box> {
    const attrs = { component: BoxAutoResumeService.name, method: 'submitOrJoinStart', ...(entry ? { entry } : {}) }
    return runTimedOperation('box.auto_resume_start', attrs, async () => {
      const lockKey = getStateChangeLockKey(boxId)
      const deadline = Date.now() + AUTO_RESUME_TIMEOUT_SECONDS * 1000
      await runTimedOperation('box.auto_resume_lock', attrs, async () => {
        while (!(await this.redisLockProvider.lock(lockKey, AUTO_RESUME_TIMEOUT_SECONDS))) {
          if (Date.now() >= deadline) {
            throw new ResumeLockTimeoutError({
              message: `Box ${boxId} state change is already in progress`,
              code: 'invalid_state',
              boxId,
            })
          }
          await new Promise((resolve) => setTimeout(resolve, 50))
        }
      })
      try {
        const box = activeReplacement
          ? await this.boxService.ensureStartedForProxy(boxId, organization, admit, true)
          : await this.boxService.ensureStartedForProxy(boxId, organization, admit)
        if (isReady(box)) onStarted()
        return box
      } finally {
        await this.redisLockProvider.unlock(lockKey)
      }
    })
  }
}
