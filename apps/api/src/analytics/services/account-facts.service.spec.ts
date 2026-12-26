/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import type Redis from 'ioredis'
import type { DataSource } from 'typeorm'
import type { TypedConfigService } from '../../config/typed-config.service'
import { AccountFactsService, accountFactsKey } from './account-facts.service'
import { AnalyticsConsentService } from './analytics-consent.service'

const accountRow = {
  email: 'ana@example.test',
  name: 'Ana',
  emailVerified: true,
  createdAt: new Date('2026-01-02T03:04:05Z'),
  organizations: 2,
  owner: true,
}

class TestRedis {
  status = 'ready'
  clock = Date.now()
  entries = new Map<string, { value: string; expiresAt: number | null }>()
  readonly expired: [string, number][] = []

  private prune() {
    for (const [key, entry] of this.entries) {
      if (entry.expiresAt !== null && entry.expiresAt <= this.clock) this.entries.delete(key)
    }
  }

  async get(key: string): Promise<string | null> {
    this.prune()
    return this.entries.get(key)?.value ?? null
  }

  async set(key: string, value: string, ...args: (string | number)[]): Promise<string | null> {
    this.prune()
    if (args.includes('NX') && this.entries.has(key)) return null
    let expiresAt: number | null = null
    for (let index = 0; index < args.length; index++) {
      if (args[index] === 'EX') expiresAt = this.clock + Number(args[index + 1]) * 1000
      if (args[index] === 'PX') expiresAt = this.clock + Number(args[index + 1])
      if (args[index] === 'PXAT') expiresAt = Number(args[index + 1])
    }
    this.entries.set(key, { value, expiresAt })
    return 'OK'
  }

  async del(...keys: string[]): Promise<number> {
    let removed = 0
    for (const key of keys) if (this.entries.delete(key)) removed++
    return removed
  }

  async expire(key: string, seconds: number): Promise<number> {
    this.prune()
    const entry = this.entries.get(key)
    if (!entry) return 0
    entry.expiresAt = this.clock + seconds * 1000
    this.expired.push([key, seconds])
    return 1
  }

  async eval(script: string, _numKeys: number, key: string, ...args: (string | number)[]): Promise<number> {
    this.prune()
    const entry = this.entries.get(key)
    if (!entry || entry.value !== String(args[0])) return 0
    if (script.includes("'del'")) {
      this.entries.delete(key)
      return 1
    }
    if (script.includes("'expire'")) {
      const seconds = Number(args[1])
      entry.expiresAt = this.clock + seconds * 1000
      this.expired.push([key, seconds])
      return 1
    }
    throw new Error('unsupported script')
  }

  advance(ms: number) {
    this.clock += ms
    this.prune()
  }

  ttlSeconds(key: string): number | undefined {
    this.prune()
    const entry = this.entries.get(key)
    if (!entry) return undefined
    if (entry.expiresAt === null) return -1
    return Math.ceil((entry.expiresAt - this.clock) / 1000)
  }
}

function makeDb(max = 10) {
  const query = jest.fn(async (sql: string) => {
    if (sql.includes('"emailVerified"')) return [accountRow]
    if (sql.includes('SELECT CASE WHEN NOT allowed')) return [{ value: 'default' }]
    if (sql.includes('SELECT "createdBy"')) return [{ value: 'member' }]
    return []
  })
  return { query, db: { query, options: { extra: { max } } } as unknown as DataSource }
}

const consentConfig = { getOrThrow: () => 1000 } as unknown as TypedConfigService

function freeSlotConsent() {
  return {
    withFreeSqlSlot: async <T>(read: () => Promise<T>): Promise<T | undefined> => read(),
  } as unknown as AnalyticsConsentService
}

async function until(condition: () => boolean) {
  for (let attempt = 0; attempt < 100; attempt++) {
    if (condition()) return
    await new Promise<void>((resolve) => setImmediate(resolve))
  }
  throw new Error('condition was not reached')
}

