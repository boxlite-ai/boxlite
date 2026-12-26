/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { randomUUID } from 'node:crypto'
import { createServer } from 'node:http'
import type { AddressInfo } from 'node:net'
import type Redis from 'ioredis'
import type { DataSource } from 'typeorm'
import { readPostHogRequest } from '../../../test/posthog-request'
import type { TypedConfigService } from '../../config/typed-config.service'
import { AccountFactsService } from './account-facts.service'
import { AnalyticsConsentService, analyticsConsentCacheKey } from './analytics-consent.service'
import { AnalyticsService } from './analytics.service'

it('delivers the event and finishes shutdown while Redis accepts connections but never replies', async () => {
  const received: { event: string; properties: Record<string, unknown> }[] = []
  const server = createServer(async (request, response) => {
    const { batch } = await readPostHogRequest(request)
    received.push(...batch)
    response.writeHead(200, { 'Content-Type': 'application/json' }).end('{"results":{}}')
  })
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
  const never = () => new Promise<never>(() => {})
  const redis = {
    status: 'ready',
    get: jest.fn(never),
    set: jest.fn(never),
    del: jest.fn(never),
    expire: jest.fn(never),
  } as unknown as Redis
  const db = {
    options: { extra: { max: 10 } },
    query: jest.fn(async (sql: string) => {
      if (sql.includes('SELECT CASE WHEN NOT allowed')) return [{ value: 'default' }]
      if (sql.includes('SELECT "createdBy"')) return [{ value: 'member' }]
      return []
    }),
  } as unknown as DataSource
  const consent = new AnalyticsConsentService(db, redis, { getOrThrow: () => 1000 } as unknown as TypedConfigService)
  const accountFacts = new AccountFactsService(db, redis, consent)
  const config = {
    'posthog.apiKey': 'phc_test',
    'posthog.host': 'http://127.0.0.1:' + (server.address() as AddressInfo).port,
    'posthog.environment': 'test',
  }
  const analytics = new AnalyticsService(
    { get: (key: keyof typeof config) => config[key] } as unknown as TypedConfigService,
    consent,
    accountFacts,
  )
  let timer: ReturnType<typeof setTimeout> | undefined
  const deadline = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error('analytics shutdown waited for Redis')), 5000)
  })
  try {
    analytics.capture(
      { event: 'deadline.test', distinctId: 'member', uuid: randomUUID() },
      { users: ['member'], organizations: [] },
    )
    await Promise.race([analytics.onApplicationShutdown(), deadline])
    expect(received).toHaveLength(1)
    expect(received[0]).toMatchObject({
      event: 'deadline.test',
      properties: expect.objectContaining({ environment: 'test' }),
    })
    expect(received[0].properties).not.toHaveProperty('$set')
    expect(redis.get).toHaveBeenCalledTimes(1)
    expect(redis.set).toHaveBeenCalledTimes(1)
  } finally {
    if (timer) clearTimeout(timer)
    server.closeAllConnections()
    await new Promise<void>((resolve) => server.close(() => resolve()))
  }
}, 10000)

it('fails closed and drops a queued SQL read when Redis times out and every slot is busy', async () => {
  const never = () => new Promise<never>(() => {})
  const redis = {
    status: 'ready',
    get: jest.fn(never),
    set: jest.fn(never),
    del: jest.fn(never),
    expire: jest.fn(never),
    eval: jest.fn(never),
  } as unknown as Redis
  const query = jest.fn(async (sql: string) => {
    if (sql.includes('SELECT CASE WHEN NOT allowed')) return [{ value: 'default' }]
    return []
  })
  const db = { options: { extra: { max: 2 } }, query } as unknown as DataSource
  const consent = new AnalyticsConsentService(db, redis, { getOrThrow: () => 1000 } as unknown as TypedConfigService)
  let releaseSlot!: () => void
  const occupied = consent.withSqlSlot(() => new Promise<void>((resolve) => (releaseSlot = resolve)))
  const send = jest.fn(async () => {})
  const started = Date.now()
  await expect(consent.dispatch({ users: ['member'], organizations: [] }, new Date(), send)).resolves.toBe(false)
  const elapsed = Date.now() - started
  expect(send).not.toHaveBeenCalled()
  expect(query).not.toHaveBeenCalled()
  expect(elapsed).toBeGreaterThanOrEqual(1500)
  expect(elapsed).toBeLessThan(4000)
  releaseSlot()
  await occupied
  await new Promise<void>((resolve) => setImmediate(resolve))
  expect(query).not.toHaveBeenCalled()
}, 8000)

