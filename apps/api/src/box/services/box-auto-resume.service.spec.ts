/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BoxAutoResumeService } from './box-auto-resume.service'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { ForbiddenException, Logger, RequestTimeoutException } from '@nestjs/common'
import { subscribeBusinessEvents } from '../../common/utils/business-event.util'

function makeOrganization(suspended = false) {
  return { id: 'org-1', suspended } as any
}

function makeHarness(initial: Record<string, unknown>, suspended = false) {
  const boxService = { ensureStartedForProxy: jest.fn().mockResolvedValue(initial) }
  const organizationService = { assertOrganizationIsNotSuspended: jest.fn() }
  if (suspended) {
    organizationService.assertOrganizationIsNotSuspended.mockImplementation(() => {
      throw new ForbiddenException('Organization is suspended')
    })
  }
  const waiter = {
    waitForStarted: jest.fn().mockResolvedValue({ state: BoxState.STARTED }),
    waitForStopped: jest.fn().mockResolvedValue({ state: BoxState.STOPPED }),
  }
  const redisLockProvider = {
    lock: jest.fn().mockResolvedValue(true),
    remainingTtlMs: jest.fn().mockResolvedValue(1000),
    unlock: jest.fn().mockResolvedValue(undefined),
  }
  return {
    admittedBox: initial as never,
    organization: makeOrganization(suspended),
    service: new BoxAutoResumeService(
      boxService as never,
      waiter as never,
      organizationService as never,
      redisLockProvider as never,
    ),
    boxService,
    organizationService,
    waiter,
    redisLockProvider,
  }
}

