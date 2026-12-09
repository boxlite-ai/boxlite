/*
 * SPDX-License-Identifier: AGPL-3.0-only
 * Copyright (c) 2026 BoxLite AI
 */

import { Logger } from '@nestjs/common'
import { poolClientOptions, DatabasePoolWarmup } from './database-pool-warmup'

type FakeClient = {
  query: jest.Mock<Promise<unknown>, unknown[]>
  release: jest.Mock<void, unknown[]>
  on: jest.Mock<void, unknown[]>
  removeListener: jest.Mock<void, unknown[]>
  connection: { stream: { destroy: jest.Mock<void> } }
}

/**
 * The slice of pg-pool the warmup depends on: the most recently released
 * client is handed out first, a full pool queues instead of connecting, and a
 * client released with an error leaves the pool.
 */
function fakePool(max: number) {
  const clients: FakeClient[] = []
  const idle: FakeClient[] = []
  const state = {
    /** Connect attempts to refuse from now on. */
    refusing: 0,
    /** Connect attempts beyond this many that never settle. */
    stallAfter: Number.POSITIVE_INFINITY,
    /** Connect attempts beyond this many that are refused like a closing pool. */
    refuseCheckoutsAfter: undefined as number | undefined,
    attempts: 0,
    answer: (): Promise<unknown> => Promise.resolve(),
  }
  const drop = (client: FakeClient) => {
    const index = clients.indexOf(client)
    if (index >= 0) clients.splice(index, 1)
    const idleIndex = idle.indexOf(client)
    if (idleIndex >= 0) idle.splice(idleIndex, 1)
  }
  const connect = jest.fn((): Promise<FakeClient> => {
    state.attempts += 1
    if (state.refuseCheckoutsAfter !== undefined && state.attempts > state.refuseCheckoutsAfter) {
      return Promise.reject(new Error('Cannot use a pool after calling end on the pool'))
    }
    const reusable = idle.pop()
    if (reusable) return Promise.resolve(reusable)
    if (clients.length >= max) return new Promise(() => {})
    if (state.refusing > 0) {
      state.refusing -= 1
      return Promise.reject(new Error('connection refused'))
    }
    if (state.attempts > state.stallAfter) return new Promise(() => {})
    const client: FakeClient = {
      query: jest.fn(() => state.answer()),
      release: jest.fn((err?: Error | boolean) => {
        if (err) return drop(client)
        idle.push(client)
      }),
      on: jest.fn(),
      removeListener: jest.fn(),
      connection: { stream: { destroy: jest.fn(() => drop(client)) } },
    }
    clients.push(client)
    return Promise.resolve(client)
  })
  const pool = {
    max,
    clients,
    idle,
    connect,
    state,
    waitingCount: 0,
    get idleCount(): number {
      return idle.length
    },
    get totalCount(): number {
      return clients.length
    },
  }
  return pool
}

function build(pool: ReturnType<typeof fakePool>, overrides: Record<string, unknown> = {}) {
  const values: Record<string, unknown> = {
    'database.pool.max': pool.max,
    'database.pool.warmup.enabled': true,
    ...overrides,
  }
  const config = { get: jest.fn((key: string) => values[key]) }
  const warmup = new DatabasePoolWarmup({ isInitialized: true, driver: { master: pool } } as never, config as never)
  return { warmup, config }
}

async function idleClients(pool: ReturnType<typeof fakePool>, count: number) {
  const held: FakeClient[] = []
  for (let index = 0; index < count; index += 1) {
    held.push(await pool.connect())
  }
  for (const client of held) client.release()
}

const queriesOf = (pool: ReturnType<typeof fakePool>) => pool.clients.map((client) => client.query.mock.calls.length)

describe('pool client options', () => {
  const settings = { max: 25, min: 20, idleTimeoutMillis: 30_000, connectionTimeoutMillis: 5000 }

  it('hands pg-pool exactly the four knobs while the warmup is off', () => {
    expect(poolClientOptions({ ...settings, warmup: { enabled: false } })).toEqual({
      max: 25,
      min: 20,
      idleTimeoutMillis: 30_000,
      connectionTimeoutMillis: 5000,
    })
  })

  it('turns on TCP keepalive only under the warmup', () => {
    expect(poolClientOptions({ ...settings, warmup: { enabled: true } })).toEqual({
      max: 25,
      min: 20,
      idleTimeoutMillis: 30_000,
      connectionTimeoutMillis: 5000,
      keepAlive: true,
      keepAliveInitialDelayMillis: 60_000,
    })
  })
})

