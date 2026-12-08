/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { EventEmitter } from 'node:events'
import { context, trace } from '@opentelemetry/api'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import { BasicTracerProvider, InMemorySpanExporter, SimpleSpanProcessor } from '@opentelemetry/sdk-trace-base'
import { instrumentPgPoolTiming } from './pg-pool-timing'

const exporter = new InMemorySpanExporter()
const tracerProvider = new BasicTracerProvider({ spanProcessors: [new SimpleSpanProcessor(exporter)] })

class FakeClient {
  readonly connection = new EventEmitter()
  callback?: () => void

  connect(callback: () => void) {
    this.callback = callback
  }
}

class FakePool {
  _idle: unknown[] = []
  client?: FakeClient

  connect(pending?: { callback: jest.Mock }) {
    if (pending) this.newClient(pending)
    else this._pulseQueryQueue()
  }

  _pulseQueryQueue() {}

  newClient(_pending: { callback: jest.Mock }) {
    this.client = new FakeClient()
    return this.client
  }
}

describe('pg pool connection timing', () => {
  let now: number

  beforeAll(() => {
    context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable())
    trace.setGlobalTracerProvider(tracerProvider)
  })

  beforeEach(() => {
    exporter.reset()
    now = 0
    jest.spyOn(performance, 'now').mockImplementation(() => now)
    instrumentPgPoolTiming(FakePool, FakeClient)
  })

  afterEach(() => {
    jest.restoreAllMocks()
  })

  it('separates pool wait, socket connect, startup, and physical connection on the existing span', () => {
    const pool = new FakePool()
    const root = tracerProvider.getTracer('test').startSpan('pg-pool.connect')

    context.with(trace.setSpan(context.active(), root), () => {
      const pending = { callback: jest.fn() }
      pool.connect(pending)
      const client = pool.client!
      client.connect(() => pending.callback())
      now = 5
      client.connection.emit('connect')
      now = 8
      client.connection.emit('readyForQuery')
      now = 10
      client.callback!()
    })
    const rootSpanId = root.spanContext().spanId
    root.end()

    const span = exporter.getFinishedSpans().find((candidate) => candidate.spanContext().spanId === rootSpanId)
    expect(span?.attributes).toMatchObject({
      'db.pool.new_client': true,
      'db.pool.wait_duration_ms': 0,
      'db.pool.physical_connect_duration_ms': 10,
      'db.client.tcp_connect_duration_ms': 5,
      'db.client.startup_duration_ms': 3,
    })
    expect(exporter.getFinishedSpans()).toHaveLength(1)
  })

  it('records an idle checkout without physical connection attributes', () => {
    const pool = new FakePool()
    pool._idle = [{}]
    const root = tracerProvider.getTracer('test').startSpan('pg-pool.connect')

    jest.mocked(performance.now).mockImplementationOnce(() => 0).mockImplementation(() => 12)
    context.with(trace.setSpan(context.active(), root), () => {
      pool.connect()
    })
    const rootSpanId = root.spanContext().spanId
    root.end()

    const span = exporter.getFinishedSpans().find((candidate) => candidate.spanContext().spanId === rootSpanId)
    expect(span?.attributes).toMatchObject({
      'db.pool.new_client': false,
      'db.pool.wait_duration_ms': 12,
    })
    expect(span?.attributes).not.toHaveProperty('db.pool.physical_connect_duration_ms')
    expect(span?.attributes).not.toHaveProperty('db.client.tcp_connect_duration_ms')
    expect(span?.attributes).not.toHaveProperty('db.client.startup_duration_ms')
  })

  it('does not add connection attributes to checkouts faster than 10ms', () => {
    const pool = new FakePool()
    const root = tracerProvider.getTracer('test').startSpan('pg-pool.connect')

    context.with(trace.setSpan(context.active(), root), () => {
      const pending = { callback: jest.fn() }
      pool.connect(pending)
      pool.client!.connect(() => undefined)
      now = 5
      pending.callback()
    })
    const rootSpanId = root.spanContext().spanId
    root.end()

    const span = exporter.getFinishedSpans().find((candidate) => candidate.spanContext().spanId === rootSpanId)
    expect(Object.keys(span?.attributes ?? {}).filter((key) => key.startsWith('db.'))).toHaveLength(0)
  })
})
