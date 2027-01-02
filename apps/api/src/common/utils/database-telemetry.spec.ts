/*
 * SPDX-License-Identifier: AGPL-3.0-only
 * Copyright (c) 2026 BoxLite AI
 */

import { context, metrics, trace } from '@opentelemetry/api'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import { BasicTracerProvider, InMemorySpanExporter, SimpleSpanProcessor } from '@opentelemetry/sdk-trace-base'
import { DatabaseTelemetry } from './database-telemetry'

const spanExporter = new InMemorySpanExporter()
const tracerProvider = new BasicTracerProvider({ spanProcessors: [new SimpleSpanProcessor(spanExporter)] })

describe('DatabaseTelemetry', () => {
  beforeAll(() => {
    context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable())
    trace.setGlobalTracerProvider(tracerProvider)
  })
  beforeEach(() => {
    spanExporter.reset()
    jest.restoreAllMocks()
  })

  it('reads current PostgreSQL pool occupancy on every collection', () => {
    const callbacks: Array<(observation: { observe(value: number): void }) => void> = []
    const observations: Array<[string, number]> = []
    jest.spyOn(metrics, 'getMeter').mockReturnValue({
      createObservableGauge: () => ({
        addCallback: (callback: (observation: { observe(value: number): void }) => void) => callbacks.push(callback),
      }),
      createHistogram: () => ({ record: jest.fn() }),
    } as any)
    const pool = { totalCount: 10, idleCount: 3, waitingCount: 7, connect: jest.fn() }
    const dataSource = { options: { type: 'postgres' }, driver: { master: pool }, queryResultCache: undefined }

    new DatabaseTelemetry(dataSource as any).onModuleInit()
    pool.totalCount = 11
    pool.idleCount = 2
    pool.waitingCount = 9
    for (const callback of callbacks) callback({ observe: (value) => observations.push(['current', value]) })

    expect(observations.map(([, value]) => value)).toEqual([11, 2, 9])
  })

  it('measures promise and callback connection acquisition without changing their results', async () => {
    const record = jest.fn()
    jest.spyOn(metrics, 'getMeter').mockReturnValue({
      createObservableGauge: () => ({ addCallback: jest.fn() }),
      createHistogram: () => ({ record }),
    } as any)
    const client = { query: jest.fn() }
    const pool = {
      totalCount: 1,
      idleCount: 1,
      waitingCount: 0,
      connect(callback?: (error: null, value: typeof client) => void) {
        if (callback) {
          callback(null, client)
          return undefined
        }
        return Promise.resolve(client)
      },
    }
    const telemetry = new DatabaseTelemetry({
      options: { type: 'postgres' },
      driver: { master: pool },
      queryResultCache: undefined,
    } as any)
    telemetry.onModuleInit()

    await expect(pool.connect()).resolves.toBe(client)
    const callbackResult = await new Promise((resolve) => pool.connect((_error, value) => resolve(value)))
    expect(callbackResult).toBe(client)
    expect(record).toHaveBeenCalledTimes(2)
    expect(record.mock.calls.every(([, attributes]) => attributes.status === 'success')).toBe(true)
  })

  it.each([
    ['hit', { time: 1, duration: 60_000, result: [] }, false],
    ['stale', { time: 1, duration: 60_000, result: [] }, true],
    ['miss', undefined, false],
  ])('marks the real TypeORM cache result as %s', async (result, cached, expired) => {
    const cache = {
      getFromCache: jest.fn().mockResolvedValue(cached),
      isExpired: jest.fn().mockReturnValue(expired),
    }
    const dataSource = { options: { type: 'postgres' }, driver: {}, queryResultCache: cache }
    const telemetry = new DatabaseTelemetry(dataSource as any)
    telemetry.onModuleInit()

    const options = { identifier: 'region:60s:not-an-attribute', duration: 60_000 }
    await expect(cache.getFromCache(options as any)).resolves.toBe(cached)

    const spans = spanExporter.getFinishedSpans().filter((span) => span.name === 'typeorm.query_cache_read')
    expect(spans).toHaveLength(1)
    expect(spans[0].attributes).toMatchObject({
      'cache.system': 'typeorm',
      'cache.name': 'region_60s',
      'cache.result': result,
    })
    expect(Object.values(spans[0].attributes)).not.toContain('region:60s:not-an-attribute')
  })

  it('activates the cache-read span for nested Redis instrumentation', async () => {
    let activeSpanId: string | undefined
    const cached = { time: 1, duration: 60_000, result: [] }
    const cache = {
      getFromCache: jest.fn(async () => {
        activeSpanId = trace.getActiveSpan()?.spanContext().spanId
        return cached
      }),
      isExpired: () => false,
    }
    new DatabaseTelemetry({
      options: { type: 'postgres' },
      driver: {},
      queryResultCache: cache,
    } as any).onModuleInit()

    const parent = trace.getTracer('test').startSpan('parent')
    await context.with(trace.setSpan(context.active(), parent), () => (cache.getFromCache as any)({ duration: 1 }))
    parent.end()

    const child = spanExporter.getFinishedSpans().find((span) => span.name === 'typeorm.query_cache_read')
    expect(activeSpanId).toBe(child?.spanContext().spanId)
    expect(child?.parentSpanContext?.spanId).toBe(parent.spanContext().spanId)
  })

  it('covers the complete TypeORM commit with a child transaction span', async () => {
    const manager = {
      transaction: jest.fn(async (operation: () => Promise<string>) => {
        await new Promise((resolve) => setTimeout(resolve, 5))
        return operation()
      }),
    }
    new DatabaseTelemetry({
      options: { type: 'postgres' },
      driver: {},
      manager,
      queryResultCache: undefined,
    } as any).onModuleInit()
    const parent = trace.getTracer('test').startSpan('request')

    await expect(
      context.with(trace.setSpan(context.active(), parent), () => manager.transaction(async () => 'committed')),
    ).resolves.toBe('committed')
    parent.end()

    const transaction = spanExporter.getFinishedSpans().find((span) => span.name === 'db.transaction')
    expect(transaction).toBeDefined()
    expect(transaction?.parentSpanContext?.spanId).toBe(parent.spanContext().spanId)
    expect(transaction?.attributes).toMatchObject({ 'db.system': 'postgresql', 'db.transaction.outcome': 'commit' })
    const duration = transaction?.duration ?? [0, 0]
    expect(duration[0] * 1e3 + duration[1] / 1e6).toBeGreaterThanOrEqual(4)
  })

  it('ends the transaction span after rollback and preserves the error', async () => {
    const failure = new Error('commit rejected')
    const manager = {
      transaction: jest.fn(async (operation: () => Promise<void>) => operation()),
    }
    new DatabaseTelemetry({
      options: { type: 'postgres' },
      driver: {},
      manager,
      queryResultCache: undefined,
    } as any).onModuleInit()

    await expect(manager.transaction(async () => Promise.reject(failure))).rejects.toBe(failure)

    const transaction = spanExporter.getFinishedSpans().find((span) => span.name === 'db.transaction')
    expect(transaction?.attributes['db.transaction.outcome']).toBe('rollback')
    expect(transaction?.status).toMatchObject({ code: 2, message: 'commit rejected' })
  })

  it.each([
    ['region:30s:region-1', 'region_30s'],
    ['region:60s:region-1', 'region_60s'],
    ['runner:lookup:runner-1', 'runner_lookup'],
    ['box:lookup:by-id:box-1', 'box_lookup'],
    ['box:lookup:by-name:private', 'box_lookup'],
    ['runner:proxy-target:runner-1', 'runner_proxy_target'],
    ['other-cache-key', 'other'],
  ])('classifies cache %s without exposing its identifier', async (identifier, cacheName) => {
    const cached = { time: 1, duration: 60_000, result: [] }
    const cache = { getFromCache: jest.fn().mockResolvedValue(cached), isExpired: jest.fn().mockReturnValue(false) }
    new DatabaseTelemetry({
      options: { type: 'postgres' },
      driver: {},
      queryResultCache: cache,
    } as any).onModuleInit()

    const parent = trace.getTracer('test').startSpan('lookup')
    await context.with(trace.setSpan(context.active(), parent), () => cache.getFromCache({ identifier }))
    parent.end()

    const operation = spanExporter.getFinishedSpans().find((span) => span.name === 'typeorm.query_cache_read')
    expect(operation?.attributes).toMatchObject({ 'cache.name': cacheName, 'cache.result': 'hit' })
    const lookup = spanExporter.getFinishedSpans().find((span) => span.name === 'lookup')
    if (cacheName === 'box_lookup') {
      const key = identifier.startsWith('box:lookup:by-id:') ? 'cache.by_id.result' : 'cache.by_name.result'
      expect(lookup?.attributes[key]).toBe('hit')
    } else expect(lookup?.attributes['cache.result']).toBe(cacheName === 'runner_lookup' ? 'hit' : undefined)
    expect(Object.values(operation?.attributes ?? {})).not.toContain(identifier)
  })

  it.each([
    ['miss', 'hit'],
    ['hit', 'error'],
  ])('keeps the ID %s and name %s visible on one lookup', async (idResult, nameResult) => {
    const hit = { time: 1, duration: 60_000, result: '[]' }
    const read = jest.fn().mockResolvedValueOnce(idResult === 'hit' ? hit : undefined)
    if (nameResult === 'error') read.mockRejectedValueOnce(new Error('cache unavailable'))
    else read.mockResolvedValueOnce(hit)
    const cache = { getFromCache: read, isExpired: () => false }
    new DatabaseTelemetry({
      options: { type: 'postgres' },
      driver: {},
      queryResultCache: cache,
    } as never).onModuleInit()
    await trace.getTracer('test').startActiveSpan('box.lookup', async (span) => {
      await cache.getFromCache({ identifier: 'box:lookup:by-id:private' })
      await cache.getFromCache({ identifier: 'box:lookup:by-name:private' }).catch(() => undefined)
      span.end()
    })
    const lookup = spanExporter.getFinishedSpans().find((s) => s.name === 'box.lookup')
    expect(lookup?.attributes).toEqual({ 'cache.by_id.result': idResult, 'cache.by_name.result': nameResult })
  })

  it('skips pool, cache, and transaction patches for non-PostgreSQL data sources', () => {
    const meter = jest.spyOn(metrics, 'getMeter')

    expect(() =>
      new DatabaseTelemetry({
        options: { type: 'sqlite' },
        driver: {},
        queryResultCache: undefined,
      } as any).onModuleInit(),
    ).not.toThrow()
    expect(meter).not.toHaveBeenCalled()
  })

  it('preserves synchronous pool results and thrown acquisition errors while recording their status', () => {
    const record = jest.fn()
    jest.spyOn(metrics, 'getMeter').mockReturnValue({
      createObservableGauge: () => ({ addCallback: jest.fn() }),
      createHistogram: () => ({ record }),
    } as any)
    const client = { query: jest.fn() }
    const failure = new Error('pool closed')
    const pool = {
      totalCount: 0,
      idleCount: 0,
      waitingCount: 0,
      connect: jest
        .fn()
        .mockReturnValueOnce(client)
        .mockImplementationOnce(() => {
          throw failure
        }),
    }
    new DatabaseTelemetry({
      options: { type: 'postgres' },
      driver: { master: pool },
      queryResultCache: undefined,
    } as any).onModuleInit()

    expect(pool.connect()).toBe(client)
    expect(() => pool.connect()).toThrow(failure)
    expect(record.mock.calls.map(([, attributes]) => attributes.status)).toEqual(['success', 'error'])
  })

  it('records callback-style pool acquisition errors', () => {
    const record = jest.fn()
    jest.spyOn(metrics, 'getMeter').mockReturnValue({
      createObservableGauge: () => ({ addCallback: jest.fn() }),
      createHistogram: () => ({ record }),
    } as any)
    const failure = new Error('acquisition failed')
    const pool = {
      totalCount: 0,
      idleCount: 0,
      waitingCount: 0,
      connect: jest.fn((callback: (error: Error) => void) => callback(failure)),
    }
    new DatabaseTelemetry({
      options: { type: 'postgres' },
      driver: { master: pool },
      queryResultCache: undefined,
    } as any).onModuleInit()

    pool.connect(jest.fn())

    expect(record).toHaveBeenCalledWith(expect.any(Number), { status: 'error' })
  })

  it('records rejected promise pool acquisitions', async () => {
    const record = jest.fn()
    jest.spyOn(metrics, 'getMeter').mockReturnValue({
      createObservableGauge: () => ({ addCallback: jest.fn() }),
      createHistogram: () => ({ record }),
    } as any)
    const failure = new Error('pool rejected')
    const pool = {
      totalCount: 0,
      idleCount: 0,
      waitingCount: 0,
      connect: jest.fn().mockRejectedValue(failure),
    }
    new DatabaseTelemetry({
      options: { type: 'postgres' },
      driver: { master: pool },
      queryResultCache: undefined,
    } as any).onModuleInit()

    await expect(pool.connect()).rejects.toBe(failure)
    expect(record).toHaveBeenCalledWith(expect.any(Number), { status: 'error' })
  })

  it('preserves cache read errors on the parent event', async () => {
    const failure = new Error('cache unavailable')
    const cache = { getFromCache: jest.fn().mockRejectedValue(failure), isExpired: jest.fn() }
    const telemetry = new DatabaseTelemetry({
      options: { type: 'postgres' },
      driver: {},
      queryResultCache: cache,
    } as any)
    telemetry.onModuleInit()

    await expect(cache.getFromCache({ duration: 1 } as any)).rejects.toBe(failure)

    const span = spanExporter.getFinishedSpans().find((span) => span.name === 'typeorm.query_cache_read')
    expect(span?.status.code).toBe(2)
    expect(span?.events.some((event) => event.name === 'exception')).toBe(true)
  })
})
