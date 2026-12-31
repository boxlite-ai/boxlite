/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ConflictException, ForbiddenException } from '@nestjs/common'
import { Context } from '../../common/context/context'
import { LockCode } from '../common/redis-lock.provider'
import { BoxEvents } from '../constants/box-events.constants'
import { STALE_JOB_ERROR_REASON } from '../constants/box.constants'
import { BoxController } from '../controllers/box.controller'
import { JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { Box } from '../entities/box.entity'
import { Job } from '../entities/job.entity'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { RunnerState } from '../enums/runner-state.enum'
import { BoxReadinessError } from '../errors/box-readiness.error'
import { BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import { billingAdmission } from './billing-admission'
import { BoxAutoResumeService } from './box-auto-resume.service'
import { BoxService } from './box.service'

const VM_READINESS_TIMEOUT = 'The VM failed to start: timed out after 30s waiting for it to become ready. (code=12)'

function makeNonReentrantLocks() {
  const held = new Map<string, string>()
  const provider = {
    lock: jest.fn(async (key: string, _ttl: number, code?: LockCode | null) => {
      if (held.has(key)) return false
      held.set(key, code ? code.getCode() : '1')
      return true
    }),
    releaseLease: jest.fn(async (key: string, owner: LockCode) => {
      if (held.get(key) === owner.getCode()) {
        held.delete(key)
      }
    }),
    unlock: jest.fn(async (key: string) => {
      held.delete(key)
    }),
    isHeld: (key: string) => held.has(key),
    forceHold: (key: string, owner = 'other-owner') => held.set(key, owner),
  }
  return provider
}

function makeFakeRedis() {
  const strings = new Map<string, string>()
  const counters = new Map<string, number>()
  const redis = {
    set: jest.fn(async (key: string, value: string, ...args: unknown[]) => {
      if (args.includes('NX') && strings.has(key)) return null
      strings.set(key, value)
      return 'OK'
    }),
    eval: jest.fn(async (_script: string, _numKeys: number, key: string) => {
      const next = (counters.get(key) ?? 0) + 1
      counters.set(key, next)
      return next
    }),
    del: jest.fn(async (...keys: string[]) => {
      for (const key of keys) {
        strings.delete(key)
        counters.delete(key)
      }
      return keys.length
    }),
    clearCooldown: (boxId: string) => strings.delete(`box:error-start-retry-cooldown:${boxId}`),
    counterOf: (boxId: string) => counters.get(`box:error-start-retry:${boxId}`) ?? 0,
  }
  return redis
}

function makeErrorBox(overrides: Partial<Box> = {}): Box {
  return {
    id: 'box-1',
    organizationId: 'org-1',
    region: 'us',
    runnerId: 'runner-1',
    state: BoxState.ERROR,
    desiredState: BoxDesiredState.STARTED,
    pending: false,
    creationAdmission: BoxCreationAdmission.ADMITTED,
    errorReason: VM_READINESS_TIMEOUT,
    failureCode: null,
    recoverable: false,
    runnerReported: false,
    autoResume: true,
    outboundEnabled: true,
    outboundAllowNet: null,
    outboundDenyNet: null,
    ...overrides,
  } as Box
}

function makeSettledJob(overrides: Partial<Job> = {}): Job {
  return {
    id: 'job-1',
    type: JobType.START_BOX,
    status: JobStatus.FAILED,
    runnerId: 'runner-1',
    resourceType: ResourceType.BOX,
    resourceId: 'box-1',
    completedAt: new Date('2026-12-30T00:00:00Z'),
    createdAt: new Date('2026-12-30T00:00:00Z'),
    ...overrides,
  } as Job
}

function makeHarness(
  box: Box = makeErrorBox(),
  opts: {
    checkpointActiveJobId?: string | null
    incompleteJob?: Job | null
    latestJob?: Job | null
    runner?: { id: string; state: RunnerState; draining?: boolean } | null
  } = {},
) {
  let currentBox: Box = { ...box } as Box
  const locks = makeNonReentrantLocks()
  const redis = makeFakeRedis()
  const eventEmitter = { emit: jest.fn(), emitAsync: jest.fn() }
  const organizationService = {
    assertOrganizationIsNotSuspended: jest.fn((org: { suspended?: boolean }) => {
      if (org?.suspended) throw new ForbiddenException('Organization is suspended')
    }),
  }
  const regionService = { findOne: jest.fn().mockResolvedValue({ id: 'us' }) }
  const runnerService = {
    findOne: jest
      .fn()
      .mockResolvedValue(
        opts.runner === undefined ? { id: 'runner-1', state: RunnerState.READY, draining: false } : opts.runner,
      ),
  }
  const jobRepository = {
    findOne: jest.fn(async ({ where }: { where: Record<string, unknown> }) => {
      if ('completedAt' in where) return opts.incompleteJob ?? null
      return opts.latestJob === undefined ? makeSettledJob() : opts.latestJob
    }),
  }
  const boxRepository = {
    findOne: jest.fn(async () => currentBox),
    findWithCheckpointState: jest.fn(async () => ({
      box: currentBox,
      checkpointState:
        opts.checkpointActiveJobId === undefined
          ? null
          : { boxId: currentBox.id, activeJobId: opts.checkpointActiveJobId, sequence: 1 },
    })),
    reconcileFromError: jest.fn(
      async (
        _id: string,
        _expectedDesired: BoxDesiredState,
        _runnerId: string,
        targetState: BoxState.STARTED | BoxState.STOPPED,
      ) => {
        currentBox = {
          ...currentBox,
          state: targetState,
          desiredState: targetState === BoxState.STARTED ? BoxDesiredState.STARTED : BoxDesiredState.STOPPED,
          pending: false,
          errorReason: null,
          failureCode: null,
          recoverable: false,
          runnerReported: false,
        } as Box
        return currentBox
      },
    ),
    updateWhere: jest.fn(async (_id: string, { updateData }: { updateData: Partial<Box> }) => {
      currentBox = { ...currentBox, ...updateData } as Box
      return currentBox
    }),
    conditionalStartForProxy: jest.fn(async () => {
      if (currentBox.state !== BoxState.STOPPED || currentBox.pending) return null
      currentBox = { ...currentBox, pending: true, desiredState: BoxDesiredState.STARTED } as Box
      return currentBox
    }),
  }

  const noop = {} as never
  const service = new BoxService(
    boxRepository as never,
    noop,
    runnerService as never,
    noop,
    noop,
    noop,
    noop,
    eventEmitter as never,
    organizationService as never,
    noop,
    redis as never,
    regionService as never,
    noop,
    noop,
    jobRepository as never,
    noop,
    noop,
    noop,
    noop,
    noop,
    { reasonFor: jest.fn(async (_b: unknown, r: string) => r) } as never,
    noop,
    noop,
    noop,
    locks as never,
  )
  jest.spyOn(service, 'findOneByIdOrName').mockImplementation(async () => currentBox)

  return {
    service,
    locks,
    redis,
    eventEmitter,
    organizationService,
    runnerService,
    jobRepository,
    boxRepository,
    setBox: (next: Box) => {
      currentBox = { ...next } as Box
    },
    getBox: () => currentBox,
  }
}

describe('BoxController.updateBoxState callerRunnerId wiring', () => {
  it('forwards RunnerContext.runnerId as callerRunnerId to BoxService.updateState', async () => {
    const updateState = jest.fn().mockResolvedValue(undefined)
    const controller = new BoxController({} as never, { updateState } as never, {} as never, {} as never)

    await controller.updateBoxState(
      'box-1',
      { state: BoxState.STOPPED } as never,
      {} as never,
      { runnerId: 'runner-1' } as never,
    )

    expect(updateState).toHaveBeenCalledWith(
      'box-1',
      BoxState.STOPPED,
      undefined,
      undefined,
      undefined,
      undefined,
      undefined,
      'runner-1',
    )
  })
})

describe('BoxService.updateState ERROR reconciliation', () => {
  it.each([
    [BoxState.STOPPED, JobType.STOP_BOX, STALE_JOB_ERROR_REASON],
    [BoxState.STOPPED, JobType.START_BOX, 'Timeout while starting box'],
    [BoxState.STARTED, JobType.START_BOX, VM_READINESS_TIMEOUT],
  ])(
    'reconciles ERROR -> %s for %s when all guards pass and releases lease with LockCode',
    async (target, jobType, errorReason) => {
      const h = makeHarness(makeErrorBox({ desiredState: BoxDesiredState.STOPPED, errorReason }), {
        latestJob: makeSettledJob({ type: jobType }),
      })

      await expect(
        h.service.updateState('box-1', target, false, undefined, undefined, undefined, undefined, 'runner-1'),
      ).resolves.toBeUndefined()

      expect(h.locks.lock).toHaveBeenCalledWith('box:box-1:state-change', 30, expect.any(LockCode))
      const usedLockCode = h.locks.lock.mock.calls[0][2]
      expect(h.locks.releaseLease).toHaveBeenCalledWith('box:box-1:state-change', usedLockCode)
      expect(h.locks.unlock).not.toHaveBeenCalled()
      expect(h.locks.isHeld('box:box-1:state-change')).toBe(false)
      expect(h.boxRepository.reconcileFromError).toHaveBeenCalledWith(
        'box-1',
        BoxDesiredState.STOPPED,
        'runner-1',
        target,
      )
    },
  )

  it('returns 200 no-op without locking when callerRunnerId is missing or target is not STARTED/STOPPED', async () => {
    const h = makeHarness(makeErrorBox({ errorReason: STALE_JOB_ERROR_REASON }))

    await expect(h.service.updateState('box-1', BoxState.STOPPED)).resolves.toBeUndefined()
    await expect(
      h.service.updateState('box-1', BoxState.CREATING, false, undefined, undefined, undefined, undefined, 'runner-1'),
    ).resolves.toBeUndefined()

    expect(h.locks.lock).not.toHaveBeenCalled()
    expect(h.boxRepository.reconcileFromError).not.toHaveBeenCalled()
  })

  it('returns 200 no-op on lock contention and fail-closed on Redis lock error', async () => {
    const h = makeHarness(makeErrorBox({ errorReason: STALE_JOB_ERROR_REASON }))
    h.locks.forceHold('box:box-1:state-change')

    await expect(
      h.service.updateState('box-1', BoxState.STOPPED, false, undefined, undefined, undefined, undefined, 'runner-1'),
    ).resolves.toBeUndefined()
    expect(h.boxRepository.reconcileFromError).not.toHaveBeenCalled()
    expect(h.locks.releaseLease).not.toHaveBeenCalled()

    h.locks.lock.mockRejectedValueOnce(new Error('redis down'))
    await expect(
      h.service.updateState('box-1', BoxState.STOPPED, false, undefined, undefined, undefined, undefined, 'runner-1'),
    ).resolves.toBeUndefined()
    expect(h.boxRepository.reconcileFromError).not.toHaveBeenCalled()
  })

  it.each([
    ['mismatched runnerId', { boxOverrides: { runnerId: 'runner-other' } }],
    ['DESTROYED desiredState', { boxOverrides: { desiredState: BoxDesiredState.DESTROYED } }],
    ['unadmitted creationAdmission', { boxOverrides: { creationAdmission: BoxCreationAdmission.PENDING } }],
    ['active checkpoint job', { checkpointActiveJobId: 'cp-job-1' }],
    [
      'incomplete BOX job (T=5m-10m window)',
      { incompleteJob: makeSettledJob({ completedAt: null, status: JobStatus.IN_PROGRESS }) },
    ],
    ['latest job is CREATE_BOX', { latestJob: makeSettledJob({ type: JobType.CREATE_BOX }) }],
    ['latest job is DESTROY_BOX', { latestJob: makeSettledJob({ type: JobType.DESTROY_BOX }) }],
    ['latest job is EXPORT_CHECKPOINT', { latestJob: makeSettledJob({ type: JobType.EXPORT_CHECKPOINT }) }],
    [
      'explicit START_BOX failure on STOPPED report',
      { boxOverrides: { errorReason: 'Failed to mount filestore volume' } },
    ],
    [
      'Runner readiness timeout on STOPPED report (keeps bounded retry state)',
      { boxOverrides: { errorReason: VM_READINESS_TIMEOUT } },
    ],
    [
      'explicit STOP_BOX failure on STOPPED report',
      {
        boxOverrides: { errorReason: 'Failed to stop container' },
        latestJob: makeSettledJob({ type: JobType.STOP_BOX }),
      },
    ],
    [
      'extended outbound on STARTED report',
      { target: BoxState.STARTED, boxOverrides: { outboundDenyNet: ['10.0.0.0/8'] } },
    ],
  ])('returns 200 no-op when guard fails: %s', async (_label, scenario: any) => {
    const h = makeHarness(makeErrorBox({ errorReason: STALE_JOB_ERROR_REASON, ...scenario.boxOverrides }), {
      checkpointActiveJobId: scenario.checkpointActiveJobId,
      incompleteJob: scenario.incompleteJob,
      latestJob: scenario.latestJob,
    })

    await expect(
      h.service.updateState(
        'box-1',
        scenario.target ?? BoxState.STOPPED,
        false,
        undefined,
        undefined,
        undefined,
        undefined,
        'runner-1',
      ),
    ).resolves.toBeUndefined()

    expect(h.boxRepository.reconcileFromError).not.toHaveBeenCalled()
    expect(h.locks.isHeld('box:box-1:state-change')).toBe(false)
  })
})

describe('BoxService.start bounded transient ERROR retry', () => {
  const activeOrg = { id: 'org-1', suspended: false } as any
  const suspendedOrg = { id: 'org-1', suspended: true } as any

  afterEach(() => {
    billingAdmission.replace([])
  })

  it('rejects suspended, billing-blocked, or custom checkBillingAdmission orgs with 403 before lock or retry budget', async () => {
    const h = makeHarness()

    await expect(h.service.start('box-1', suspendedOrg, Context.user())).rejects.toBeInstanceOf(ForbiddenException)

    billingAdmission.replace(['org-1'])
    await expect(h.service.start('box-1', activeOrg, Context.user())).rejects.toMatchObject({
      status: 403,
      response: { code: 'insufficient_balance' },
    })
    billingAdmission.replace([])

    await expect(
      h.service.start('box-1', activeOrg, Context.user(), {
        checkBillingAdmission: () => {
          throw new ForbiddenException({ code: 'insufficient_balance', message: 'custom blocked' })
        },
      }),
    ).rejects.toBeInstanceOf(ForbiddenException)

    expect(h.locks.lock).not.toHaveBeenCalled()
    expect(h.redis.set).not.toHaveBeenCalled()
    expect(h.redis.eval).not.toHaveBeenCalled()
    expect(h.boxRepository.reconcileFromError).not.toHaveBeenCalled()
  })

  it('retries legacy runnerReported=false code=12 ERROR and releases lease BEFORE emitting BoxEvents.STARTED', async () => {
    const h = makeHarness()
    let lockedDuringStartedEvent: boolean | undefined
    h.eventEmitter.emit.mockImplementation((event: string) => {
      if (event === BoxEvents.STARTED) {
        lockedDuringStartedEvent = h.locks.isHeld('box:box-1:state-change')
      }
    })

    const result = await h.service.start('box-1', activeOrg, Context.user())

    expect(result).toMatchObject({ state: BoxState.STOPPED, desiredState: BoxDesiredState.STARTED, pending: true })
    expect(h.boxRepository.reconcileFromError).toHaveBeenCalledWith(
      'box-1',
      BoxDesiredState.STARTED,
      'runner-1',
      BoxState.STOPPED,
    )
    expect(h.boxRepository.updateWhere).toHaveBeenCalledWith(
      'box-1',
      expect.objectContaining({ whereCondition: { pending: false, state: BoxState.STOPPED } }),
    )
    expect(h.locks.releaseLease).toHaveBeenCalledTimes(1)
    expect(h.locks.unlock).not.toHaveBeenCalled()
    expect(lockedDuringStartedEvent).toBe(false)
    expect(h.redis.counterOf('box-1')).toBe(1)
  })

  it('throws 409 on lock contention and fail-closed 503 BoxReadinessError on Redis lock error', async () => {
    const h = makeHarness()
    h.locks.forceHold('box:box-1:state-change')

    await expect(h.service.start('box-1', activeOrg, Context.user())).rejects.toBeInstanceOf(ConflictException)
    expect(h.boxRepository.reconcileFromError).not.toHaveBeenCalled()

    h.locks.lock.mockRejectedValueOnce(new Error('redis down'))
    await expect(h.service.start('box-1', activeOrg, Context.user())).rejects.toMatchObject({
      status: 503,
      response: { code: 'engine_unavailable' },
    })
  })

  it('branches cleanly on freshBox re-read inside the lock (STARTED idempotent, pending 409, STOPPED skips retry)', async () => {
    const h = makeHarness()
    h.boxRepository.findWithCheckpointState.mockResolvedValueOnce({
      box: makeErrorBox({ state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED }),
      checkpointState: null,
    })
    const alreadyStarted = await h.service.start('box-1', activeOrg, Context.user())
    expect(alreadyStarted.state).toBe(BoxState.STARTED)
    expect(h.boxRepository.updateWhere).not.toHaveBeenCalled()
    expect(h.eventEmitter.emit).not.toHaveBeenCalled()
    expect(h.redis.counterOf('box-1')).toBe(0)

    h.boxRepository.findWithCheckpointState.mockResolvedValueOnce({
      box: makeErrorBox({ state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED, pending: true }),
      checkpointState: null,
    })
    await expect(h.service.start('box-1', activeOrg, Context.user())).rejects.toBeInstanceOf(ConflictException)

    h.boxRepository.findWithCheckpointState.mockResolvedValueOnce({
      box: makeErrorBox({ state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED, pending: false }),
      checkpointState: null,
    })
    await h.service.start('box-1', activeOrg, Context.user())
    expect(h.boxRepository.reconcileFromError).not.toHaveBeenCalled()
    expect(h.redis.counterOf('box-1')).toBe(0)
    expect(h.boxRepository.updateWhere).toHaveBeenCalledTimes(1)
  })

  it('enforces cooldown (without consuming budget), caps retries at 2 in 15m, and rejects draining/control-plane timeouts', async () => {
    const h = makeHarness()

    // Attempt 1 succeeds
    await h.service.start('box-1', activeOrg, Context.user())
    expect(h.redis.counterOf('box-1')).toBe(1)

    // Box fails back to ERROR within cooldown -> fails closed without incrementing counter
    h.setBox(makeErrorBox())
    await expect(h.service.start('box-1', activeOrg, Context.user())).rejects.toBeInstanceOf(BoxReadinessError)
    expect(h.redis.counterOf('box-1')).toBe(1)

    // After cooldown expires, attempt 2 succeeds
    h.redis.clearCooldown('box-1')
    await h.service.start('box-1', activeOrg, Context.user())
    expect(h.redis.counterOf('box-1')).toBe(2)

    // After cooldown expires again, attempt 3 trips the circuit breaker (>2) with 503 engine_unavailable
    h.setBox(makeErrorBox())
    h.redis.clearCooldown('box-1')
    await expect(h.service.start('box-1', activeOrg, Context.user())).rejects.toMatchObject({
      status: 503,
      response: { code: 'engine_unavailable' },
    })

    // Draining runner -> 503, zero budget consumed
    const draining = makeHarness(makeErrorBox(), {
      runner: { id: 'runner-1', state: RunnerState.READY, draining: true },
    })
    await expect(draining.service.start('box-1', activeOrg, Context.user())).rejects.toMatchObject({
      status: 503,
      response: { code: 'engine_unavailable' },
    })
    expect(draining.redis.eval).not.toHaveBeenCalled()

    // Control-plane timeouts -> rejected without retry, still classified 503 engine_unavailable
    for (const reason of ['Timeout while starting box', STALE_JOB_ERROR_REASON]) {
      const cp = makeHarness(makeErrorBox({ errorReason: reason }))
      await expect(cp.service.start('box-1', activeOrg, Context.user())).rejects.toMatchObject({
        status: 503,
        response: { code: 'engine_unavailable' },
      })
      expect(cp.redis.eval).not.toHaveBeenCalled()
      expect(cp.boxRepository.reconcileFromError).not.toHaveBeenCalled()
    }
  })
})

describe('BoxAutoResumeService.ensureReady + BoxService.ensureStartedForProxy non-reentrant ERROR retry', () => {
  const activeOrg = { id: 'org-1', suspended: false } as any

  afterEach(() => {
    billingAdmission.replace([])
  })

  it('acquires and releases the non-reentrant lock exactly once and never deadlocks', async () => {
    const h = makeHarness()
    const waiter = {
      waitForStarted: jest.fn().mockResolvedValue({ state: BoxState.STARTED }),
      waitForStopped: jest.fn(),
    }
    const autoResume = new BoxAutoResumeService(
      h.service,
      waiter as never,
      h.organizationService as never,
      h.locks as never,
    )

    await autoResume.ensureReady(h.getBox(), activeOrg)

    expect(h.locks.lock).toHaveBeenCalledTimes(1)
    expect(h.locks.unlock).toHaveBeenCalledTimes(1)
    expect(h.locks.isHeld('box:box-1:state-change')).toBe(false)
    expect(h.boxRepository.reconcileFromError).toHaveBeenCalledTimes(1)
    expect(h.boxRepository.conditionalStartForProxy).toHaveBeenCalledTimes(1)
    expect(waiter.waitForStarted).toHaveBeenCalledTimes(1)
  })

  it('throws BoxReadinessError directly on rejection without entering waitForStarted', async () => {
    const h = makeHarness(makeErrorBox(), {
      runner: { id: 'runner-1', state: RunnerState.READY, draining: true },
    })
    const waiter = {
      waitForStarted: jest.fn(),
      waitForStopped: jest.fn(),
    }
    const autoResume = new BoxAutoResumeService(
      h.service,
      waiter as never,
      h.organizationService as never,
      h.locks as never,
    )

    await expect(autoResume.ensureReady(h.getBox(), activeOrg)).rejects.toMatchObject({
      status: 503,
      response: { code: 'engine_unavailable', boxId: 'box-1' },
    })
    expect(waiter.waitForStarted).not.toHaveBeenCalled()
    expect(h.boxRepository.conditionalStartForProxy).not.toHaveBeenCalled()
  })

  it('enforces billingAdmission on ERROR unless activeReplacement is true', async () => {
    billingAdmission.replace(['org-1'])
    const h = makeHarness()

    await expect(h.service.ensureStartedForProxy('box-1', activeOrg, undefined, false)).rejects.toMatchObject({
      status: 403,
      response: { code: 'insufficient_balance' },
    })
    expect(h.redis.eval).not.toHaveBeenCalled()
    expect(h.boxRepository.reconcileFromError).not.toHaveBeenCalled()

    const started = await h.service.ensureStartedForProxy('box-1', activeOrg, undefined, true)
    expect(started).toMatchObject({ pending: true, desiredState: BoxDesiredState.STARTED })
  })
})

describe('BoxService async retry-key cleanup on BoxEvents.STATE_UPDATED', () => {
  it('clears retry and cooldown keys on STARTED from non-CREATING and swallows Redis del errors', async () => {
    const h = makeHarness()
    const box = makeErrorBox({ state: BoxState.STARTED })
    h.redis.del.mockRejectedValueOnce(new Error('redis timeout'))

    expect(() =>
      (h.service as any).clearTransientStartRetryBudget(
        new BoxStateUpdatedEvent(box, BoxState.STARTING, BoxState.STARTED),
      ),
    ).not.toThrow()
    await Promise.resolve()

    expect(h.redis.del).toHaveBeenCalledWith('box:error-start-retry:box-1', 'box:error-start-retry-cooldown:box-1')

    h.redis.del.mockClear()
    ;(h.service as any).clearTransientStartRetryBudget(
      new BoxStateUpdatedEvent(box, BoxState.CREATING, BoxState.STARTED),
    )
    expect(h.redis.del).not.toHaveBeenCalled()
  })
})