describe('BoxAutoResumeService', () => {
  let observed: Readonly<Record<string, string>>[]
  let dispose: () => void
  beforeEach(() => {
    observed = []
    dispose = subscribeBusinessEvents((event) => observed.push(event))
    jest.spyOn(Logger.prototype, 'log').mockImplementation(() => undefined)
    jest.spyOn(Logger.prototype, 'error').mockImplementation(() => undefined)
  })
  afterEach(() => {
    dispose()
    jest.restoreAllMocks()
    jest.useRealTimers()
  })
  it('reuses an already running snapshot without a second Box read or Redis lock', async () => {
    const { service, admittedBox, organization, boxService, waiter, redisLockProvider } = makeHarness({
      id: 'box-1',
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
    })

    await service.ensureReady(admittedBox, organization)
    expect(boxService.ensureStartedForProxy).not.toHaveBeenCalled()
    expect(waiter.waitForStarted).not.toHaveBeenCalled()
    expect(redisLockProvider.lock).not.toHaveBeenCalled()
    expect(redisLockProvider.unlock).not.toHaveBeenCalled()
    expect(observed).toEqual([])
  })

  // The ready fast path returns before ensureStartedForProxy, where the
  // suspension assertion used to live — a suspended organization with a
  // running Box must be refused there too, not waved through to the proxy.
  it('refuses a suspended organization even when the Box already reads as started', async () => {
    const { service, admittedBox, organization, boxService, waiter, redisLockProvider } = makeHarness(
      {
        id: 'box-1',
        state: BoxState.STARTED,
        desiredState: BoxDesiredState.STARTED,
      },
      true,
    )

    await expect(service.ensureReady(admittedBox, organization)).rejects.toBeInstanceOf(ForbiddenException)
    expect(boxService.ensureStartedForProxy).not.toHaveBeenCalled()
    expect(waiter.waitForStarted).not.toHaveBeenCalled()
    expect(redisLockProvider.lock).not.toHaveBeenCalled()
  })

  it('joins an in-flight Start and waits for STARTED', async () => {
    const { service, admittedBox, organization, waiter } = makeHarness({
      id: 'box-1',
      state: BoxState.STARTING,
      desiredState: BoxDesiredState.STARTED,
    })

    await service.ensureReady(admittedBox, organization)
    expect(waiter.waitForStarted).toHaveBeenCalledWith('box-1', 'org-1', 30, expect.any(Function))
    expect(observed.map((event) => event['event.outcome'])).toEqual(['requested', 'success'])
    expect(observed[1]).toMatchObject({
      'event.name': 'cloud.box.resume',
      'operation.scope': 'proxy_api',
      'actor.kind': 'platform',
      'event.reason': 'auto_resume',
      'box.id': 'box-1',
    })
  })

  it('waits for an in-flight Stop, submits Start, then waits for STARTED', async () => {
    const { service, admittedBox, organization, boxService, waiter } = makeHarness({
      id: 'box-1',
      state: BoxState.STOPPING,
      desiredState: BoxDesiredState.STOPPED,
    })
    boxService.ensureStartedForProxy.mockResolvedValueOnce({
      id: 'box-1',
      state: BoxState.STOPPING,
      desiredState: BoxDesiredState.STOPPED,
    })
    boxService.ensureStartedForProxy.mockResolvedValueOnce({
      id: 'box-1',
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STARTED,
    })

    await service.ensureReady(admittedBox, organization)

    expect(waiter.waitForStopped).toHaveBeenCalledWith('box-1', 'org-1', 30)
    expect(waiter.waitForStarted).toHaveBeenCalledWith('box-1', 'org-1', 30, expect.any(Function))
    expect(boxService.ensureStartedForProxy).toHaveBeenCalledTimes(2)
    expect(observed.map((event) => event['event.outcome'])).toEqual(['requested', 'success'])
  })

  it('propagates timeout or transition failures', async () => {
    const { service, admittedBox, organization, waiter } = makeHarness({
      id: 'box-1',
      state: BoxState.STARTING,
      desiredState: BoxDesiredState.STARTED,
    })
    waiter.waitForStarted.mockRejectedValue(new RequestTimeoutException('start timeout'))

    await expect(service.ensureReady(admittedBox, organization)).rejects.toThrow('start timeout')
    expect(observed[1]['operation.result']).toBe('timeout')
  })

  it.each([
    { row: '[R023] a live lock', ttl: 1000, status: 409, code: 'invalid_state', result: 'user_error' },
    { row: '[R100] a live lock', ttl: 1000, status: 409, code: 'invalid_state', result: 'user_error' },
    {
      row: '[R100] a lock with no expiration',
      ttl: -1,
      status: 503,
      code: 'upstream_unavailable',
      result: 'service_error',
    },
  ])('accounts for the full wait and diagnoses $row', async ({ ttl, status, code, result }) => {
    jest.useFakeTimers()
    const { service, admittedBox, organization, redisLockProvider, boxService } = makeHarness({
      id: 'box-1',
      state: BoxState.STOPPED,
    })
    redisLockProvider.lock.mockResolvedValue(false)
    redisLockProvider.remainingTtlMs.mockResolvedValue(ttl)
    const pending = service.ensureReady(admittedBox, organization).catch((error) => error)
    await jest.advanceTimersByTimeAsync(30_000)
    expect(await pending).toMatchObject({ status, response: { code } })
    expect(boxService.ensureStartedForProxy).not.toHaveBeenCalled()
    expect(observed[1]).toMatchObject({ 'operation.result': result, 'operation.duration_ms': '30000' })
    expect(observed[0]['operation.requested_at']).toBe(observed[1]['operation.requested_at'])
  })

  it.each(['[R023] resume', '[R042] preview', '[R091] attach', '[R100] before start'])(
    'reports a lock service outage during %s',
    async () => {
      const { service, admittedBox, organization, redisLockProvider } = makeHarness({
        id: 'box-1',
        state: BoxState.STOPPED,
      })
      redisLockProvider.lock.mockRejectedValue(Object.assign(new Error('Redis unavailable'), { code: 'ECONNREFUSED' }))

      await expect(service.ensureReady(admittedBox, organization)).rejects.toMatchObject({
        status: 503,
        response: { code: 'upstream_unavailable' },
        retryAfterSeconds: expect.any(Number),
      })
    },
  )

  it('[R090] rejects an archived Box immediately after the fresh read', async () => {
    const { service, admittedBox, organization, boxService, waiter } = makeHarness({
      id: 'box-1',
      state: BoxState.STOPPED,
    })
    boxService.ensureStartedForProxy.mockResolvedValue({ id: 'box-1', state: BoxState.ARCHIVED })

    await expect(service.ensureReady(admittedBox, organization)).rejects.toMatchObject({
      status: 409,
      response: { code: 'invalid_state' },
    })
    expect(waiter.waitForStarted).not.toHaveBeenCalled()
  })
})