describe('DatabasePoolWarmup', () => {
  let warn: jest.SpyInstance

  beforeEach(() => {
    warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
  })

  afterEach(() => {
    jest.useRealTimers()
    jest.restoreAllMocks()
  })

  it('does nothing while the warmup is off', () => {
    const pool = fakePool(4)
    const setIntervalSpy = jest.spyOn(global, 'setInterval')
    const { warmup } = build(pool, { 'database.pool.warmup.enabled': false })

    warmup.onApplicationBootstrap()

    expect(pool.connect).not.toHaveBeenCalled()
    expect(setIntervalSpy).not.toHaveBeenCalled()
  })

  it('does nothing when connections are skipped', () => {
    const pool = fakePool(4)
    const setIntervalSpy = jest.spyOn(global, 'setInterval')
    const { warmup } = build(pool, { skipConnections: true })

    warmup.onApplicationBootstrap()

    expect(pool.connect).not.toHaveBeenCalled()
    expect(setIntervalSpy).not.toHaveBeenCalled()
  })

  it('starts ticking at bootstrap and stops at shutdown', () => {
    const pool = fakePool(4)
    const timer = { unref: jest.fn() }
    jest.spyOn(global, 'setInterval').mockReturnValue(timer as never)
    const clearIntervalSpy = jest.spyOn(global, 'clearInterval').mockImplementation(() => undefined)
    const { warmup } = build(pool)

    warmup.onApplicationBootstrap()

    expect(timer.unref).toHaveBeenCalledTimes(1)
    warmup.onApplicationShutdown()
    expect(clearIntervalSpy).toHaveBeenCalledWith(timer)
  })

  it('fills the pool to its ceiling in rounds before it releases anything', async () => {
    const pool = fakePool(12)
    const { warmup } = build(pool)

    await warmup.warmAtBoot()

    expect(pool.connect).toHaveBeenCalledTimes(12)
    expect(pool.totalCount).toBe(12)
    expect(pool.idleCount).toBe(12)
    for (const client of pool.clients) {
      expect(client.query).toHaveBeenCalledWith({ text: 'SELECT 1', query_timeout: 2_000 })
      expect(client.release).toHaveBeenCalledWith()
    }
    // The sixth connection opens only once the first round of five has answered.
    expect(pool.connect.mock.invocationCallOrder[5]).toBeGreaterThan(pool.clients[4].query.mock.invocationCallOrder[0])
    expect(warn).not.toHaveBeenCalled()
  })

  it('stops at a refused connection and reports how many it lost', async () => {
    const pool = fakePool(12)
    pool.state.refusing = 1
    const { warmup } = build(pool)

    await warmup.warmAtBoot()

    expect(pool.connect).toHaveBeenCalledTimes(5)
    expect(pool.totalCount).toBe(4)
    expect(pool.idleCount).toBe(4)
    expect(warn).toHaveBeenCalledWith('PG pool warmup: 1/12 connections failed')
  })

  it('leaves the connections to a request that is already waiting', async () => {
    const pool = fakePool(12)
    pool.waitingCount = 1
    const { warmup } = build(pool)

    await warmup.warmAtBoot()

    expect(pool.connect).not.toHaveBeenCalled()
  })

  it('gives up at the deadline and returns what it holds', async () => {
    jest.useFakeTimers()
    const pool = fakePool(12)
    pool.state.stallAfter = 5
    const { warmup } = build(pool)

    const boot = warmup.warmAtBoot()
    await jest.advanceTimersByTimeAsync(30_000)
    await boot

    expect(warn).toHaveBeenCalledWith('PG pool warmup exceeded 30000ms; continuing startup')
    expect(pool.totalCount).toBe(5)
    expect(pool.idleCount).toBe(5)
    // The stalled batch is still in flight, so a tick must not stack onto it.
    const issued = pool.connect.mock.calls.length
    await warmup.tick()
    expect(pool.connect).toHaveBeenCalledTimes(issued)
  })

  it('refills what was lost since the last tick', async () => {
    const pool = fakePool(6)
    const { warmup } = build(pool)
    await idleClients(pool, 3)

    await warmup.tick()

    expect(pool.totalCount).toBe(6)
    expect(pool.idleCount).toBe(6)
    expect(pool.clients).toHaveLength(6)
  })

  it('proves one batch of the longest-idle connections per tick and cycles through the pool', async () => {
    const pool = fakePool(12)
    const { warmup } = build(pool)
    warmup.onApplicationBootstrap()
    await idleClients(pool, 12)

    await warmup.tick()
    expect(queriesOf(pool)).toEqual([1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0])
    expect(pool.clients[0].query).toHaveBeenCalledWith({ text: 'SELECT 1', query_timeout: 2_000 })
    expect(pool.idleCount).toBe(12)

    await warmup.tick()
    expect(queriesOf(pool)).toEqual([1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0])

    await warmup.tick()
    expect(queriesOf(pool)).toEqual([1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1])

    // The pool is covered, so the next tick starts a new cycle.
    await warmup.tick()
    expect(queriesOf(pool).reduce((sum, count) => sum + count, 0)).toBe(17)
  })

  it('counts the connections a fill proved, so the next tick pings only one batch', async () => {
    const pool = fakePool(12)
    const { warmup } = build(pool)

    await warmup.warmAtBoot()
    await warmup.tick()

    // Every connection answered at the fill, so the tick began a new cycle.
    expect(queriesOf(pool).filter((count) => count === 2)).toHaveLength(5)
    expect(queriesOf(pool).filter((count) => count === 1)).toHaveLength(7)
    expect(pool.idleCount).toBe(12)
  })

  it('pings a rebuilt connection like any other', async () => {
    const pool = fakePool(4)
    const { warmup } = build(pool)
    warmup.onApplicationBootstrap()
    await idleClients(pool, 4)
    pool.clients[0].query.mockRejectedValueOnce(new Error('terminated'))

    await warmup.tick()
    expect(pool.totalCount).toBe(3)

    await warmup.tick()

    const rebuilt = pool.clients[pool.clients.length - 1]
    expect(pool.totalCount).toBe(4)
    // Once when the fill opened it, once in the batch.
    expect(rebuilt.query).toHaveBeenCalledTimes(2)
  })

  it('leaves idle connections alone while a request waits for one', async () => {
    const pool = fakePool(4)
    const { warmup } = build(pool)
    warmup.onApplicationBootstrap()
    await idleClients(pool, 4)
    pool.waitingCount = 1

    await warmup.tick()

    expect(queriesOf(pool)).toEqual([0, 0, 0, 0])
    expect(pool.idleCount).toBe(4)
  })

  it('discards only the connection that stops answering and replaces it on the next tick', async () => {
    const pool = fakePool(4)
    const { warmup } = build(pool)
    warmup.onApplicationBootstrap()
    await idleClients(pool, 4)
    const dead = pool.clients[0]
    dead.query.mockRejectedValue(new Error('Query read timeout'))

    await warmup.tick()

    expect(dead.connection.stream.destroy).toHaveBeenCalledTimes(1)
    expect(dead.release).toHaveBeenCalledWith(true)
    expect(queriesOf(pool)).toEqual([1, 1, 1])
    expect(pool.idleCount).toBe(3)
    expect(warn).toHaveBeenCalledWith('PG pool warmup discarded 1 unresponsive connections')

    await warmup.tick()
    expect(pool.totalCount).toBe(4)
  })

  it('leaves nothing checked out when a checkout fails', async () => {
    const pool = fakePool(4)
    const { warmup } = build(pool)
    warmup.onApplicationBootstrap()
    await idleClients(pool, 4)
    pool.state.refuseCheckoutsAfter = pool.state.attempts + 2

    await warmup.tick()

    expect(pool.idleCount).toBe(4)
    expect(queriesOf(pool).filter((count) => count > 0)).toHaveLength(2)
    expect(warn).not.toHaveBeenCalledWith(expect.stringContaining('discarded'))
  })

  it('skips a tick that would overlap a slow one', async () => {
    const pool = fakePool(4)
    const waiters: Array<(value: unknown) => void> = []
    let released = false
    pool.state.answer = () => (released ? Promise.resolve() : new Promise((resolve) => waiters.push(resolve)))
    const { warmup } = build(pool)

    const slow = warmup.tick()
    await warmup.tick()
    expect(pool.connect).toHaveBeenCalledTimes(4)

    released = true
    for (const waiter of waiters.splice(0)) waiter(undefined)
    await slow
    expect(pool.idleCount).toBe(4)
  })
})
