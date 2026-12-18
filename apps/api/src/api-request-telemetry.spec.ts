/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

jest.mock('@opentelemetry/sdk-node', () => {
  const actual = jest.requireActual('@opentelemetry/sdk-node')
  return {
    ...actual,
    NodeSDK: class extends actual.NodeSDK {
      start(): void {}
    },
  }
})

import {
  context,
  metrics,
  propagation,
  SpanKind,
  SpanStatusCode,
  TraceFlags,
  trace,
  type TextMapPropagator,
} from '@opentelemetry/api'
import { logs } from '@opentelemetry/api-logs'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import { registerInstrumentations } from '@opentelemetry/instrumentation'
import { ExpressLayerType } from '@opentelemetry/instrumentation-express'
import { InMemoryLogRecordExporter, LoggerProvider, SimpleLogRecordProcessor } from '@opentelemetry/sdk-logs'
import {
  AggregationTemporality,
  InMemoryMetricExporter,
  MeterProvider,
  PeriodicExportingMetricReader,
} from '@opentelemetry/sdk-metrics'
import { BasicTracerProvider, InMemorySpanExporter, SimpleSpanProcessor } from '@opentelemetry/sdk-trace-base'
import { EventEmitter } from 'node:events'
import { setTimeout as delay } from 'node:timers/promises'
import {
  HTTP_DURATION_BUCKETS_SECONDS,
  STAGE_DURATION_BUCKETS_MS,
  startTimedOperation,
  WithInstrumentation,
  withRequestInstrumentation,
  withResponseInstrumentation,
} from './common/decorators/otel.decorator'
import { otelSdk } from './tracing'
import { captureRequestExecMode, markExecReplay } from './common/utils/http-telemetry.util'
import { captureNodeRequestTiming, captureRequestTiming } from './common/utils/request-timing.util'

class RequestController {
  @WithInstrumentation('box.create_http')
  async create(req: any, res: any) {
    const status = typeof req.query?.status === 'string' ? Number(req.query.status) : 201
    return res.status(status).json({ created: true, checkpoint: req.body?.checkpoint_id ?? null })
  }

  async exec(req: any, res: any) {
    const mode = captureRequestExecMode(req) ?? 'unknown'
    return withResponseInstrumentation(
      'box.exec.http',
      res,
      async () => {
        await delay(5)
        res.status(mode === 'sync' ? 200 : 201).json({ execution_id: 'exec-1' })
      },
      { 'boxlite.exec.mode': mode },
    )
  }
}

const configuration = (otelSdk as any)._configuration ?? {}
const instrumentations = (otelSdk as any)._instrumentations ?? []
const configuredPropagator = configuration.textMapPropagator as TextMapPropagator | undefined
const spanExporter = new InMemorySpanExporter()
const tracerProvider = new BasicTracerProvider({
  spanProcessors: [new SimpleSpanProcessor(spanExporter)],
  ...(configuration.sampler ? { sampler: configuration.sampler } : {}),
})
const metricExporter = new InMemoryMetricExporter(AggregationTemporality.DELTA)
const metricReader = new PeriodicExportingMetricReader({ exporter: metricExporter, exportIntervalMillis: 600_000 })
const meterProvider = new MeterProvider({ readers: [metricReader] })
const logExporter = new InMemoryLogRecordExporter()
const loggerProvider = new LoggerProvider({ processors: [new SimpleLogRecordProcessor(logExporter)] })

function completionLogs() {
  return logExporter.getFinishedLogRecords().filter((record) => record.body === 'http.request.completed')
}

function finishedSpans() {
  return spanExporter.getFinishedSpans()
}

function serverSpans() {
  return finishedSpans().filter((span) => span.kind === SpanKind.SERVER)
}

function expectRequestDescendant(child: any, root: any) {
  expect(child?.spanContext().traceId).toBe(root.spanContext().traceId)
  const spansById = new Map(finishedSpans().map((span) => [span.spanContext().spanId, span]))
  let parentId = child?.parentSpanContext?.spanId
  while (parentId && parentId !== root.spanContext().spanId) {
    parentId = spansById.get(parentId)?.parentSpanContext?.spanId
  }
  expect(parentId).toBe(root.spanContext().spanId)
}

