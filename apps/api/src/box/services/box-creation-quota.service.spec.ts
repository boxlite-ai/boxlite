/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { EntityManager } from 'typeorm'
import { BoxCreationAdmissionUnavailableError, BoxCreationLimitExceededError } from '../errors/box-creation-limit.error'
import { BoxConflictError } from '../errors/box-conflict.error'
import { Box } from '../entities/box.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import { BoxCreationQuotaService } from './box-creation-quota.service'
const organizationId = '11111111-1111-4111-8111-111111111111'

function makeService() {
  const redis = {
    eval: jest.fn().mockResolvedValue([1, 1]),
    hgetall: jest.fn().mockResolvedValue({}),
  }
  const entityManager = { insert: jest.fn() }
  const dataSource = {
    transaction: jest.fn(async (callback: (manager: unknown) => Promise<void>) => callback(entityManager)),
    getRepository: jest.fn(),
  }
  const config = { get: jest.fn(() => true) }
  const lease = {
    signal: new AbortController().signal,
    fencingToken: 'fence-1',
    release: jest.fn().mockResolvedValue(undefined),
  }
  const locks = { acquireLease: jest.fn().mockResolvedValue(lease) }
  const service = new BoxCreationQuotaService(redis as never, dataSource as never, config as never, locks as never)
  return { service, redis, dataSource, entityManager, config, locks, lease }
}

function box() {
  const value = new Box('us', 'quota')
  value.organizationId = organizationId
  value.state = BoxState.STARTED
  return value
}