it('finishes shutdown when the consent SQL fallback query stalls after Redis times out', async () => {
  const received: unknown[] = []
  const server = createServer((request, response) => {
    received.push(request.url)
    response.writeHead(200, { 'Content-Type': 'application/json' }).end('{"results":{}}')
  })
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
  const never = () => new Promise<never>(() => {})
  const redis = {
    status: 'ready',
    get: jest.fn(never),
    set: jest.fn(never),
    del: jest.fn(never),
    expire: jest.fn(never),
    eval: jest.fn(never),
  } as unknown as Redis
  const query = jest.fn((sql: string) => {
    if (sql.includes('SELECT CASE WHEN NOT allowed')) return never()
    return Promise.resolve([])
  })
  const db = { options: { extra: { max: 10 } }, query } as unknown as DataSource
  const consent = new AnalyticsConsentService(db, redis, { getOrThrow: () => 1000 } as unknown as TypedConfigService)
  const accountFacts = new AccountFactsService(db, redis, consent)
  const config = {
    'posthog.apiKey': 'test-key',
    'posthog.host': 'http://127.0.0.1:' + (server.address() as AddressInfo).port,
    'posthog.environment': 'test',
  }
  const analytics = new AnalyticsService(
    { get: (key: keyof typeof config) => config[key] } as unknown as TypedConfigService,
    consent,
    accountFacts,
  )
  let timer: ReturnType<typeof setTimeout> | undefined
  const deadline = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error('analytics shutdown waited for stalled SQL')), 5000)
  })
  try {
    const started = Date.now()
    analytics.capture(
      { event: 'deadline.sql', distinctId: 'member', uuid: randomUUID() },
      { users: ['member'], organizations: [] },
    )
    await Promise.race([analytics.onApplicationShutdown(), deadline])
    const elapsed = Date.now() - started
    expect(elapsed).toBeLessThan(4500)
    expect(received).toHaveLength(0)
    expect(query.mock.calls.some(([sql]) => String(sql).includes('SELECT CASE WHEN NOT allowed'))).toBe(true)
  } finally {
    if (timer) clearTimeout(timer)
    server.closeAllConnections()
    await new Promise<void>((resolve) => server.close(() => resolve()))
  }
}, 10000)

it('bounds a stalled signup SQL read and keeps its slot until the query settles', async () => {
  const never = () => new Promise<never>(() => {})
  let resolveQuery!: (rows: { value: string | null }[]) => void
  const query = jest.fn(
    () =>
      new Promise<{ value: string | null }[]>((resolve) => {
        resolveQuery = resolve
      }),
  )
  const redis = {
    status: 'ready',
    get: jest.fn(never),
    set: jest.fn(never),
  } as unknown as Redis
  const db = { options: { extra: { max: 2 } }, query } as unknown as DataSource
  const consent = new AnalyticsConsentService(db, redis, { getOrThrow: () => 1000 } as unknown as TypedConfigService)
  const send = jest.fn(async () => {})
  const started = Date.now()
  await expect(
    consent.dispatch({ users: ['member'], organizations: [] }, new Date(), send, undefined, 'signup'),
  ).resolves.toBe(false)
  const elapsed = Date.now() - started
  expect(send).not.toHaveBeenCalled()
  expect(query).toHaveBeenCalledTimes(1)
  expect(elapsed).toBeGreaterThanOrEqual(800)
  expect(elapsed).toBeLessThan(2500)
  await expect(consent.withFreeSqlSlot(async () => 'busy')).resolves.toBeUndefined()
  resolveQuery([{ value: 'default' }])
  await new Promise<void>((resolve) => setImmediate(resolve))
  await expect(consent.withFreeSqlSlot(async () => 'free')).resolves.toBe('free')
}, 8000)

