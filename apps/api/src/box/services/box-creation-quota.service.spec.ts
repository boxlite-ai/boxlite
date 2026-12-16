/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { EntityManager } from 'typeorm'
import { BoxCreationAdmissionUnavailableError, BoxCreationLimitExceededError } from '../errors/box-creation-limit.error'
import { BoxConflictError } from '../errors/box-conflict.error'
import { Box } from '../entities/box.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import { LockOwnershipLostError } from '../common/redis-lock.provider'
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
    jest.useFakeTimers()
    try {
      const { service, redis, locks } = makeService()
      redis.eval.mockResolvedValue([-1, 0])
      locks.acquireLease.mockResolvedValue(null)
      const running = service.reserveExisting(organizationId, 'box-1', 10)
      const assertion = expect(running).rejects.toBeInstanceOf(BoxCreationAdmissionUnavailableError)
      // The declined repair polls the bounded acquire (3 attempts, 250ms
      // apart) before answering the retryable unavailable error.
      await jest.advanceTimersByTimeAsync(600)

      await assertion
      expect((service as any).dirtyOrganizations.has(organizationId)).toBe(true)
    } finally {
      jest.useRealTimers()
    }
  })

  // A sibling replica holds the 60s repair lease when this replica's repair
  // attempt declines; the ready marker lands only when that repair commits.
  // The create polls the bounded acquire while it lands instead of 503ing
  // creates that a 250ms later acquire would admit — bounded, so a stuck
  // sibling still answers with the retryable unavailable error.
  it('retries admission while another replica finishes the cold-organization repair', async () => {
    jest.useFakeTimers()
    try {
      const { service, redis, locks } = makeService()
      locks.acquireLease.mockResolvedValue(null)
      redis.eval
        .mockResolvedValueOnce([-1, 0]) // initial acquire, quota not ready
        .mockResolvedValueOnce([-1, 0]) // poll 1, sibling repair still in flight
        .mockResolvedValueOnce([1, 1]) // poll 2, the sibling's repair committed

      const running = service.reserveExisting(organizationId, 'box-1', 10)
      await jest.advanceTimersByTimeAsync(600)
      await running

      expect(redis.eval).toHaveBeenCalledTimes(3) // 1 initial + 2 polls (the second poll's acquire is admitted)
      expect((service as any).dirtyOrganizations.has(organizationId)).toBe(false)
    } finally {
      jest.useRealTimers()
    }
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

  /**
   * A timed-out ACQUIRE may still have committed its reservation server-side:
   * the deadline rejects the wait, not the script. The create it answered
   * fails, its row never exists, and reconciliation deliberately leaves a
   * fresh row-less reservation alone for the grace window — so near the limit
   * the next create (a fresh box id reserving a second slot) falsely 429s.
   * The fire-and-forget conditional release clears the slot only while it
   * still stores this attempt's own token value.
   */
  it('releases only its own reservation after an acquire timeout whose eval committed server-side', async () => {
    jest.useFakeTimers()
    try {
      const { service, redis } = makeService()
      const hash = new Map<string, string>()
      let count = 0
      let storedToken = ''
      redis.eval.mockImplementation(async (script: string, _numKeys: number, ...args: string[]) => {
        const source = String(script)
        if (source.includes("'HSET'") && source.includes("'INCR'")) {
          // ACQUIRE committed server-side but its reply never comes back; the
          // stamp is the script's own (Redis TIME in production).
          storedToken = args[5]
          hash.set(args[4], `reserved:${Date.now()}:${args[5]}`)
          count += 1
          return new Promise(() => undefined)
        }
        if (source.includes("'HEXISTS'") && source.includes("':' .. ARGV[2]")) {
          // KEYS: count, boxes — ARGV: boxId, this attempt's token.
          const value = hash.get(args[2])
          if (!value || !value.endsWith(`:${args[3]}`)) return 0
          hash.delete(args[2])
          count -= 1
          return count
        }
        return 0
      })
      const persist = jest.fn()

      const running = service.run(organizationId, 'box-1', 10, persist)
      const assertion = expect(running).rejects.toMatchObject({
        message: 'Box creation quota is not responding',
        retryAfterSeconds: 5,
      })
      await jest.advanceTimersByTimeAsync(1_000)
      await assertion
      await Promise.resolve()

      const release = redis.eval.mock.calls.find(
        ([script]) => String(script).includes("'HEXISTS'") && String(script).includes("':' .. ARGV[2]"),
      )
      expect(release).toBeDefined()
      expect(release![4]).toBe('box-1')
      // The conditional release targets exactly this attempt's token: the
      // stamp inside the stored value is the script's, not the caller's.
      expect(release![5]).toBe(storedToken)
      expect(hash.has('box-1')).toBe(false)
      expect(count).toBe(0)
      expect(persist).not.toHaveBeenCalled()
    } finally {
      jest.useRealTimers()
    }
  })

  it('keeps a newer attempt reservation when the stale conditional release does not match its token', async () => {
    jest.useFakeTimers()
    try {
      const { service, redis } = makeService()
      const hash = new Map<string, string>()
      let count = 0
      redis.eval.mockImplementation(async (script: string, _numKeys: number, ...args: string[]) => {
        const source = String(script)
        if (source.includes("'HSET'") && source.includes("'INCR'")) {
          hash.set(args[4], `reserved:${Date.now()}:${args[5]}`)
          count += 1
          return new Promise(() => undefined)
        }
        if (source.includes("'HEXISTS'") && source.includes("':' .. ARGV[2]")) {
          const value = hash.get(args[2])
          if (!value || !value.endsWith(`:${args[3]}`)) return 0
          hash.delete(args[2])
          count -= 1
          return count
        }
        return 0
      })

      const running = service.run(organizationId, 'box-1', 10, jest.fn())
      const assertion = expect(running).rejects.toMatchObject({
        message: 'Box creation quota is not responding',
        retryAfterSeconds: 5,
      })
      // A newer attempt re-reserved the same box id before the stale release
      // lands: the conditional release must not clear that entry.
      hash.set('box-1', 'reserved:999:newer-attempt-token')
      await jest.advanceTimersByTimeAsync(1_000)
      await assertion

      expect(hash.get('box-1')).toBe('reserved:999:newer-attempt-token')
      expect(count).toBe(1)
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

  it('hands the tracking stamp to the Redis clock instead of the local clock', async () => {
    const { service, redis } = makeService()

    await service.trackCommitted(organizationId, 'box-1')

    const track = redis.eval.mock.calls.find(([script]) => String(script).includes("redis.call('TIME')"))
    expect(track).toBeDefined()
    // The Lua stamps the entry from redis.call('TIME'); the caller supplies
    // only the keys and the box id — a local Date.now() stamp would anchor
    // the reconcile comparison to a clock that can skew against the writing
    // replica's.
    expect(track).toHaveLength(6)
    expect(track?.[5]).toBe('box-1')
  })

  it('keeps a Box tracked after reconciliation began when the replica clock skews', async () => {
    const { service, redis, dataSource } = makeService()
    // The Redis clock the entry is stamped with reads 5,000,000 ms while
    // this replica's local clock runs ahead of it: only a shared clock
    // source keeps the observed-value comparison honest.
    const redisNowMs = 5_000_000
    const hash = new Map<string, string>()
    redis.eval.mockImplementation(async (script: string, _numKeys: number, ...args: string[]) => {
      const source = String(script)
      if (source.includes("'0', 'NX'")) return [0, redisNowMs] // BEGIN_RECONCILIATION
      if (source.includes('HLEN')) return 0 // FINISH_RECONCILIATION
      if (source.includes("redis.call('TIME')")) {
        // TRACK_ACTIVE stamps the entry from the Redis clock.
        hash.set(args[3], `active:${redisNowMs}`)
        return 1
      }
      return 0
    })
    redis.hgetall.mockImplementation(async () => Object.fromEntries(hash))
    dataSource.getRepository.mockReturnValue({ find: jest.fn().mockResolvedValue([]) })
    const clock = jest.spyOn(Date, 'now').mockReturnValue(5_100_000)

    await service.trackCommitted(organizationId, 'late-box')
    // Reconciliation runs later still, with the local clock 200s ahead of
    // the Redis-stamped entry: a local-clock startedAt would read the
    // freshly tracked entry as stale and release it, undercounting the
    // quota and over-admitting.
    clock.mockReturnValue(5_200_000)
    await service.reconcileOrganization(organizationId)

    expect(redis.eval.mock.calls.some(([script]) => String(script).includes("redis.call('HDEL'"))).toBe(false)
    jest.restoreAllMocks()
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

  it.each([BoxState.ERROR, BoxState.DESTROYING])('releases a counted Box entering %s', async (state) => {
    const { service, redis } = makeService()
    const value = box()

    await service.handleBoxStateUpdated(new BoxStateUpdatedEvent(value, BoxState.STARTED, state))

    expect(String(redis.eval.mock.calls[0][0])).toContain("redis.call('HDEL'")
  })

  // The RELEASE script skips an active: entry when the reported oldState is
  // still a create-path state: that combination means a rescue converted the
  // reservation before the late create-failure report landed. The event's
  // oldState must therefore reach the eval unchanged.
  it('passes the reported oldState to the release eval for the rescue predicate', async () => {
    const { service, redis } = makeService()
    const value = box()
    value.state = BoxState.STARTING

    await service.handleBoxStateUpdated(new BoxStateUpdatedEvent(value, BoxState.STARTING, BoxState.ERROR))

    const release = redis.eval.mock.calls.find(([script]) => String(script).includes("redis.call('HDEL'"))
    expect(release).toBeDefined()
    expect(release?.[5]).toBe(BoxState.STARTING)
  })

  // RELEASE's rescue-keep skip and a plain no-op release both change nothing,
  // so without the sentinel an operator cannot tell a deliberately kept slot
  // from a release that found nothing to delete. The sentinel surfaces as a
  // debug log naming the box and organization.
  it('logs the rescue-keep skip when the release eval reports it', async () => {
    const { service, redis } = makeService()
    redis.eval.mockResolvedValueOnce(-3).mockResolvedValueOnce(0)
    const debug = jest.spyOn((service as any).logger, 'debug').mockImplementation(() => undefined)
    const value = box()
    value.state = BoxState.STARTING
    const rescueKept = new BoxStateUpdatedEvent(value, BoxState.STARTING, BoxState.ERROR)

    await service.handleBoxStateUpdated(rescueKept)
    expect(debug).toHaveBeenCalledTimes(1)
    expect(debug).toHaveBeenCalledWith(expect.stringContaining(value.id))
    expect(debug).toHaveBeenCalledWith(expect.stringContaining(organizationId))

    // A plain release (nothing to delete) is not logged.
    await service.handleBoxStateUpdated(rescueKept)
    expect(debug).toHaveBeenCalledTimes(1)
  })

  // `signal ?? leaseSignal` dropped the lease's loss signal whenever a caller
  // deadline was supplied, so a renewal failure could not stop a repair that
  // was already running under the cron's or the create path's signal.
  it('stops the repair on lease loss even while a caller signal is supplied', async () => {
    const { service, locks } = makeService()
    const leaseController = new AbortController()
    locks.acquireLease.mockResolvedValue({
      signal: leaseController.signal,
      fencingToken: 'fence-1',
      release: jest.fn().mockResolvedValue(undefined),
    })
    const reconcile = jest
      .spyOn(service, 'reconcileOrganization')
      .mockImplementation(async (_organizationId: string, signal?: AbortSignal) => {
        await new Promise((_, reject) => {
          signal?.addEventListener('abort', () => reject(signal.reason), { once: true })
        })
      })
    const caller = new AbortController()

    const running = (service as any).reconcileShared(organizationId, caller.signal)
    await Promise.resolve()
    leaseController.abort(new LockOwnershipLostError('lease lost'))

    await expect(running).rejects.toBeInstanceOf(LockOwnershipLostError)
    expect(reconcile).toHaveBeenCalledWith(organizationId, expect.anything(), 'fence-1')
    caller.abort()
  })

  it('tracks a Box recovering from an excluded state', async () => {
    const { service, redis } = makeService()
    const value = box()
    value.state = BoxState.STOPPED

    await service.handleBoxStateUpdated(new BoxStateUpdatedEvent(value, BoxState.ERROR, BoxState.STOPPED))

    expect(String(redis.eval.mock.calls[0][0])).toContain("redis.call('INCR'")
  })

  // A PENDING/REJECTED Box never held a quota slot: sliding between counted
  // states on its way to a verdict — or recovering ERROR -> STARTED before
  // admission committed — must not INCR a slot it never reserved (nor DECR on
  // its way down, which would corrupt the count for admitted Boxes).
  it('does not count an unadmitted Box moving between counted states', async () => {
    const { service, redis } = makeService()
    for (const creationAdmission of [BoxCreationAdmission.PENDING, BoxCreationAdmission.REJECTED]) {
      const value = box()
      value.state = BoxState.STOPPED
      value.creationAdmission = creationAdmission

      await service.handleBoxStateUpdated(new BoxStateUpdatedEvent(value, BoxState.ERROR, BoxState.STOPPED))
    }

    expect(redis.eval).not.toHaveBeenCalled()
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

  /**
   * The scheduled reconciliation runs outside the create path: a silent Redis
   * must not hang the cron forever. The deadline rejects the raw wait (here
   * the hgetall observation between BEGIN and FINISH), the lease releases on
   * the way out, and the organization stays dirty for the next pass — the cron
   * itself resolves and logs instead of surfacing the unavailable error.
   */
  it('releases the lease and marks the organization dirty when a silent Redis stalls the scheduled repair', async () => {
    jest.useFakeTimers()
    try {
      const { service, redis, dataSource, lease } = makeService()
      ;(redis as any).scan = jest
        .fn()
        .mockResolvedValue(['0', [`box:quota:{${encodeURIComponent(organizationId)}}:ready`]])
      // BEGIN succeeds; the repair then stalls on the raw hgetall observation.
      redis.eval.mockResolvedValue(0)
      redis.hgetall.mockReturnValue(new Promise(() => undefined))
      dataSource.getRepository.mockReturnValue({ find: jest.fn().mockResolvedValue([]) })
      const warn = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

      const cron = service.reconcileDirty()
      await jest.advanceTimersByTimeAsync(1_000)
      await cron

      expect(lease.release).toHaveBeenCalled()
      expect((service as any).dirtyOrganizations.has(organizationId)).toBe(true)
      expect(warn).toHaveBeenCalledWith(expect.stringContaining('Redis quota reconciliation failed'))
    } finally {
      jest.useRealTimers()
    }
  })

  /**
   * The scheduled pass acquires each organization's lease without the
   * per-eval deadline, and a connected-but-silent Redis never rejects the
   * SET NX: without a bounded signal one stuck acquisition hangs the
   * waitForCompletion cron forever. The deadline aborts the wait under the
   * 60s lease TTL, the catch marks the organization dirty for the next pass,
   * and the remaining organizations still reconcile instead of queueing
   * behind the stuck one.
   */
  it('aborts a stuck scheduled acquisition and keeps the remaining organizations', async () => {
    const { service, redis, locks, lease } = makeService()
    ;(redis as any).scan = jest.fn().mockResolvedValue(['0', []])
    const otherOrganizationId = '22222222-2222-4222-8222-222222222222'
    // The first org's lease acquire hangs forever, exactly like a
    // connected-but-silent Redis: the mock mirrors the provider's contract
    // of rejecting when the caller's signal aborts.
    locks.acquireLease.mockImplementation((key: string, _ttl: number, signal?: AbortSignal) =>
      key.includes(organizationId)
        ? new Promise<never>((_, reject) => {
            signal?.addEventListener('abort', () => reject(signal.reason), { once: true })
          })
        : Promise.resolve(lease),
    )
    const reconcile = jest.spyOn(service, 'reconcileOrganization').mockResolvedValue()
    const warn = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)
    // Replace the production deadline with a short real one: the same wiring
    // (a firing timeout signal) is exercised without waiting 30s.
    const realTimeout = AbortSignal.timeout.bind(AbortSignal)
    const deadline = jest.spyOn(AbortSignal, 'timeout').mockImplementation(() => realTimeout(25))
    ;(service as any).dirtyOrganizations.add(organizationId)
    ;(service as any).dirtyOrganizations.add(otherOrganizationId)
    try {
      await service.reconcileDirty()

      expect(deadline).toHaveBeenCalledWith(30_000)
      expect(locks.acquireLease).toHaveBeenCalledWith(
        `box:quota:{${encodeURIComponent(organizationId)}}:reconcile`,
        60,
        expect.any(AbortSignal),
      )
      expect(reconcile).toHaveBeenCalledTimes(1)
      expect(reconcile).toHaveBeenCalledWith(otherOrganizationId, expect.anything(), 'fence-1')
      expect(lease.release).toHaveBeenCalled()
      expect((service as any).dirtyOrganizations.has(organizationId)).toBe(true)
      expect((service as any).dirtyOrganizations.has(otherOrganizationId)).toBe(false)
      expect(warn).toHaveBeenCalledWith(expect.stringContaining('Redis quota reconciliation failed'))
    } finally {
      deadline.mockRestore()
    }
  })

  /**
   * reconcileShared hands back another caller's in-flight repair verbatim, and
   * that promise answers to the signal of the caller that started it — not to
   * this one. The cron's deadline therefore races the join instead of
   * aborting it: the pass stops waiting after 30s, marks the organization
   * dirty, and moves on, while the hung repair keeps its shared-map entry
   * until it settles.
   */
  it('stops waiting on an in-flight repair after the cron deadline and keeps later organizations', async () => {
    jest.useFakeTimers()
    try {
      const { service, redis, dataSource } = makeService()
      ;(redis as any).scan = jest.fn().mockResolvedValue(['0', []])
      // A repair another caller started, hung forever on a silent Redis.
      const hung = new Promise<boolean>(() => undefined)
      void hung.catch(() => undefined)
      ;(service as any).reconciliations.set(organizationId, hung)
      ;(service as any).dirtyOrganizations.add(organizationId)
      const otherOrganizationId = '22222222-2222-4222-8222-222222222222'
      ;(service as any).dirtyOrganizations.add(otherOrganizationId)
      redis.eval.mockResolvedValue([1, 1])
      dataSource.getRepository.mockReturnValue({ find: jest.fn().mockResolvedValue([]) })
      const deadline = jest.spyOn(AbortSignal, 'timeout')
      const warn = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

      const cron = service.reconcileDirty()
      const assertion = expect(cron).resolves.toBeUndefined()
      await jest.advanceTimersByTimeAsync(30_000)
      await assertion

      expect(deadline).toHaveBeenCalledWith(30_000)
      // The deadline retires the stalled entry (its own signal has long
      // fired and its lease is already released), so the next tick starts a
      // fresh repair instead of joining a promise that may never settle.
      expect((service as any).reconciliations.get(organizationId)).toBeUndefined()
      expect((service as any).dirtyOrganizations.has(organizationId)).toBe(true)
      expect((service as any).dirtyOrganizations.has(otherOrganizationId)).toBe(false)
      expect(warn).toHaveBeenCalledWith(expect.stringContaining('Redis quota reconciliation failed'))
    } finally {
      jest.useRealTimers()
    }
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