describe('BoxCreationQuotaService', () => {
  it('reserves an already-persisted Box without opening another persistence transaction', async () => {
    const { service, dataSource } = makeService()

    await service.reserveExisting(organizationId, 'box-1', 10)

    expect(dataSource.transaction).not.toHaveBeenCalled()
  })

  it('releases an already-persisted Box reservation through the same idempotent path', async () => {
    const { service, redis } = makeService()
    redis.eval.mockResolvedValue(0)

    await service.releaseExisting(organizationId, 'box-1')

    expect(String(redis.eval.mock.calls[0][0])).toContain("redis.call('HDEL'")
  })

  it('does not run persistence when atomic admission rejects the request', async () => {
    const { service, redis, dataSource } = makeService()
    redis.eval.mockResolvedValue([0, 10])
    const persist = jest.fn()

    await expect(service.run(organizationId, 'box-1', 10, persist)).rejects.toBeInstanceOf(
      BoxCreationLimitExceededError,
    )
    expect(persist).not.toHaveBeenCalled()
    expect(dataSource.transaction).not.toHaveBeenCalled()
  })

  it('rejects a duplicate Box ID without releasing the existing reservation', async () => {
    const { service, redis, dataSource } = makeService()
    redis.eval.mockResolvedValue([2, 1])
    const persist = jest.fn()

    await expect(service.run(organizationId, 'box-1', 10, persist)).rejects.toBeInstanceOf(BoxConflictError)

    expect(persist).not.toHaveBeenCalled()
    expect(dataSource.transaction).not.toHaveBeenCalled()
    expect(redis.eval).toHaveBeenCalledTimes(1)
  })

  it('initializes an organization once and retries admission after a not-ready result', async () => {
    const { service, redis } = makeService()
    redis.eval.mockResolvedValueOnce([-1, 0]).mockResolvedValueOnce([1, 1])
    const reconcile = jest.spyOn(service, 'reconcileOrganization').mockResolvedValue()
    const persist = jest.fn().mockResolvedValue(undefined)

    await service.run(organizationId, 'box-1', 10, persist)

    expect(reconcile).toHaveBeenCalledWith(organizationId, expect.any(AbortSignal), 'fence-1')
    expect(persist).toHaveBeenCalledTimes(1)
  })

  it('retains initialization work when another replica owns the lease', async () => {
    const { service, redis, locks } = makeService()
    redis.eval.mockResolvedValue([-1, 0])
    locks.acquireLease.mockResolvedValue(null)

    await expect(service.reserveExisting(organizationId, 'box-1', 10)).rejects.toBeInstanceOf(
      BoxCreationAdmissionUnavailableError,
    )

    expect((service as any).dirtyOrganizations.has(organizationId)).toBe(true)
  })

  it('fails closed when Redis admission is unavailable', async () => {
    const { service, redis } = makeService()
    redis.eval.mockRejectedValue(new Error('redis unavailable'))
    const persist = jest.fn()

    await expect(service.run(organizationId, 'box-1', 10, persist)).rejects.toBeInstanceOf(
      BoxCreationAdmissionUnavailableError,
    )
    expect(persist).not.toHaveBeenCalled()
  })

  /**
   * A Redis that stays connected but never answers does not reject its eval,
   * so the request-path evals need their own deadline: without one a hung
   * acquire would stall the create that asked for it (and trackCommitted the
   * committed write that reported it). The deadline answers the same
   * unavailable error a failed eval does — the script may still commit
   * server-side, so the organization stays dirty for reconciliation.
   */
  it('answers the unavailable error when a silent Redis stalls the acquire eval', async () => {
    jest.useFakeTimers()
    try {
      const { service, redis } = makeService()
      redis.eval.mockReturnValue(new Promise(() => undefined))
      const persist = jest.fn()

      const running = service.run(organizationId, 'box-1', 10, persist)
      const assertion = expect(running).rejects.toMatchObject({
        message: 'Box creation quota is not responding',
        retryAfterSeconds: 5,
      })
      await jest.advanceTimersByTimeAsync(1_000)

      await assertion
      expect(persist).not.toHaveBeenCalled()
    } finally {
      jest.useRealTimers()
    }
  })

  it('keeps the committed write alive when a silent Redis stalls the tracking eval', async () => {
    jest.useFakeTimers()
    try {
      const { service, redis } = makeService()
      redis.eval.mockReturnValue(new Promise(() => undefined))
      const warn = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

      const tracking = service.trackCommitted(organizationId, 'box-1')
      await jest.advanceTimersByTimeAsync(1_000)
      await tracking

      expect(warn).toHaveBeenCalledWith(expect.stringContaining('Failed to track committed Box box-1'))
      expect((service as any).dirtyOrganizations.has(organizationId)).toBe(true)
    } finally {
      jest.useRealTimers()
    }
  })

  /**
   * The cold-organization repair runs raw Redis commands (BEGIN, hgetall,
   * ENSURE_ACTIVE, FINISH) outside the per-eval deadline, and every later
   * create joins the same singleflight promise. A silent Redis during that
   * repair must answer the caller with the retryable unavailable error, abort
   * the repair so its lease releases at the next checkpoint (or is lost at the
   * lease TTL), and clear the shared entry so the next create starts a fresh
   * repair instead of joining the stuck one.
   */
  it('answers the unavailable error when a silent Redis stalls the cold-organization repair', async () => {
    jest.useFakeTimers()
    try {
      const { service, redis } = makeService()
      redis.eval.mockResolvedValueOnce([-1, 0]).mockReturnValue(new Promise(() => undefined))
      const persist = jest.fn()

      const running = service.run(organizationId, 'box-1', 10, persist)
      const assertion = expect(running).rejects.toMatchObject({
        message: 'Box creation quota is not responding',
        retryAfterSeconds: 5,
      })
      await jest.advanceTimersByTimeAsync(1_000)

      await assertion
      expect(persist).not.toHaveBeenCalled()
      expect((service as any).reconciliations.has(organizationId)).toBe(false)
      expect((service as any).dirtyOrganizations.has(organizationId)).toBe(true)
    } finally {
      jest.useRealTimers()
    }
  })

  it('releases the reservation when the persistence callback fails before commit', async () => {
    const { service, redis, dataSource } = makeService()
    const failure = new Error('duplicate box name')
    dataSource.transaction.mockImplementation(async (callback: (manager: unknown) => Promise<void>) => {
      await callback({})
      throw failure
    })

    await expect(service.run(organizationId, 'box-1', 10, jest.fn().mockRejectedValue(failure))).rejects.toBe(failure)

    const release = redis.eval.mock.calls.find(([script]) => String(script).includes("redis.call('HDEL'"))
    expect(release).toBeDefined()
  })

  it('retains the reservation when persistence fails after the callback completes', async () => {
    const { service, redis, dataSource } = makeService()
    const failure = new Error('commit outcome unknown')
    dataSource.transaction.mockImplementation(async (callback: (manager: EntityManager) => Promise<void>) => {
      await callback({} as EntityManager)
      throw failure
    })

    await expect(service.run(organizationId, 'box-1', 10, jest.fn().mockResolvedValue(undefined))).rejects.toBe(failure)

    expect(redis.eval).toHaveBeenCalledTimes(1)
  })

  it('releases a counted Box entering an excluded state', async () => {
    const { service, redis } = makeService()
    const value = box()

    await service.handleBoxStateUpdated(new BoxStateUpdatedEvent(value, BoxState.STARTED, BoxState.ERROR))

    expect(String(redis.eval.mock.calls[0][0])).toContain("redis.call('HDEL'")
  })

  it('tracks a Box recovering from an excluded state', async () => {
    const { service, redis } = makeService()
    const value = box()
    value.state = BoxState.STOPPED

    await service.handleBoxStateUpdated(new BoxStateUpdatedEvent(value, BoxState.ERROR, BoxState.STOPPED))

    expect(String(redis.eval.mock.calls[0][0])).toContain("redis.call('INCR'")
  })

  it('does no Redis work when the POC is disabled', async () => {
    const { service, redis, config } = makeService()
    config.get.mockReturnValue(false)
    const value = box()
    value.state = BoxState.ERROR

    await service.trackCommitted(organizationId, value.id)
    await service.handleBoxStateUpdated(new BoxStateUpdatedEvent(value, BoxState.STARTED, BoxState.ERROR))

    expect(redis.eval).not.toHaveBeenCalled()
  })

  it('does not repeat reconciliation when another replica owns the lease', async () => {
    const { service, locks, redis } = makeService()
    locks.acquireLease.mockResolvedValue(null)
    const reconcile = jest.spyOn(service, 'reconcileOrganization')

    await (service as any).reconcileShared(organizationId)

    expect(reconcile).not.toHaveBeenCalled()
    ;(service as any).dirtyOrganizations.add(organizationId)
    ;(redis as any).scan = jest.fn().mockResolvedValue(['0', []])
    await service.reconcileDirty()
    expect((service as any).dirtyOrganizations.has(organizationId)).toBe(true)
  })

  it('does not release an active Box observed after the PG snapshot', async () => {
    const { service, redis, dataSource } = makeService()
    dataSource.getRepository.mockReturnValue({ find: jest.fn().mockResolvedValue([]) })
    redis.hgetall.mockResolvedValue({ 'new-box': 'active:2000' })
    jest.spyOn(Date, 'now').mockReturnValue(1_000)

    await service.reconcileOrganization(organizationId)

    expect(redis.eval.mock.calls.some(([script]) => String(script).includes("redis.call('HDEL'"))).toBe(false)
    jest.restoreAllMocks()
  })

  it('ignores state changes that do not cross the quota boundary', async () => {
    const { service, redis } = makeService()
    const value = box()
    value.state = BoxState.STOPPED

    await service.handleBoxStateUpdated(new BoxStateUpdatedEvent(value, BoxState.STARTED, BoxState.STOPPED))

    expect(redis.eval).not.toHaveBeenCalled()
  })
})