describe('AccountFactsService', () => {
  it('keeps the 60-second claim until PostHog accepts, then records the daily marker', async () => {
    const redis = new TestRedis()
    const { db } = makeDb()
    const facts = new AccountFactsService(db, redis as unknown as Redis, freeSlotConsent())
    let settle!: (accepted: boolean) => void
    const deliver = jest.fn(
      () =>
        new Promise<boolean>((resolve) => {
          settle = resolve
        }),
    )
    const attaching = facts.attach('ana', deliver)
    try {
      await until(() => deliver.mock.calls.length === 1)
      expect(deliver).toHaveBeenCalledWith(expect.objectContaining({ email: 'ana@example.test' }))
      expect(redis.expired).toEqual([])
      expect(redis.ttlSeconds(accountFactsKey('ana'))).toBe(60)
      settle(true)
      await attaching
    } finally {
      settle?.(false)
    }
    expect(redis.expired).toEqual([[accountFactsKey('ana'), 86_400]])
    expect(redis.ttlSeconds(accountFactsKey('ana'))).toBe(86_400)
  })

  it('keeps the 60-second claim when releasing a refused delivery fails, then retries after a minute', async () => {
    const redis = new TestRedis()
    const { db } = makeDb()
    const facts = new AccountFactsService(db, redis as unknown as Redis, freeSlotConsent())
    const evaluate = redis.eval.bind(redis)
    jest.spyOn(redis, 'eval').mockImplementation((script, ...rest) => {
      if (script.includes("'del'")) return Promise.reject(new Error('redis failed'))
      return evaluate(script, ...rest)
    })
    const refused = jest.fn(async () => false)
    await facts.attach('ana', refused)
    expect(refused).toHaveBeenCalledWith(expect.objectContaining({ email: 'ana@example.test' }))
    expect(redis.ttlSeconds(accountFactsKey('ana'))).toBe(60)

    redis.advance(60_000)
    const accepted = jest.fn(async () => true)
    await facts.attach('ana', accepted)
    expect(accepted).toHaveBeenCalledWith(expect.objectContaining({ email: 'ana@example.test' }))
    expect(redis.ttlSeconds(accountFactsKey('ana'))).toBe(86_400)
  })

  it('bounds the daily promotion when Redis stalls after PostHog accepts', async () => {
    const redis = new TestRedis()
    const { db } = makeDb()
    const facts = new AccountFactsService(db, redis as unknown as Redis, freeSlotConsent())
    jest.spyOn(redis, 'eval').mockImplementation(() => new Promise<number>(() => {}))
    const accepted = jest.fn(async () => true)
    const started = Date.now()
    await facts.attach('ana', accepted)
    const elapsed = Date.now() - started
    expect(accepted).toHaveBeenCalledWith(expect.objectContaining({ email: 'ana@example.test' }))
    expect(elapsed).toBeGreaterThanOrEqual(800)
    expect(elapsed).toBeLessThan(2500)
    expect(redis.ttlSeconds(accountFactsKey('ana'))).toBe(60)
  }, 5000)

  it('keeps the 60-second claim when releasing a failed read fails, then retries after a minute', async () => {
    const redis = new TestRedis()
    const { db, query } = makeDb()
    query.mockRejectedValueOnce(new Error('read failed'))
    const facts = new AccountFactsService(db, redis as unknown as Redis, freeSlotConsent())
    const release = jest.spyOn(redis, 'eval').mockRejectedValueOnce(new Error('redis failed'))
    const failed = jest.fn(async () => true)
    await facts.attach('ana', failed)
    expect(failed).toHaveBeenCalledWith(undefined)
    expect(redis.ttlSeconds(accountFactsKey('ana'))).toBe(60)
    release.mockRestore()

    redis.advance(60_000)
    const accepted = jest.fn(async () => true)
    await facts.attach('ana', accepted)
    expect(accepted).toHaveBeenCalledWith(expect.objectContaining({ email: 'ana@example.test' }))
    expect(redis.ttlSeconds(accountFactsKey('ana'))).toBe(86_400)
  })

  it('does not delete a successor claim when an abandoned claim reply arrives late', async () => {
    const redis = new TestRedis()
    const { db } = makeDb()
    const facts = new AccountFactsService(db, redis as unknown as Redis, freeSlotConsent())
    const originalSet = redis.set.bind(redis)
    let resolveFirst!: (value: string | null) => void
    let first = true
    jest.spyOn(redis, 'set').mockImplementation((key, value, ...args) => {
      if (!first) return originalSet(key, value, ...args)
      first = false
      void originalSet(key, value, ...args)
      return new Promise<string | null>((resolve) => (resolveFirst = resolve))
    })
    await facts.attach(
      'ana',
      jest.fn(async () => false),
    )
    redis.advance(60_000)
    const accepted = jest.fn(async () => true)
    await facts.attach('ana', accepted)
    expect(accepted).toHaveBeenCalledWith(expect.objectContaining({ email: 'ana@example.test' }))
    expect(redis.ttlSeconds(accountFactsKey('ana'))).toBe(86_400)

    resolveFirst('OK')
    await new Promise<void>((resolve) => setTimeout(resolve, 10))
    expect(redis.ttlSeconds(accountFactsKey('ana'))).toBe(86_400)
  }, 5000)

  it('sends without facts after about one second when the Redis claim never replies', async () => {
    const redis = new TestRedis()
    jest.spyOn(redis, 'set').mockImplementation(() => new Promise<string | null>(() => {}))
    const { db, query } = makeDb()
    const facts = new AccountFactsService(db, redis as unknown as Redis, freeSlotConsent())
    const deliver = jest.fn(async () => true)
    const started = Date.now()
    await facts.attach('ana', deliver)
    const elapsed = Date.now() - started
    expect(deliver).toHaveBeenCalledWith(undefined)
    expect(query).not.toHaveBeenCalled()
    expect(elapsed).toBeGreaterThanOrEqual(800)
    expect(elapsed).toBeLessThan(2500)
  }, 5000)

  it('sends without facts when the SQL read stalls past the gathering budget', async () => {
    const redis = new TestRedis()
    const query = jest.fn(() => new Promise<never>(() => {}))
    const db = { query, options: { extra: { max: 10 } } } as unknown as DataSource
    const facts = new AccountFactsService(db, redis as unknown as Redis, freeSlotConsent())
    const deliver = jest.fn(async () => true)
    const started = Date.now()
    await facts.attach('ana', deliver)
    const elapsed = Date.now() - started
    expect(deliver).toHaveBeenCalledWith(undefined)
    expect(query).toHaveBeenCalledTimes(1)
    expect(elapsed).toBeGreaterThanOrEqual(800)
    expect(elapsed).toBeLessThan(2500)
    expect(redis.ttlSeconds(accountFactsKey('ana'))).toBeUndefined()
  }, 5000)

  it('skips the facts read instead of queueing when every SQL slot is busy', async () => {
    const redis = new TestRedis()
    const { query } = makeDb()
    const db = { query, options: { extra: { max: 2 } } } as unknown as DataSource
    const consent = new AnalyticsConsentService(db, redis as unknown as Redis, consentConfig)
    let releaseSlot!: () => void
    const occupied = consent.withSqlSlot(() => new Promise<void>((resolve) => (releaseSlot = resolve)))
    const facts = new AccountFactsService(db, redis as unknown as Redis, consent)
    const deliver = jest.fn(async () => true)
    await facts.attach('ana', deliver)
    expect(deliver).toHaveBeenCalledWith(undefined)
    const factsReads = () => query.mock.calls.filter(([sql]) => String(sql).includes('"emailVerified"')).length
    expect(factsReads()).toBe(0)

    releaseSlot()
    await occupied
    await new Promise<void>((resolve) => setImmediate(resolve))
    expect(factsReads()).toBe(0)

    const next = jest.fn(async () => true)
    await facts.attach('ana', next)
    expect(next).toHaveBeenCalledWith(expect.objectContaining({ email: 'ana@example.test' }))
    expect(factsReads()).toBe(1)
  })
})

