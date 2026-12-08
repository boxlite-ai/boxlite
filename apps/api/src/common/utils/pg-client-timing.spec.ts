/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { EventEmitter } from 'node:events'
import { context, trace } from '@opentelemetry/api'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import { BasicTracerProvider, InMemorySpanExporter, SimpleSpanProcessor } from '@opentelemetry/sdk-trace-base'
import type { Span } from '@opentelemetry/api'
import { attachPgQuerySpan, instrumentPgClientTiming } from './pg-client-timing'

const exporter = new InMemorySpanExporter()
const tracerProvider = new BasicTracerProvider({ spanProcessors: [new SimpleSpanProcessor(exporter)] })

class FakeClient {
  readonly connection = new EventEmitter()
  _queryQueue: Array<{ callback: jest.Mock }> = []
  _activeQuery: { callback: jest.Mock } | null = null
  readyForQuery = true

  query(span: Span) {
    attachPgQuerySpan(span)
    const query = { callback: jest.fn() }
    this._queryQueue.push(query)
    this._pulseQueryQueue()
    return query
  }

  _pulseQueryQueue() {
    if (!this.readyForQuery) return
    this._activeQuery = this._queryQueue.shift() ?? null
    if (this._activeQuery) this.readyForQuery = false
  }
}

describe('pg client query timing', () => {
  let now: number

  beforeAll(() => {
    context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable())
    trace.setGlobalTracerProvider(tracerProvider)
  })

  beforeEach(() => {
    exporter.reset()
    now = 0
    jest.spyOn(performance, 'now').mockImplementation(() => now)
    instrumentPgClientTiming(FakeClient)
  })

  afterEach(() => {
    jest.restoreAllMocks()
  })

  async function runQuery(
    client: FakeClient,
    times: { firstResponse: number; commandComplete: number; readyForQuery: number; callback: number },
  ) {
    const root = tracerProvider.getTracer('test').startSpan('root')
    const driver = tracerProvider.getTracer('test').startSpan('pg.query:INSERT boxlite')
    await context.with(trace.setSpan(context.active(), root), async () => {
      const query = client.query(driver)
      now = times.firstResponse
      client.connection.emit('message', { name: 'parseComplete' })
      now = times.commandComplete
      client.connection.emit('message', { name: 'commandComplete' })
      now = times.readyForQuery
      client.connection.emit('message', { name: 'readyForQuery' })
      now = times.callback
      query.callback(undefined, {})
    })
    const driverSpanId = driver.spanContext().spanId
    driver.end()
    root.end()
    return exporter.getFinishedSpans().find((span) => span.spanContext().spanId === driverSpanId)!
  }

  it('adds complete protocol timing to the existing driver span without another span', async () => {
    const client = new FakeClient()

    const driver = await runQuery(client, { firstResponse: 5, commandComplete: 8, readyForQuery: 10, callback: 12 })

    expect(driver.attributes).toMatchObject({
      'db.client.queue_length': 0,
      'db.client.queue_wait_duration_ms': 0,
      'db.client.first_response_wait_duration_ms': 5,
      'db.client.first_response_type': 'parseComplete',
      'db.client.command_complete_wait_duration_ms': 8,
      'db.client.ready_for_query_wait_duration_ms': 2,
      'db.client.ready_to_callback_duration_ms': 2,
    })
    expect(exporter.getFinishedSpans().filter((span) => span.name === 'pg.client.query')).toHaveLength(0)
    expect(exporter.getFinishedSpans().flatMap((span) => span.events)).toHaveLength(0)
  })

  it('measures queueing and each later protocol boundary on the same client', async () => {
    const client = new FakeClient()
    client._activeQuery = { callback: jest.fn() }
    client.readyForQuery = false
    const root = tracerProvider.getTracer('test').startSpan('root')
    const driver = tracerProvider.getTracer('test').startSpan('pg.query:INSERT boxlite')

    await context.with(trace.setSpan(context.active(), root), async () => {
      const query = client.query(driver)
      now = 5
      client._activeQuery = null
      client.readyForQuery = true
      client._pulseQueryQueue()
      now = 10
      client.connection.emit('message', { name: 'parseComplete' })
      now = 15
      client.connection.emit('message', { name: 'commandComplete' })
      now = 18
      client.connection.emit('message', { name: 'readyForQuery' })
      now = 20
      query.callback(undefined, {})
    })
    const driverSpanId = driver.spanContext().spanId
    driver.end()
    root.end()
    const finishedDriver = exporter.getFinishedSpans().find((span) => span.spanContext().spanId === driverSpanId)

    expect(finishedDriver?.attributes).toMatchObject({
      'db.client.queue_length': 1,
      'db.client.queue_wait_duration_ms': 5,
      'db.client.first_response_wait_duration_ms': 5,
      'db.client.command_complete_wait_duration_ms': 10,
      'db.client.ready_for_query_wait_duration_ms': 3,
      'db.client.ready_to_callback_duration_ms': 2,
    })
  })

  it('does not add timing attributes to queries faster than 10ms', async () => {
    const client = new FakeClient()

    const driver = await runQuery(client, { firstResponse: 2, commandComplete: 3, readyForQuery: 4, callback: 5 })

    expect(Object.keys(driver.attributes).filter((key) => key.startsWith('db.client.'))).toHaveLength(0)
  })
})