it('returns a fresh SQL consent decision when the cache fill stalls', async () => {
  const never = () => new Promise<never>(() => {})
  const redis = {
    status: 'ready',
    get: jest.fn(async () => null),
    set: jest.fn(never),
  } as unknown as Redis
  const query = jest.fn(async (sql: string) => {
    if (sql.includes('SELECT CASE WHEN NOT allowed')) return [{ value: 'default' }]
    return []
  })
  const db = { options: { extra: { max: 10 } }, query } as unknown as DataSource
  const consent = new AnalyticsConsentService(db, redis, { getOrThrow: () => 1000 } as unknown as TypedConfigService)
  const send = jest.fn(async () => {})
  const started = Date.now()
  await expect(consent.dispatch({ users: ['member'], organizations: [] }, new Date(), send)).resolves.toBe(true)
  const elapsed = Date.now() - started
  expect(send).toHaveBeenCalledTimes(1)
  expect(redis.set).toHaveBeenCalledTimes(1)
  const setArgs = (redis.set as jest.Mock).mock.calls[0]
  expect(setArgs.slice(0, 5)).toEqual([
    analyticsConsentCacheKey('grant', 'member'),
    'default',
    'PXAT',
    expect.any(Number),
    'NX',
  ])
  expect(setArgs[3]).toBeGreaterThanOrEqual(started + 29_000)
  expect(setArgs[3]).toBeLessThanOrEqual(Date.now() + 30_000)
  expect(elapsed).toBeGreaterThanOrEqual(800)
  expect(elapsed).toBeLessThan(2500)
}, 8000)

it('bounds a stalled ordinary cache-miss SQL read', async () => {
  const redis = {
    status: 'ready',
    get: jest.fn(async () => null),
    set: jest.fn(async () => 'OK'),
  } as unknown as Redis
  let resolveQuery!: (rows: { value: string | null }[]) => void
  const query = jest.fn(
    () =>
      new Promise<{ value: string | null }[]>((resolve) => {
        resolveQuery = resolve
      }),
  )
  const db = { options: { extra: { max: 10 } }, query } as unknown as DataSource
  const consent = new AnalyticsConsentService(db, redis, { getOrThrow: () => 1000 } as unknown as TypedConfigService)
  const send = jest.fn(async () => {})
  const started = Date.now()
  await expect(consent.dispatch({ users: ['member'], organizations: [] }, new Date(), send)).resolves.toBe(false)
  const elapsed = Date.now() - started
  expect(send).not.toHaveBeenCalled()
  expect(query).toHaveBeenCalledTimes(1)
  expect(redis.set).not.toHaveBeenCalled()
  expect(elapsed).toBeGreaterThanOrEqual(800)
  expect(elapsed).toBeLessThan(2500)
  resolveQuery([{ value: 'default' }])
  await new Promise<void>((resolve) => setImmediate(resolve))
}, 8000)

it('bounds a Redis-timeout fallback that joins an existing SQL read', async () => {
  const never = () => new Promise<never>(() => {})
  const redis = {
    status: 'ready',
    get: jest.fn(never),
    set: jest.fn(never),
    del: jest.fn(never),
    expire: jest.fn(never),
    eval: jest.fn(never),
  } as unknown as Redis
  const query = jest.fn(async () => [])
  const db = { options: { extra: { max: 10 } }, query } as unknown as DataSource
  const consent = new AnalyticsConsentService(db, redis, { getOrThrow: () => 1000 } as unknown as TypedConfigService)
  const existing = new Promise<string | null>(() => {})
  ;(consent as unknown as { databaseReads: Map<string, Promise<string | null>> }).databaseReads.set(
    analyticsConsentCacheKey('grant', 'member'),
    existing,
  )
  const send = jest.fn(async () => {})
  const started = Date.now()
  await expect(consent.dispatch({ users: ['member'], organizations: [] }, new Date(), send)).resolves.toBe(false)
  const elapsed = Date.now() - started
  expect(send).not.toHaveBeenCalled()
  expect(query).not.toHaveBeenCalled()
  expect(elapsed).toBeGreaterThanOrEqual(1500)
  expect(elapsed).toBeLessThan(3500)
}, 8000)