async function histogramMetrics(name: string): Promise<any[]> {
  await metricReader.forceFlush()
  return metricExporter
    .getMetrics()
    .flatMap((resource) => resource.scopeMetrics)
    .flatMap((scope) => scope.metrics)
    .filter((metric) => metric.descriptor.name === name)
}

describe('API request telemetry', () => {
  let server: any
  let port: number
  let http: typeof import('node:http')
  let markSlowStarted: (() => void) | undefined
  let releaseSlow: (() => void) | undefined
  let slowClosed: Promise<void> | undefined

  beforeAll(async () => {
    context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable())
    trace.setGlobalTracerProvider(tracerProvider)
    metrics.setGlobalMeterProvider(meterProvider)
    logs.setGlobalLoggerProvider(loggerProvider)
    if (configuredPropagator) propagation.setGlobalPropagator(configuredPropagator)
    registerInstrumentations({ instrumentations })

    http = require('node:http')
    const express = require('express')
    const app = express()
    const controller = new RequestController()
    app.use(captureRequestTiming)
    app.use(withRequestInstrumentation)
    app.use(express.json())
    app.use((req: any, _res: any, next: () => void) => {
      const authentication = startTimedOperation('auth.api_key_validate')
      context.with(authentication.ctx, () => {
        next()
        authentication.finish()
      })
    })
    app.post('/api/v1/boxes', controller.create)
    app.post('/api/v1/:prefix/boxes', controller.create)
    app.post('/api/v1/boxes/:boxId/start', async (_req: any, res: any) => {
      if (markSlowStarted) {
        slowClosed = new Promise<void>((resolve) => res.once('close', resolve))
        markSlowStarted()
        await new Promise<void>((resolve) => (releaseSlow = resolve))
        if (!res.destroyed) res.status(201).json({ started: true })
        return
      }
      res.status(201).json({ started: true })
    })
    app.post('/api/v1/boxes/:boxId/stop', (_req: any, res: any) => res.status(201).json({ stopped: true }))
    app.delete('/api/v1/boxes/:boxId', (_req: any, res: any) => res.status(204).end())
    app.post('/api/v1/boxes/:boxId/exec', controller.exec)
    app.post('/api/v1/:prefix/boxes/:boxId/exec', controller.exec)
    app.post('/api/preview/:boxId/ensure-ready', (_req: any, res: any) => res.status(204).end())
    app.post('/api/v1/metrics', controller.create)
    app.get('/api/v1/error', () => {
      throw new Error('request failed')
    })
    app.get('/api/v1/client-error', (_req: any, res: any) => {
      res.status(404).json({ error: 'not found' })
    })
    app.get('/api/v1/slow', async (_req: any, res: any) => {
      slowClosed = new Promise<void>((resolve) => res.once('close', resolve))
      markSlowStarted?.()
      await new Promise<void>((resolve) => (releaseSlow = resolve))
      if (!res.destroyed) res.json({ ok: true })
    })
    app.use((err: any, _req: any, res: any, next: (error?: unknown) => void) => {
      if (err && err.type === 'entity.parse.failed') {
        res.status(400).json({ error: 'invalid json' })
        return
      }
      next(err)
    })
    server = http.createServer(app)
    captureNodeRequestTiming(server)
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    port = server.address().port
  })

  beforeEach(async () => {
    await metricReader.forceFlush()
    spanExporter.reset()
    metricExporter.reset()
    logExporter.reset()
    markSlowStarted = undefined
    releaseSlow = undefined
    slowClosed = undefined
  })

  afterAll(async () => {
    await new Promise<void>((resolve) => server.close(() => resolve()))
    for (const instrumentation of instrumentations) instrumentation.disable()
    await loggerProvider.shutdown()
    await meterProvider.shutdown()
    await tracerProvider.shutdown()
    logs.disable()
    metrics.disable()
    trace.disable()
    propagation.disable()
    context.disable()
  })

  function request(path: string, headers: Record<string, string> = {}, method = 'POST', body?: string) {
    return new Promise<void>((resolve, reject) => {
      const req = http.request({ host: '127.0.0.1', port, path, method, headers }, (res) => {
        res.resume()
        res.once('end', resolve)
      })
      req.once('error', reject)
      if (body !== undefined) req.write(body)
      req.end()
    })
  }

  it('joins a Cloud Trace client header to the complete server request and its children', async () => {
    const traceId = '4bf92f3577b34da6a3ce929d0e0e4736'
    const spanId = '00f067aa0ba902b7'
    await request('/api/v1/boxes', {
      'x-cloud-trace-context': `${traceId}/${BigInt(`0x${spanId}`).toString()};o=1`,
    })

    const roots = serverSpans()
    expect(roots).toHaveLength(1)
    expect(roots[0].spanContext().traceId).toBe(traceId)
    expect(roots[0].parentSpanContext).toMatchObject({ traceId, spanId })
    expect(roots[0].attributes).toMatchObject({
      'http.request.method': 'POST',
      'http.response.status_code': 201,
      'http.route': '/api/v1/boxes',
    })
    for (const name of ['auth.api_key_validate', 'box.create_http']) {
      const child = finishedSpans().find((span) => span.name === name)
      expectRequestDescendant(child, roots[0])
    }
  })

  it.each([';o=0', ''])('exports the complete request tree for an unsampled remote parent %s', async (option) => {
    const traceId = '4bf92f3577b34da6a3ce929d0e0e4736'
    await request('/api/v1/boxes', {
      'x-cloud-trace-context': `${traceId}/67905974051840${option}`,
    })

    const roots = serverSpans()
    expect(roots).toHaveLength(1)
    expect(roots[0].spanContext().traceId).toBe(traceId)
    expect(roots[0].parentSpanContext?.traceFlags).toBe(TraceFlags.NONE)
    expect(finishedSpans().filter((span) => span.name === 'box.create_http')).toHaveLength(1)
    expectRequestDescendant(
      finishedSpans().find((span) => span.name === 'auth.api_key_validate'),
      roots[0],
    )
  })

  it('keeps W3C trace context ahead of Cloud Trace when both are present', () => {
    if (!configuredPropagator) throw new Error('request propagator is not configured')
    const w3cTraceId = '4bf92f3577b34da6a3ce929d0e0e4736'
    const carrier = {
      'x-cloud-trace-context': '105445aa7843bc8bf206b12000100000/1;o=1',
      traceparent: `00-${w3cTraceId}-00f067aa0ba902b7-01`,
    }

    const extracted = configuredPropagator.extract(context.active(), carrier, {
      keys: (value) => Object.keys(value),
      get: (value, key) => value[key],
    })

    expect(trace.getSpan(extracted)?.spanContext().traceId).toBe(w3cTraceId)
  })

  it.each([
    'not-a-trace',
    '00000000000000000000000000000000/1;o=1',
    '4BF92F3577B34DA6A3CE929D0E0E4736/1;o=1',
    '4bf92f3577b34da6a3ce929d0e0e4736/0;o=1',
    '4bf92f3577b34da6a3ce929d0e0e4736/18446744073709551616;o=1',
  ])('ignores malformed Cloud Trace context %s', (header) => {
    if (!configuredPropagator) throw new Error('request propagator is not configured')
    const extracted = configuredPropagator.extract(
      context.active(),
      { 'x-cloud-trace-context': header },
      {
        keys: () => ['x-cloud-trace-context'],
        get: () => header,
      },
    )

    expect(trace.getSpan(extracted)).toBeUndefined()
  })

  it.each([
    ['/api/v1/boxes', 'box.create_http'],
    ['/api/v1/boxes/public-box/exec', 'box.exec.http'],
  ])('exports one business span for %s', async (path, name) => {
    await request(path, { traceparent: '00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01' })

    expect(finishedSpans().filter((span) => span.name === name)).toHaveLength(1)
    expect(serverSpans()).toHaveLength(1)
  })

  it.each(['/api/v1/boxes', '/api/v1/public-box/exec'])(
    'records Node ingress before the route for %s',
    async (path) => {
      await request(path, { traceparent: '00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01' })

      const root = serverSpans()[0]
      const preRoute = finishedSpans().find((span) => span.name === 'http.request_pre_route')
      expect(preRoute).toBeDefined()
      expect(preRoute?.spanContext().traceId).toBe(root.spanContext().traceId)
      expect(preRoute?.kind).toBe(SpanKind.INTERNAL)
      // The pre-route span is a child of the SERVER span, so an unpropagated
      // request emits one trace, not two unrelated traceIds.
      expect(preRoute?.parentSpanContext?.spanId).toBe(root.spanContext().spanId)
      expect(root.startTime[0]).toBeLessThanOrEqual(preRoute!.startTime[0])
      expect(root.attributes['http.request.pre_route.duration_ms']).toEqual(expect.any(Number))
    },
  )

  it('records pre-route duration with low-cardinality request attributes', async () => {
    await request('/api/v1/metrics', { traceparent: '00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01' })

    const metrics = await histogramMetrics('http.server.pre_route.duration')
    const points = metrics
      .flatMap((metric) => metric.dataPoints)
      .filter((point) => point.attributes['http.route'] === '/api/v1/metrics')
    expect(points).toHaveLength(1)
    expect(points[0].attributes).toMatchObject({
      'http.request.method': 'POST',
      'http.response.status_code': 201,
      'http.route': '/api/v1/metrics',
    })
    expect(points[0].attributes).not.toHaveProperty('box_id')
    expect(points[0].attributes).not.toHaveProperty('execution_id')
  })

  it('records the standard server duration with low-cardinality request attributes', async () => {
    await request('/api/v1/metrics', { traceparent: '00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01' })

    const metrics = await histogramMetrics('http.server.request.duration')
    expect(metrics).toHaveLength(1)
    expect(metrics[0].descriptor.unit).toBe('s')
    const points = metrics
      .flatMap((metric) => metric.dataPoints)
      .filter((point) => point.attributes['http.route'] === '/api/v1/metrics')
    expect(points).toHaveLength(1)
    expect(points[0].attributes).toMatchObject({
      'http.request.method': 'POST',
      'http.response.status_code': 201,
      'http.route': '/api/v1/metrics',
    })
    expect(points[0].attributes).not.toHaveProperty('box_id')
    expect(points[0].attributes).not.toHaveProperty('execution_id')
  })

  it('suppresses the complete Express middleware and request-handler span classes', () => {
    const express = instrumentations.find(
      (instrumentation) => instrumentation.instrumentationName === '@opentelemetry/instrumentation-express',
    )

    expect(express?.getConfig().ignoreLayersType).toEqual(
      expect.arrayContaining([ExpressLayerType.REQUEST_HANDLER, ExpressLayerType.MIDDLEWARE]),
    )
  })

  it('omits framework duplicates but retains the root and business operation', async () => {
    await request('/api/v1/boxes', { traceparent: '00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01' })

    expect(finishedSpans().some((span) => span.name.startsWith('request handler - '))).toBe(false)
    expect(finishedSpans().some((span) => span.name === 'middleware - <anonymous>')).toBe(false)
    expect(finishedSpans().some((span) => span.name.startsWith('RequestController.'))).toBe(false)
    expect(finishedSpans().some((span) => span.name === 'box.create_http')).toBe(true)
    expect(serverSpans()).toHaveLength(1)
  })

  it('closes the root with an error status for a failed request', async () => {
    await request('/api/v1/error', { traceparent: '00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01' }, 'GET')

    expect(serverSpans()).toHaveLength(1)
    expect(serverSpans()[0].status.code).toBe(SpanStatusCode.ERROR)
    expect(serverSpans()[0].attributes['http.response.status_code']).toBe(500)
    expect(serverSpans()[0].attributes['error.type']).toBe('500')
    const points = (await histogramMetrics('http.server.request.duration'))
      .flatMap((metric) => metric.dataPoints)
      .filter((point) => point.attributes['http.route'] === '/api/v1/error')
    expect(points).toHaveLength(1)
    expect(points[0].attributes['error.type']).toBe('500')
  })

  it('leaves HTTP client errors below 500 without a server error status', async () => {
    await request('/api/v1/client-error', {}, 'GET')

    expect(serverSpans()).toHaveLength(1)
    expect(serverSpans()[0].status.code).toBe(SpanStatusCode.UNSET)
    expect(serverSpans()[0].attributes['http.response.status_code']).toBe(404)
    expect(serverSpans()[0].attributes).not.toHaveProperty('error.type')
  })

  it.each([
    ['publish', ['box.event.channel', '{}'], 'state_notification', 'box.event.channel'],
    ['del', ['box:box-1:state-change'], 'state_notification', 'box:box-1:state-change'],
    ['get', ['api-key:validation:secret-hash'], 'cache', 'api-key:validation:secret-hash'],
    ['get', ['typeorm:region:60s:cache-entry'], 'cache', 'typeorm:region:60s:cache-entry'],
    ['eval', ['return 1', '1', 'box:quota:{org-1}:ready'], 'quota', 'box:quota:{org-1}:ready'],
    ['get', ['unclassified:key'], 'other', 'unclassified:key'],
  ])('classifies Redis %s without copying its key', (cmdName, cmdArgs, category, key) => {
    const redis = instrumentations.find(
      (instrumentation) => instrumentation.instrumentationName === '@opentelemetry/instrumentation-ioredis',
    )
    const setAttributes = jest.fn()
    const hook = redis?.getConfig().requestHook
    expect(hook).toBeDefined()

    hook?.({ setAttributes } as any, { cmdName, cmdArgs })

    expect(setAttributes).toHaveBeenCalledWith({ 'db.operation.category': category })
    expect(JSON.stringify(setAttributes.mock.calls)).not.toContain(key)
  })

  it('exports Redis command names without keys or arguments', async () => {
    const redis = instrumentations.find(
      (instrumentation) => instrumentation.instrumentationName === '@opentelemetry/instrumentation-ioredis',
    )
    redis?.setTracerProvider(tracerProvider)
    const root = trace.getTracer('test').startSpan('redis.parent')
    const command = {
      name: 'get',
      args: ['api-key:user:user-1'],
      resolve: jest.fn(),
      reject: jest.fn(),
    }
    const sendCommand = (redis as any)._traceSendCommand(() => undefined, 'test')

    context.with(trace.setSpan(context.active(), root), () => {
      sendCommand.call({ options: { host: 'localhost', port: 6379 } }, command)
      command.resolve('cached')
    })
    root.end()

    const exported = finishedSpans().find((span) => span.name === 'get')
    expect(exported).toBeDefined()
    expect(exported?.attributes['db.statement']).toBe('get')
    expect(JSON.stringify(exported?.attributes)).not.toContain('api-key:user:user-1')
  })

  it('ends the root exactly once when the client disconnects', async () => {
    const started = new Promise<void>((resolve) => (markSlowStarted = resolve))
    const req = http.request({
      host: '127.0.0.1',
      port,
      path: '/api/v1/slow',
      method: 'GET',
      headers: { traceparent: '00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01' },
    })
    const closed = new Promise<void>((resolve) => {
      req.once('error', resolve)
      req.once('close', resolve)
    })
    req.end()
    await started
    req.destroy()
    await closed
    if (!slowClosed || !releaseSlow) throw new Error('slow response did not register its close synchronization')
    await slowClosed
    releaseSlow()

    expect(serverSpans()).toHaveLength(1)
    expect(serverSpans()[0].status.code).toBe(SpanStatusCode.ERROR)
    expect(serverSpans()[0].attributes['error.type']).toBe('client_disconnect')
    expect(serverSpans()[0].attributes).not.toHaveProperty('http.response.status_code')
    expect(serverSpans()[0].endTime[0] * 1e3 + serverSpans()[0].endTime[1] / 1e6).toBeGreaterThanOrEqual(
      serverSpans()[0].startTime[0] * 1e3 + serverSpans()[0].startTime[1] / 1e6,
    )
    expect(completionLogs()).toHaveLength(0)
  })

  it('preserves the HTTP boundaries through 10 s and extends request and stage histograms to 300 s', async () => {
    await request('/api/v1/boxes/public-box/exec', { 'content-type': 'application/json' }, 'POST', '{"sync":true}')

    const requestMetric = (await histogramMetrics('http.server.request.duration'))[0]
    expect(requestMetric.descriptor.advice?.explicitBucketBoundaries).toEqual(HTTP_DURATION_BUCKETS_SECONDS)
    expect(requestMetric.dataPoints[0].value.buckets.boundaries).toEqual([
      0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1, 2.5, 5, 7.5, 10, 30, 60, 120, 300,
    ])

    for (const stageName of ['box_exec_http_duration', 'auth_api_key_validate_duration']) {
      const stageMetric = (await histogramMetrics(stageName))[0]
      expect(stageMetric.descriptor.advice?.explicitBucketBoundaries).toEqual(STAGE_DURATION_BUCKETS_MS)
      expect(stageMetric.dataPoints[0].value.buckets.boundaries).toEqual(
        requestMetric.dataPoints[0].value.buckets.boundaries.map((seconds: number) => seconds * 1000),
      )
    }

    await request('/api/v1/boxes', { 'content-type': 'application/json' }, 'POST', '{"checkpoint_id":"ckpt-1"}')
    const createStageMetric = (await histogramMetrics('box_create_http_duration'))[0]
    expect(createStageMetric.descriptor.advice?.explicitBucketBoundaries).toEqual(STAGE_DURATION_BUCKETS_MS)
  })

  it('emits dual-track duration and TraceId-linked completion logs only for the target operations', async () => {
    const traceId = '4bf92f3577b34da6a3ce929d0e0e4736'
    await request(
      '/api/v1/org-1/boxes',
      {
        'content-type': 'application/json',
        'x-request-id': 'req-create-1',
        traceparent: `00-${traceId}-00f067aa0ba902b7-01`,
      },
      'POST',
      JSON.stringify({ checkpoint_id: 'ckpt-1' }),
    )
    await request('/api/v1/metrics')

    const points = (await histogramMetrics('http.server.request.duration')).flatMap((metric) => metric.dataPoints)
    const createPoint = points.find((point) => point.attributes['http.operation'] === 'box.create')
    const metricsPoint = points.find((point) => point.attributes['http.route'] === '/api/v1/metrics')
    expect(createPoint).toBeDefined()
    expect(createPoint.attributes).toMatchObject({
      'http.operation': 'box.create',
      'http.route': '/api/v1/boxes',
      'http.response.status_code': 201,
    })
    expect(metricsPoint).toBeDefined()
    expect(metricsPoint.attributes).not.toHaveProperty('http.operation')

    const logsRecorded = completionLogs()
    expect(logsRecorded).toHaveLength(1)
    const root = serverSpans().find((span) => span.attributes['http.operation'] === 'box.create')
    expect(logsRecorded[0].spanContext).toMatchObject({
      traceId,
      spanId: root?.spanContext().spanId,
    })
    expect(logsRecorded[0].attributes).toMatchObject({
      'http.operation': 'box.create',
      'http.route': '/api/v1/boxes',
      'http.request.method': 'POST',
      'http.response.status_code': 201,
      outcome: 'success',
      request_id: 'req-create-1',
    })
    expect((logsRecorded[0].attributes.duration_ms as number) / 1000).toBeCloseTo(createPoint.value.sum, 9)
  })

  function responseWithSentHeaders() {
    return Object.assign(new EventEmitter(), {
      statusCode: 200,
      headersSent: true,
      writableFinished: false,
      destroyed: false,
      closed: false,
    })
  }

  it('separates replayed and dispatched exec requests in logs and histograms', async () => {
    for (const replayed of [false, true]) {
      const req = { method: 'POST', headers: {}, url: '/api/v1/boxes/b1/exec', body: { sync: true } }
      const res = responseWithSentHeaders()
      withRequestInstrumentation(req, res, () => {
        captureRequestExecMode(req)
        if (replayed) markExecReplay(req)
        res.writableFinished = true
        res.emit('finish')
      })
    }
    const expected = [false, true].map((replayed) => ({
      'boxlite.exec.mode': 'sync',
      'boxlite.exec.replayed': replayed,
    }))
    expect(completionLogs().map((log) => log.attributes)).toMatchObject(expected)
    const points = (await histogramMetrics('http.server.request.duration')).flatMap((metric) => metric.dataPoints)
    expect(points.map((point) => point.attributes)).toEqual(
      expect.arrayContaining(expected.map((attrs) => expect.objectContaining(attrs))),
    )
  })

  it('assigns distinct event IDs even when callers reuse or omit the request ID', async () => {
    for (const id of ['same', 'same', undefined, undefined]) {
      await request('/api/v1/boxes', id ? { 'x-request-id': id } : {})
    }
    const ids = completionLogs().map((record) => record.attributes.event_id)
    expect(new Set(ids).size).toBe(4)
    expect(ids).not.toContain(undefined)
  })

  it('records an ordinary GET to the attach path as HTTP 404 only', async () => {
    await request('/api/v1/boxes/b1/executions/e1/attach', {}, 'GET')
    const points = (await histogramMetrics('http.server.request.duration')).flatMap((metric) => metric.dataPoints)
    expect(points.some((point) => point.attributes['http.response.status_code'] === 404)).toBe(true)
    expect(points.some((point) => point.attributes['http.operation'] === 'box.attach')).toBe(false)
    expect(completionLogs()).toHaveLength(0)
  })

  it.each([
    [true, 'server_error'],
    [false, 'client_disconnect'],
  ] as const)('preserves sent headers once on premature close (write error=%s)', async (writeError, outcome) => {
    const res = responseWithSentHeaders()
    withRequestInstrumentation({ method: 'POST', headers: {}, url: '/api/v1/boxes/b1/exec' }, res, () => {
      if (writeError) res.emit('error', new Error('write failed'))
      res.emit('close')
    })
    expect(completionLogs().map((log) => log.attributes)).toMatchObject([{ 'http.response.status_code': 200, outcome }])
    const points = (await histogramMetrics('http.server.request.duration')).flatMap((metric) => metric.dataPoints)
    expect(points).toMatchObject([{ attributes: { 'http.response.status_code': 200 }, value: { count: 1 } }])
  })

  it('falls back to canonical route and unknown exec mode on pre-routing malformed JSON 400', async () => {
    await request(
      '/api/v1/org-secret/boxes/box-secret/exec',
      { 'content-type': 'application/json' },
      'POST',
      '{"sync":',
    )

    const points = (await histogramMetrics('http.server.request.duration')).flatMap((metric) => metric.dataPoints)
    expect(points).toHaveLength(1)
    expect(points[0].attributes).toMatchObject({
      'http.operation': 'box.exec',
      'http.route': '/api/v1/boxes/:boxId/exec',
      'http.response.status_code': 400,
      'boxlite.exec.mode': 'unknown',
    })
    expect(JSON.stringify(points[0].attributes)).not.toContain('secret')

    const records = completionLogs()
    expect(records).toHaveLength(1)
    expect(records[0].attributes).toMatchObject({
      'http.operation': 'box.exec',
      'http.route': '/api/v1/boxes/:boxId/exec',
      'http.response.status_code': 400,
      'boxlite.exec.mode': 'unknown',
      outcome: 'client_error',
    })
    expect(JSON.stringify(records[0].attributes)).not.toContain('secret')
  })

  it('classifies accepted, timeout, and target-route client disconnect outcomes in completion logs', async () => {
    await request('/api/v1/boxes?status=202')
    await request('/api/v1/boxes?status=408')
    await request('/api/v1/boxes/box-1/stop')
    await request('/api/v1/boxes/box-1', {}, 'DELETE')
    await request('/api/preview/box-1/ensure-ready')

    const started = new Promise<void>((resolve) => (markSlowStarted = resolve))
    const req = http.request({
      host: '127.0.0.1',
      port,
      path: '/api/v1/boxes/box-1/start',
      method: 'POST',
    })
    const closed = new Promise<void>((resolve) => {
      req.once('error', resolve)
      req.once('close', resolve)
    })
    req.end()
    await started
    req.destroy()
    await closed
    await slowClosed
    releaseSlow?.()

    expect(completionLogs().at(-1)?.attributes).not.toHaveProperty('http.response.status_code')
    const byOpAndOutcome = completionLogs().map((record) => [
      record.attributes['http.operation'],
      record.attributes.outcome,
    ])
    expect(byOpAndOutcome).toEqual([
      ['box.create', 'accepted'],
      ['box.create', 'timeout'],
      ['box.stop', 'success'],
      ['box.delete', 'success'],
      ['box.resume', 'success'],
      ['box.start', 'client_disconnect'],
    ])
  })
})
