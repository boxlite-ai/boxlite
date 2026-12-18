/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { context, trace } from '@opentelemetry/api'
import { logs } from '@opentelemetry/api-logs'
import { InMemoryLogRecordExporter, LoggerProvider, SimpleLogRecordProcessor } from '@opentelemetry/sdk-logs'
import { BasicTracerProvider, InMemorySpanExporter, SimpleSpanProcessor } from '@opentelemetry/sdk-trace-base'
import { subscribeBusinessEvents } from './business-event.util'
import {
  captureRequestExecMode,
  classifyHttpOutcome,
  extractRequestId,
  getRequestExecMode,
  recordHttpRequestCompleted,
  resolveHttpOperation,
} from './http-telemetry.util'

describe('http-telemetry.util', () => {
  const logExporter = new InMemoryLogRecordExporter()
  const loggerProvider = new LoggerProvider({
    processors: [new SimpleLogRecordProcessor(logExporter)],
  })
  const spanExporter = new InMemorySpanExporter()
  const tracerProvider = new BasicTracerProvider({
    spanProcessors: [new SimpleSpanProcessor(spanExporter)],
  })

  beforeAll(() => {
    logs.setGlobalLoggerProvider(loggerProvider)
    trace.setGlobalTracerProvider(tracerProvider)
  })

  beforeEach(() => {
    logExporter.reset()
    spanExporter.reset()
  })

  afterAll(async () => {
    await loggerProvider.shutdown()
    await tracerProvider.shutdown()
    logs.disable()
    trace.disable()
  })

  it.each([
    ['POST', '/api/v1/boxes', 'box.create', '/api/v1/boxes'],
    ['POST', '/api/v1/:prefix/boxes', 'box.create', '/api/v1/boxes'],
    ['POST', '/api/v1/boxes/:boxId/start', 'box.start', '/api/v1/boxes/:boxId/start'],
    ['POST', '/api/v1/:prefix/boxes/:boxId/start', 'box.start', '/api/v1/boxes/:boxId/start'],
    ['POST', '/api/v1/boxes/:boxId/stop', 'box.stop', '/api/v1/boxes/:boxId/stop'],
    ['POST', '/api/v1/:prefix/boxes/:boxId/stop', 'box.stop', '/api/v1/boxes/:boxId/stop'],
    ['DELETE', '/api/v1/boxes/:boxId', 'box.delete', '/api/v1/boxes/:boxId'],
    ['DELETE', '/api/v1/:prefix/boxes/:boxId', 'box.delete', '/api/v1/boxes/:boxId'],
    ['POST', '/api/v1/boxes/:boxId/exec', 'box.exec', '/api/v1/boxes/:boxId/exec'],
    ['POST', '/api/v1/:prefix/boxes/:boxId/exec', 'box.exec', '/api/v1/boxes/:boxId/exec'],
    ['POST', '/api/preview/:boxId/ensure-ready', 'box.resume', '/api/preview/:boxId/ensure-ready'],
  ])('normalizes matched Express route %s %s to %s', (method, route, operation, canonicalRoute) => {
    expect(resolveHttpOperation(method, route, '/ignored')).toEqual({
      operation,
      route: canonicalRoute,
    })
  })

  it.each([
    ['GET', '/api/v1/boxes'],
    ['GET', '/api/v1/boxes/:boxId'],
    ['GET', '/api/v1/boxes/:boxId/executions/:execId/attach'],
    ['GET', '/api/v1/:prefix/boxes/:boxId/executions/:execId/attach'],
    ['POST', '/api/v1/volumes'],
    ['DELETE', '/api/v1/boxes/:boxId/ssh'],
    ['DELETE', '/api/v1/boxes/:boxId/executions/:execId'],
  ])('excludes non-target Express route %s %s', (method, route) => {
    expect(resolveHttpOperation(method, route, route)).toBeUndefined()
  })

  it.each([
    ['POST', '/api/v1/boxes?foo=1', 'box.create', '/api/v1/boxes'],
    ['POST', '/api/v1/org-secret/boxes/', 'box.create', '/api/v1/boxes'],
    ['POST', '/api/v1/boxes/box-secret/start', 'box.start', '/api/v1/boxes/:boxId/start'],
    ['POST', '/api/v1/org-secret/boxes/box-secret/stop?force=true', 'box.stop', '/api/v1/boxes/:boxId/stop'],
    ['DELETE', '/api/v1/org-secret/boxes/box-secret', 'box.delete', '/api/v1/boxes/:boxId'],
    ['DELETE', '/api/v1/boxes/boxes', 'box.delete', '/api/v1/boxes/:boxId'],
    ['POST', '/api/v1/org-secret/boxes/box-secret/exec#frag', 'box.exec', '/api/v1/boxes/:boxId/exec'],
    ['POST', '/api/preview/box-secret/ensure-ready', 'box.resume', '/api/preview/:boxId/ensure-ready'],
  ])('resolves pre-routing fallback %s %s without leaking raw identifiers', (method, rawUrl, operation, route) => {
    const resolved = resolveHttpOperation(method, undefined, rawUrl)
    expect(resolved).toEqual({ operation, route })
    expect(resolved?.route).not.toContain('secret')
  })

  it.each([
    ['GET', '/api/v1/boxes'],
    ['DELETE', '/api/v1/boxes/boxes/ssh'],
    ['DELETE', '/api/v1/org-1/boxes/box-1/ssh'],
    ['DELETE', '/api/v1/boxes/..'],
    ['POST', '/api/v1/boxes/box-1/files'],
    ['GET', '/api/v1/org-secret/boxes/box-secret/executions/exec-secret/attach?ticket=secret'],
    ['GET', '/health'],
  ])('rejects non-target raw URL %s %s on pre-routing fallback', (method, rawUrl) => {
    expect(resolveHttpOperation(method, undefined, rawUrl)).toBeUndefined()
  })

  it.each([
    [101, false, false, 'success'],
    [200, false, false, 'success'],
    [201, false, false, 'success'],
    [204, false, false, 'success'],
    [202, false, false, 'accepted'],
    [408, false, false, 'timeout'],
    [504, false, false, 'timeout'],
    [400, false, false, 'client_error'],
    [401, false, false, 'client_error'],
    [404, false, false, 'client_error'],
    [409, false, false, 'client_error'],
    [429, false, false, 'client_error'],
    [500, false, false, 'server_error'],
    [502, false, false, 'server_error'],
    [503, false, false, 'server_error'],
    [200, false, true, 'server_error'],
    [202, false, true, 'server_error'],
    [200, true, true, 'client_disconnect'],
    [200, true, false, 'client_disconnect'],
    [202, true, false, 'client_disconnect'],
    [undefined, true, false, 'client_disconnect'],
    [undefined, false, false, 'client_disconnect'],
    [undefined, false, true, 'server_error'],
  ] as const)(
    'classifies status=%s disconnected=%s hasError=%s as %s',
    (statusCode, disconnected, hasError, expected) => {
      expect(classifyHttpOutcome(statusCode, disconnected, hasError)).toBe(expected)
    },
  )

  it.each([
    [undefined, undefined],
    [null, undefined],
    ['unparsed', undefined],
    [[], undefined],
    [{}, 'async'],
    [{ sync: false }, 'async'],
    [{ sync: true }, 'sync'],
  ] as const)('captures exec mode from parsed body %j', (body, expected) => {
    const req = { body }
    expect(captureRequestExecMode(req)).toBe(expected)
    expect(getRequestExecMode(req)).toBe(expected)
  })

  it('extracts x-request-id headers', () => {
    expect(extractRequestId({ 'x-request-id': ' req-123 ' })).toBe('req-123')
    expect(extractRequestId({ 'x-request-id': ['req-first', 'req-second'] })).toBe('req-first')
    expect(extractRequestId({ 'x-request-id': '   ' })).toBeUndefined()
    expect(extractRequestId(undefined)).toBeUndefined()
  })

  it('emits one OTel completion log bound to the active span context without triggering business events', () => {
    const businessEvents: unknown[] = []
    const unsubscribe = subscribeBusinessEvents((event) => businessEvents.push(event))
    try {
      const span = trace.getTracer('test').startSpan('POST /api/v1/boxes/:boxId/exec')
      const spanContext = trace.setSpan(context.active(), span)
      const completedAt = new Date('2026-12-12T04:00:00.000Z')
      span.end()

      recordHttpRequestCompleted({
        method: 'POST',
        route: '/api/v1/boxes/:boxId/exec',
        operation: 'box.exec',
        durationMs: 42.5,
        statusCode: 200,
        outcome: 'success',
        execMode: 'sync',
        requestId: 'req-abc',
        completedAt,
        spanContext,
      })

      const records = logExporter.getFinishedLogRecords()
      expect(records).toHaveLength(1)
      expect(records[0].body).toBe('http.request.completed')
      expect(records[0].instrumentationScope.name).toBe('boxlite.api.request')
      expect(records[0].spanContext).toMatchObject({
        traceId: span.spanContext().traceId,
        spanId: span.spanContext().spanId,
      })
      expect(records[0].attributes).toEqual({
        event_id: expect.any(String),
        completed_at: '2026-12-12T04:00:00.000Z',
        duration_ms: 42.5,
        'http.operation': 'box.exec',
        'http.route': '/api/v1/boxes/:boxId/exec',
        'http.request.method': 'POST',
        'http.response.status_code': 200,
        outcome: 'success',
        'boxlite.exec.mode': 'sync',
        'boxlite.exec.replayed': false,
        request_id: 'req-abc',
      })
      expect(businessEvents).toHaveLength(0)
    } finally {
      unsubscribe()
    }
  })
})