describe('cached consent Redis read', () => {
  it('bounds a silent read and carries the event from the stored decision', async () => {
    const redis = new TestRedis()
    const get = jest.spyOn(redis, 'get').mockImplementation(() => new Promise<string | null>(() => {}))
    const set = jest.spyOn(redis, 'set')
    const { db } = makeDb()
    const consent = new AnalyticsConsentService(db, redis as unknown as Redis, consentConfig)
    const send = jest.fn(async () => {})
    const started = Date.now()
    await expect(consent.dispatch({ users: ['member'], organizations: [] }, new Date(), send)).resolves.toBe(true)
    const elapsed = Date.now() - started
    expect(send).toHaveBeenCalledTimes(1)
    expect(get).toHaveBeenCalledTimes(1)
    expect(set).not.toHaveBeenCalled()
    expect(elapsed).toBeGreaterThanOrEqual(800)
    expect(elapsed).toBeLessThan(2500)
  }, 5000)

  it('keeps sharing one stalled Redis read until it settles', async () => {
    const redis = new TestRedis()
    let resolveGet!: (value: string | null) => void
    const get = jest
      .spyOn(redis, 'get')
      .mockImplementation(() => new Promise<string | null>((resolve) => (resolveGet = resolve)))
    const set = jest.spyOn(redis, 'set')
    const { db } = makeDb()
    const consent = new AnalyticsConsentService(db, redis as unknown as Redis, consentConfig)
    const send = jest.fn(async () => {})
    await expect(consent.dispatch({ users: ['member'], organizations: [] }, new Date(), send)).resolves.toBe(true)
    await expect(consent.dispatch({ users: ['member'], organizations: [] }, new Date(), send)).resolves.toBe(true)
    expect(send).toHaveBeenCalledTimes(2)
    expect(get).toHaveBeenCalledTimes(1)
    expect(set).not.toHaveBeenCalled()
    resolveGet('default')
    await new Promise<void>((resolve) => setImmediate(resolve))
  }, 8000)
})
