/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, RequestTimeoutException } from '@nestjs/common'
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
import { context } from '@opentelemetry/api'
import { runTimedOperation, startTimedOperation } from '../../common/decorators/otel.decorator'

export type AutoResumeEntry = 'ensure_ready' | 'exec' | 'attach'

export const AUTO_RESUME_TIMEOUT_SECONDS = 30

// States an auto-resume may wait out: either the box is stopped (or on its
// way there) and can be started again, or it is already on its way up. Every
// other non-STARTED state — ERROR, ARCHIVED/ARCHIVING, DESTROYED/DESTROYING,
// RESIZING, UNKNOWN — either never reaches STARTED on its own or needs an
// explicit operator action, so waiting 30s to time out is strictly worse for
// the caller than an immediate refusal.
export const AUTO_RESUMABLE_STATES: readonly BoxState[] = [
  BoxState.STOPPED,
  BoxState.STOPPING,
  BoxState.STARTING,
  BoxState.CREATING,
  BoxState.RESTORING,
]

type ResumeBox = Pick<Box, 'id' | 'state' | 'desiredState'>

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
    const resumeOp = startTimedOperation('box.auto_resume', resumeAttrs, resumeAttrs)
    // The ready fast path returns before ensureStartedForProxy, so the
    // suspension check that always guards it must run here first: a suspended
    // organization gets the same refusal whether its Box is running or not.
    // Pure in-memory check, no I/O on the fast path.
    try {
      this.organizationService.assertOrganizationIsNotSuspended(organization)
    } catch (error) {
      resumeOp.finish('error', error)
      throw error
    }
    if (isReady(admittedBox)) return resumeOp.finish()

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
      const timeout = AUTO_RESUME_TIMEOUT_SECONDS
      let box = await context.with(resumeOp.ctx, () =>
        this.submitOrJoinStart(boxId, organization, admit, onStarted, activeReplacement, entry),
      )
      const stopping =
        box.state === BoxState.STOPPING ||
        (box.state === BoxState.STARTED && box.desiredState === BoxDesiredState.STOPPED)
      if (stopping) {
        await runTimedOperation(
          'box.auto_resume_wait_stopped',
          resumeAttrs,
          () => this.boxStateWaiter.waitForStopped(box.id, organization.id, timeout, 'resume'),
          resumeOp.ctx,
        )
        box = await context.with(resumeOp.ctx, () =>
          this.submitOrJoinStart(box.id, organization, admit, onStarted, activeReplacement, entry),
        )
      }
      if (box.state !== BoxState.STARTED) {
        await context.with(resumeOp.ctx, () =>
          this.boxStateWaiter.waitForStarted(
            box.id,
            organization.id,
            timeout,
            onStarted,
            undefined,
            undefined,
            'resume',
          ),
        )
      }
      finish({ outcome: 'success', boxId: box.id, confirmedAt })
      resumeOp.finish()
    } catch (error) {
      finish({ outcome: 'exception', error })
      resumeOp.finish('error', error)
      throw error
    }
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
    const startOp = startTimedOperation('box.auto_resume_start', attrs, attrs)
    const lockKey = getStateChangeLockKey(boxId)
    const deadline = Date.now() + AUTO_RESUME_TIMEOUT_SECONDS * 1000
    try {
      await runTimedOperation(
        'box.auto_resume_lock',
        attrs,
        async () => {
          while (!(await this.redisLockProvider.lock(lockKey, AUTO_RESUME_TIMEOUT_SECONDS))) {
            if (Date.now() >= deadline) throw new RequestTimeoutException(`Timed out waiting to resume box ${boxId}`)
            await new Promise((resolve) => setTimeout(resolve, 50))
          }
        },
        startOp.ctx,
      )
      try {
        const box = await context.with(startOp.ctx, () =>
          activeReplacement
            ? this.boxService.ensureStartedForProxy(boxId, organization, admit, true)
            : this.boxService.ensureStartedForProxy(boxId, organization, admit),
        )
        if (isReady(box)) onStarted()
        startOp.finish()
        return box
      } finally {
        await context.with(startOp.ctx, () => this.redisLockProvider.unlock(lockKey))
      }
    } catch (error) {
      startOp.finish('error', error)
      throw error
    }
  }
}
