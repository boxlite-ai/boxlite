/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { context, metrics, propagation, SpanKind, SpanStatusCode, trace } from '@opentelemetry/api'
import { logs } from '@opentelemetry/api-logs'
import { W3CTraceContextPropagator } from '@opentelemetry/core'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import { InMemoryLogRecordExporter, LoggerProvider, SimpleLogRecordProcessor } from '@opentelemetry/sdk-logs'
import {
  AggregationTemporality,
  InMemoryMetricExporter,
  MeterProvider,
  PeriodicExportingMetricReader,
} from '@opentelemetry/sdk-metrics'
import { BasicTracerProvider, InMemorySpanExporter, SimpleSpanProcessor } from '@opentelemetry/sdk-trace-base'
import { EventEmitter } from 'node:events'
import { createProxyMiddleware, errorResponsePlugin } from 'http-proxy-middleware'
import { BoxliteProxyController } from './boxlite-proxy.controller'
import { BoxliteWsProxyService } from './boxlite-ws-proxy.service'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { FakeRedis } from '../../test/fake-redis'
import { startTimedOperation } from '../common/decorators/otel.decorator'
import { startRunnerConnectionInstrumentation } from './runner-connection-telemetry'
import { otelSdk } from '../tracing'

jest.mock('http-proxy-middleware', () => ({
  createProxyMiddleware: jest.fn(),
  errorResponsePlugin: jest.fn(),
  fixRequestBody: jest.fn(),
}))
jest.mock('uuid', () => ({ v4: jest.fn(() => 'mock-uuid'), validate: jest.fn(() => true) }))

const metricExporter = new InMemoryMetricExporter(AggregationTemporality.DELTA)
const metricReader = new PeriodicExportingMetricReader({ exporter: metricExporter, exportIntervalMillis: 600_000 })
const meterProvider = new MeterProvider({ readers: [metricReader] })
const spanExporter = new InMemorySpanExporter()
const tracerProvider = new BasicTracerProvider({ spanProcessors: [new SimpleSpanProcessor(spanExporter)] })
const logExporter = new InMemoryLogRecordExporter()
const loggerProvider = new LoggerProvider({ processors: [new SimpleLogRecordProcessor(logExporter)] })

function spans(name: string) {
  return spanExporter.getFinishedSpans().filter((span) => span.name === name)
}

function attachCompletionLogs() {
  return logExporter
    .getFinishedLogRecords()
    .filter(
      (record) => record.body === 'http.request.completed' && record.attributes['http.operation'] === 'box.attach',
    )
}

async function histogramPoints(name: string): Promise<any[]> {
  await metricReader.forceFlush()
  return metricExporter
    .getMetrics()
    .flatMap((resource) => resource.scopeMetrics)
    .flatMap((scope) => scope.metrics)
    .filter((metric) => metric.descriptor.name === name)
    .flatMap((metric): any[] => metric.dataPoints as any[])
}

function proxyRequest() {
  return Object.assign(new EventEmitter(), { setHeader: jest.fn(), destroy: jest.fn(), reusedSocket: false })
}

function socket() {
  const s = Object.assign(new EventEmitter(), {
    writableFinished: false,
    destroyed: false,
    write: jest.fn(),
    end: jest.fn((chunkOrCb?: unknown, cb?: () => void) => {
      const callback = typeof chunkOrCb === 'function' ? (chunkOrCb as () => void) : cb
      if (!s.destroyed) {
        s.writableFinished = true
        s.emit('finish')
      }
      callback?.()
    }),
    destroy: jest.fn(() => {
      s.destroyed = true
    }),
  })
  return s
}

describe('runner proxy telemetry', () => {
  beforeAll(() => {
    context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable())
    metrics.setGlobalMeterProvider(meterProvider)
    trace.setGlobalTracerProvider(tracerProvider)
    logs.setGlobalLoggerProvider(loggerProvider)
    propagation.setGlobalPropagator(
      (otelSdk as any)._configuration?.textMapPropagator ?? new W3CTraceContextPropagator(),
    )
  })
  beforeEach(() => {
    metricExporter.reset()
    spanExporter.reset()
    logExporter.reset()
    jest.clearAllMocks()
  })
  afterAll(async () => {
    await loggerProvider.shutdown()
    await meterProvider.shutdown()
    await tracerProvider.shutdown()
    logs.disable()
    metrics.disable()
    trace.disable()
    propagation.disable()
    context.disable()
  })

  async function httpHarness({ deferMiddleware = false, disconnectBeforeLookup = false, deferLookup = false } = {}) {
    let releaseMiddleware!: () => void
    if (deferMiddleware) {
      jest
        .mocked(createProxyMiddleware)
        .mockReturnValue(jest.fn(() => new Promise<void>((resolve) => (releaseMiddleware = resolve))) as never)
    } else {
      jest.mocked(createProxyMiddleware).mockReturnValue(jest.fn() as never)
    }
    const box = {
      id: 'box-uuid',
      organizationId: 'org-1',
      runnerId: 'runner-1',
      autoResume: false,
      autoStop: 0,
      state: 'started',
      desiredState: 'started',
    }
    let releaseBox!: (value: typeof box) => void
    let rejectBox!: (error: unknown) => void
    // Construct the pending lookup up front so releaseBox exists regardless of
    // how many await boundaries precede the findOneByIdOrName call.
    const pendingLookup =
      disconnectBeforeLookup || deferLookup
        ? new Promise<typeof box>((resolve, reject) => {
            releaseBox = resolve
            rejectBox = reject
          })
        : undefined
    const boxService = {
      findStartedExecAdmissionById: jest.fn().mockResolvedValue(null),
      findOneByIdOrName:
        disconnectBeforeLookup || deferLookup ? jest.fn(() => pendingLookup) : jest.fn().mockResolvedValue(box),
      updateLastActivityAt: jest.fn().mockResolvedValue(undefined),
    }
    const controller = new BoxliteProxyController(
      boxService as any,
      { findOne: jest.fn().mockResolvedValue({ apiUrl: 'http://runner.local', apiKey: 'runner-key' }) } as any,
      { ensureReady: jest.fn() } as any,
      {} as any,
      { forTarget: () => ({}), forTransfer: () => ({}) } as never,
      { assertOrganizationIsNotSuspended: () => undefined } as never,
    )
    const req = {
      method: 'POST',
      url: '/exec',
      user: { userId: 'user-1', role: 'user', email: 'user@boxlite.dev', apiKey: {}, organizationId: 'org-1' },
      get: () => undefined,
    }
    const res = Object.assign(new EventEmitter(), {
      statusCode: 201,
      writableFinished: false,
      destroyed: false,
      closed: false,
    })
    const completion = controller.proxyExec(
      { organizationId: 'org-1', organization: { id: 'org-1', suspended: false } } as any,
      'public-box',
      req as any,
      res as any,
      jest.fn(),
    )
    if (disconnectBeforeLookup) {
      res.destroyed = true
      res.emit('close')
      releaseBox(box)
    }
    if (deferMiddleware || deferLookup) await new Promise(setImmediate)
    else await completion
    return {
      options: jest.mocked(createProxyMiddleware).mock.calls[0]?.[0],
      req,
      res,
      completion,
      releaseMiddleware,
      releaseLookup: () => releaseBox(box),
      rejectLookup: (error: unknown) => rejectBox(error),
    }
  }

  it('preserves default proxy error responses while recording failures', async () => {
    const { options } = await httpHarness()

    expect(options.plugins).toEqual([errorResponsePlugin])
  })

  it('measures upstream TTFB and the complete response while propagating traceparent', async () => {
    const { options, req, res } = await httpHarness()
    const upstreamReq = proxyRequest()
    options.on!.proxyReq!(upstreamReq as any, req as any, res as any, {} as any)
    upstreamReq.reusedSocket = true
    upstreamReq.emit('socket', socket())

    const traceparent = upstreamReq.setHeader.mock.calls.find(([name]) => name === 'traceparent')?.[1]
    expect(traceparent).toMatch(/^00-[0-9a-f]{32}-[0-9a-f]{16}-01$/)
    expect(spans('box.runner_proxy_ttfb')).toHaveLength(0)

    const upstreamRes = Object.assign(new EventEmitter(), { statusCode: 201, readableEnded: false })
    options.on!.proxyRes!(upstreamRes as any, req as any, res as any)
    upstreamRes.emit('data', Buffer.from('{"execution_id":'))
    upstreamRes.emit('data', Buffer.from('"exec-1"}'))
    expect(spans('box.runner_proxy_ttfb')).toHaveLength(1)
    expect(spans('box.runner_proxy_upstream')).toHaveLength(0)

    upstreamRes.readableEnded = true
    upstreamRes.emit('end')
    upstreamRes.emit('close')

    expect(spans('box.runner_proxy_connect')).toHaveLength(1)
    expect(spans('box.runner_proxy_connect')[0].attributes).toMatchObject({
      'runner.connect_stage': 'reuse',
      'runner.reused_socket': true,
    })
    expect(spans('box.runner_proxy_upstream')).toHaveLength(1)
    expect(spans('box.runner_proxy_upstream')[0].attributes.box_id).toBe('box-uuid')
    expect(spans('box.runner_proxy_upstream')[0].attributes['http.status_code']).toBe(201)
    expect(traceparent).toContain(spans('box.runner_proxy_upstream')[0].spanContext().traceId)
    const points = await histogramPoints('box_runner_proxy_upstream_duration')
    expect(points).toHaveLength(1)
    expect(points[0].attributes).toMatchObject({ status: 'success' })
    expect(points[0].attributes).not.toHaveProperty('box_id')
    expect(points[0].attributes).not.toHaveProperty('execution_id')
    expect(await histogramPoints('box_runner_proxy_ttfb_duration')).toHaveLength(1)
    expect(spans('box.exec.http')).toHaveLength(0)
  })

  it('separates a new TCP connection from runner response time', async () => {
    const { options, req, res } = await httpHarness()
    const upstreamReq = proxyRequest()
    options.on!.proxyReq!(upstreamReq as any, req as any, res as any, {} as any)
    const upstreamSocket = Object.assign(new EventEmitter(), { connecting: true })
    upstreamReq.emit('socket', upstreamSocket)
    upstreamSocket.emit('lookup', null, '127.0.0.1', 4, 'runner.local')

    expect(spans('box.runner_proxy_connect')).toHaveLength(0)
    upstreamSocket.emit('connect')

    expect(spans('box.runner_proxy_connect')).toHaveLength(1)
    expect(spans('box.runner_proxy_connect')[0].attributes).toMatchObject({
      'runner.connect_stage': 'tcp',
      'runner.reused_socket': false,
    })
    expect(spans('box.runner_proxy_connect')[0].attributes['runner.agent_wait_duration_ms']).toEqual(expect.any(Number))
    expect(spans('box.runner_proxy_connect')[0].attributes['runner.dns_duration_ms']).toEqual(expect.any(Number))
    expect(spans('box.runner_proxy_connect')[0].attributes['runner.tcp_duration_ms']).toEqual(expect.any(Number))
    expect(upstreamSocket.listenerCount('connect')).toBe(0)
    expect(spans('box.runner_proxy_ttfb')).toHaveLength(0)
  })

  it('finishes immediately for a reused socket already assigned to the request', () => {
    const request = Object.assign(proxyRequest(), { socket: socket(), reusedSocket: true })

    startRunnerConnectionInstrumentation('box.preallocated_connect', request as any, 'http')

    expect(spans('box.preallocated_connect')).toHaveLength(1)
    expect(spans('box.preallocated_connect')[0].attributes).toMatchObject({
      'runner.connect_stage': 'reuse',
      'runner.reused_socket': true,
    })
    expect(request.listenerCount('socket')).toBe(0)
  })

  it('measures direct IP connections without inventing a DNS phase', () => {
    const request = proxyRequest()
    const upstreamSocket = socket()
    startRunnerConnectionInstrumentation('box.ip_connect', request as any, 'http')
    request.emit('socket', upstreamSocket)

    upstreamSocket.emit('connect')

    expect(spans('box.ip_connect')).toHaveLength(1)
    expect(spans('box.ip_connect')[0].attributes['runner.tcp_duration_ms']).toEqual(expect.any(Number))
    expect(spans('box.ip_connect')[0].attributes).not.toHaveProperty('runner.dns_duration_ms')
  })

  it('ends connection telemetry on DNS failure and removes socket listeners', () => {
    const request = proxyRequest()
    const upstreamSocket = socket()
    const operation = startRunnerConnectionInstrumentation('box.dns_failure', request as any, 'http')
    request.emit('socket', upstreamSocket)

    upstreamSocket.emit('lookup', new Error('DNS lookup failed'))
    operation.finish()

    expect(spans('box.dns_failure')).toHaveLength(1)
    expect(spans('box.dns_failure')[0].status.code).toBe(SpanStatusCode.ERROR)
    expect(upstreamSocket.listenerCount('lookup')).toBe(0)
    expect(upstreamSocket.listenerCount('connect')).toBe(0)
    expect(request.listenerCount('error')).toBe(0)
  })

  it('separates TCP from TLS establishment for HTTPS connections', () => {
    const request = proxyRequest()
    const upstreamSocket = socket()
    startRunnerConnectionInstrumentation('box.tls_connect', request as any, 'https')
    request.emit('socket', upstreamSocket)
    upstreamSocket.emit('lookup', null, '127.0.0.1', 4, 'runner.local')
    upstreamSocket.emit('connect')

    expect(spans('box.tls_connect')).toHaveLength(0)
    upstreamSocket.emit('secureConnect')

    expect(spans('box.tls_connect')).toHaveLength(1)
    expect(spans('box.tls_connect')[0].attributes).toMatchObject({
      'runner.connect_stage': 'tls',
      'runner.reused_socket': false,
    })
    expect(spans('box.tls_connect')[0].attributes['runner.tls_duration_ms']).toEqual(expect.any(Number))
    expect(spans('box.tls_connect')[0].attributes['runner.tcp_duration_ms']).toEqual(expect.any(Number))
    expect(upstreamSocket.listenerCount('secureConnect')).toBe(0)
  })

  it.each([
    ['error', 'connection reset'],
    ['timeout', 'socket timeout'],
  ])('records an upstream %s once across terminal callbacks', async (status, message) => {
    const { options, req, res } = await httpHarness()
    const upstreamReq = proxyRequest()
    const closeListeners = res.listenerCount('close')
    options.on!.proxyReq!(upstreamReq as any, req as any, res as any, {} as any)
    const error = Object.assign(new Error(message), { code: status === 'timeout' ? 'ETIMEDOUT' : 'ECONNRESET' })
    if (status === 'timeout') upstreamReq.emit('timeout')
    upstreamReq.emit('error', error)
    options.on!.error!(error, req as any, res as any)
    options.on!.error!(error, req as any, res as any)

    expect(res.listenerCount('close')).toBe(closeListeners)
    expect(spans('box.runner_proxy_upstream')).toHaveLength(1)
    expect(spans('box.runner_proxy_upstream')[0].status.code).toBe(SpanStatusCode.ERROR)
    expect(spans('box.runner_proxy_connect')).toHaveLength(1)
    expect(spans('box.runner_proxy_connect')[0].attributes['runner.reused_socket']).toBeUndefined()
    const points = (await histogramPoints('box_runner_proxy_upstream_duration')).filter(
      (point) => point.attributes.status === status,
    )
    expect(points).toHaveLength(1)
    expect(points[0].attributes.status).toBe(status)
  })

  it.each(['error', 'close'])('records an incomplete upstream response on %s', async (terminalEvent) => {
    const { options, req, res } = await httpHarness()
    const upstreamReq = proxyRequest()
    options.on!.proxyReq!(upstreamReq as any, req as any, res as any, {} as any)
    const upstreamRes = Object.assign(new EventEmitter(), { statusCode: 200, readableEnded: false })
    options.on!.proxyRes!(upstreamRes as any, req as any, res as any)

    if (terminalEvent === 'error') upstreamRes.emit('error', new Error('response stream failed'))
    else upstreamRes.emit('close')
    upstreamRes.readableEnded = true
    upstreamRes.emit('end')

    expect(spans('box.runner_proxy_upstream')).toHaveLength(1)
    expect(spans('box.runner_proxy_upstream')[0].status.code).toBe(SpanStatusCode.ERROR)
    expect(spans('box.runner_proxy_ttfb')[0].status.code).toBe(SpanStatusCode.OK)
    const upstreamPoints = await histogramPoints('box_runner_proxy_upstream_duration')
    expect(upstreamPoints).toHaveLength(1)
    expect(upstreamPoints[0].attributes.status).toBe('error')
    const ttfbPoints = await histogramPoints('box_runner_proxy_ttfb_duration')
    expect(ttfbPoints).toHaveLength(1)
    expect(ttfbPoints[0].attributes.status).toBe('success')
  })

  it('finishes upstream and TTFB when the client disconnects before response headers', async () => {
    const { options, req, res } = await httpHarness()
    const upstreamReq = proxyRequest()
    options.on!.proxyReq!(upstreamReq as any, req as any, res as any, {} as any)
    upstreamReq.reusedSocket = true
    upstreamReq.emit('socket', socket())

    res.emit('close')

    for (const name of ['box.runner_proxy_upstream', 'box.runner_proxy_ttfb']) {
      expect(spans(name)).toHaveLength(1)
      expect(spans(name)[0].status.code).toBe(SpanStatusCode.ERROR)
      const metricName = name.endsWith('upstream')
        ? 'box_runner_proxy_upstream_duration'
        : 'box_runner_proxy_ttfb_duration'
      expect(await histogramPoints(metricName)).toHaveLength(1)
    }
    options.on!.error!(new Error('late proxy error'), req as any, res as any)
    expect(spans('box.runner_proxy_upstream')).toHaveLength(1)
    expect(spans('box.runner_proxy_ttfb')).toHaveLength(1)
    expect(res.listenerCount('close')).toBe(0)
  })

  it('keeps proxy setup open while box lookup is pending', async () => {
    const { completion, releaseLookup } = await httpHarness({ deferLookup: true })

    expect(spans('box.runner_proxy_setup')).toHaveLength(0)
    releaseLookup()
    await completion
    expect(spans('box.runner_proxy_setup')).toHaveLength(1)
    expect(spans('box.runner_proxy_setup')[0].status.code).toBe(SpanStatusCode.OK)
  })

  it('records proxy setup as an error when box lookup rejects', async () => {
    const { completion, rejectLookup } = await httpHarness({ deferLookup: true })

    rejectLookup(new Error('lookup failed'))

    await expect(completion).rejects.toThrow('lookup failed')
    expect(spans('box.runner_proxy_setup')).toHaveLength(1)
    expect(spans('box.runner_proxy_setup')[0].status.code).toBe(SpanStatusCode.ERROR)
  })

  it('finishes proxy setup before the middleware response completes', async () => {
    const { options, req, res, completion, releaseMiddleware } = await httpHarness({ deferMiddleware: true })

    expect(spans('box.runner_proxy_setup')).toHaveLength(1)
    const upstreamReq = proxyRequest()
    options.on!.proxyReq!(upstreamReq as any, req as any, res as any, {} as any)
    const upstreamRes = Object.assign(new EventEmitter(), { statusCode: 201, readableEnded: false })
    options.on!.proxyRes!(upstreamRes as any, req as any, res as any)
    upstreamRes.readableEnded = true
    upstreamRes.emit('end')
    expect(spans('box.runner_proxy_setup')[0].endTime[0]).toBeLessThanOrEqual(
      spans('box.runner_proxy_ttfb')[0].endTime[0],
    )
    res.emit('close')
    const parent = spans('box.exec.http')[0]
    expect(spans('box.runner_proxy_upstream')[0].parentSpanContext?.spanId).toBe(parent.spanContext().spanId)
    releaseMiddleware()
    await completion
  })

  it('does not forward when the client disconnected during box lookup', async () => {
    await httpHarness({ disconnectBeforeLookup: true })

    expect(spans('box.runner_proxy_upstream')).toHaveLength(0)
    expect(spans('box.runner_proxy_ttfb')).toHaveLength(0)
    expect(spans('box.runner_proxy_setup')[0].status.code).toBe(SpanStatusCode.ERROR)
  })

  it('does not record success when the client closed before proxyReq', async () => {
    const { options, req, res } = await httpHarness()
    res.destroyed = true
    res.emit('close')
    const upstreamReq = proxyRequest()
    options.on!.proxyReq!(upstreamReq as any, req as any, res as any, {} as any)
    const upstreamRes = Object.assign(new EventEmitter(), { statusCode: 201, readableEnded: false })
    options.on!.proxyRes!(upstreamRes as any, req as any, res as any)
    upstreamRes.readableEnded = true
    upstreamRes.emit('end')

    expect(spans('box.runner_proxy_ttfb')[0].status.code).toBe(SpanStatusCode.ERROR)
    expect(spans('box.runner_proxy_upstream')[0].status.code).toBe(SpanStatusCode.ERROR)
  })

  function wsHarness(authorized = true) {
    jest.mocked(createProxyMiddleware).mockReturnValue({ upgrade: jest.fn() } as never)
    const apiKeyStrategy = {
      findApiKey: jest.fn().mockResolvedValue(
        authorized
          ? {
              organizationId: 'org-1',
              userId: 'user-1',
              expiresAt: null,
              permissions: [OrganizationResourcePermission.WRITE_BOXES],
            }
          : null,
      ),
      findUser: jest.fn().mockResolvedValue({ userId: 'user-1', role: 'user', email: 'dev@acme.test' }),
      findApiKeyByHash: jest.fn(),
    }
    const service = new BoxliteWsProxyService(
      apiKeyStrategy as any,
      { findOne: jest.fn().mockResolvedValue({ organizationId: 'org-1', userId: 'user-1' }) } as any,
      { findOne: jest.fn().mockResolvedValue({ id: 'org-1', suspended: false }) } as any,
      {
        findOneByIdOrName: jest.fn().mockResolvedValue({ id: 'box-uuid', runnerId: 'runner-1', autoResume: false }),
        updateLastActivityAt: jest.fn().mockResolvedValue(undefined),
      } as any,
      { findOne: jest.fn().mockResolvedValue({ apiUrl: 'http://runner.local', apiKey: 'runner-key' }) } as any,
      { ensureReady: jest.fn() } as any,
      undefined,
      {} as any,
      { createLog: jest.fn().mockResolvedValue({ id: 'audit-1' }), updateLog: jest.fn().mockResolvedValue({}) } as any,
      { http: {}, https: {} } as never,
    )
    Object.assign(service, { apiKeyStrategy, redis: new FakeRedis() })
    return { service, options: jest.mocked(createProxyMiddleware).mock.calls[0][0] }
  }

  it('traces the real upgrade, runner handshake and socket lifetime', async () => {
    const { service, options } = wsHarness()
    const clientSocket = socket()
    const req = {
      url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
      headers: { authorization: 'Bearer blk_live_test' },
    }
    await service.upgrade(req as any, clientSocket as any, Buffer.alloc(0))

    expect(spans('box.exec.ws_auth')).toHaveLength(1)
    expect(spans('box.exec.ws_lookup')).toHaveLength(1)
    expect(spans('box.exec.ws')).toHaveLength(0)

    const upstreamReq = proxyRequest()
    options.on!.proxyReqWs!(upstreamReq as any, req as any, clientSocket as any, {} as any, Buffer.alloc(0))
    upstreamReq.reusedSocket = true
    upstreamReq.emit('socket', socket())
    const traceparent = upstreamReq.setHeader.mock.calls.find(([name]) => name === 'traceparent')?.[1]
    expect(traceparent).toMatch(/^00-[0-9a-f]{32}-[0-9a-f]{16}-01$/)
    expect(spans('box.exec.ws_connect')).toHaveLength(1)
    expect(spans('box.exec.ws_connect')[0].attributes).toMatchObject({
      'runner.connect_stage': 'reuse',
      'runner.reused_socket': true,
    })
    expect(spans('box.exec.ws_handshake')).toHaveLength(0)

    const upstreamSocket = socket()
    upstreamReq.emit('upgrade', {}, upstreamSocket, Buffer.alloc(0))
    expect(upstreamReq.listenerCount('upgrade')).toBe(0)
    options.on!.open!(upstreamSocket as any)
    expect(spans('box.exec.ws_handshake')).toHaveLength(1)
    expect(spans('box.exec.ws_handshake')[0].attributes).toMatchObject({
      box_id: 'box-uuid',
      execution_id: 'exec-1',
    })
    expect(traceparent).toContain(spans('box.exec.ws_handshake')[0].spanContext().traceId)

    options.on!.close!({} as any, upstreamSocket as any, Buffer.alloc(0))
    clientSocket.emit('close')
    expect(spans('box.exec.ws')).toHaveLength(1)
    expect(await histogramPoints('box_exec_ws_duration')).toHaveLength(0)
  })

  it('continues the client Cloud Trace context for an upgrade server root', async () => {
    const { service } = wsHarness(false)
    const traceId = '4bf92f3577b34da6a3ce929d0e0e4736'
    const spanId = '00f067aa0ba902b7'
    await service.upgrade(
      {
        url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
        headers: {
          authorization: 'Bearer bad',
          'x-cloud-trace-context': `${traceId}/${BigInt(`0x${spanId}`).toString()};o=1`,
        },
      } as any,
      socket() as any,
      Buffer.alloc(0),
    )

    expect(spans('box.exec.ws')).toHaveLength(1)
    expect(spans('box.exec.ws')[0].kind).toBe(SpanKind.SERVER)
    expect(spans('box.exec.ws')[0].spanContext().traceId).toBe(traceId)
    expect(spans('box.exec.ws')[0].parentSpanContext).toMatchObject({ traceId, spanId })
    expect(spans('box.exec.ws_auth')[0].spanContext().traceId).toBe(traceId)
  })

  it('runs authentication dependencies in the WS auth context', async () => {
    const { service } = wsHarness(false)
    let activeSpanName: string | undefined
    jest.mocked((service as any).apiKeyStrategy.findApiKey).mockImplementation(async () => {
      activeSpanName = (trace.getActiveSpan() as any)?.name
      return null
    })

    await service.upgrade(
      {
        url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
        headers: { authorization: 'Bearer bad' },
      } as any,
      socket() as any,
      Buffer.alloc(0),
    )

    expect(activeSpanName).toBe('box.exec.ws_auth')
  })

  it('finishes authentication and the root span on denial', async () => {
    const { service } = wsHarness(false)
    const clientSocket = socket()
    await service.upgrade(
      {
        url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
        headers: { authorization: 'Bearer bad' },
      } as any,
      clientSocket as any,
      Buffer.alloc(0),
    )

    expect(spans('box.exec.ws_auth')[0].status.code).toBe(SpanStatusCode.ERROR)
    expect(spans('box.exec.ws')).toHaveLength(1)
    expect(spans('box.exec.ws')[0].status.code).toBe(SpanStatusCode.ERROR)
    expect(spans('box.exec.ws')[0].attributes).toMatchObject({ box_id: 'public-box', execution_id: 'exec-1' })
  })

  it('records an idempotency rejection as an unsuccessful upgrade', async () => {
    const { service } = wsHarness()
    const clientSocket = socket()
    await service.upgrade(
      {
        url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
        headers: { authorization: 'Bearer blk_live_test', 'idempotency-key': 'request-1' },
      } as any,
      clientSocket as any,
      Buffer.alloc(0),
    )
    clientSocket.emit('close')

    expect(spans('box.exec.ws')).toHaveLength(1)
    expect(spans('box.exec.ws')[0].status.code).toBe(SpanStatusCode.ERROR)
  })

  it('records an already closed client socket as an unsuccessful upgrade', async () => {
    const { service } = wsHarness()
    const clientSocket = Object.assign(socket(), { destroyed: true })
    await service.upgrade(
      {
        url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
        headers: { authorization: 'Bearer blk_live_test' },
      } as any,
      clientSocket as any,
      Buffer.alloc(0),
    )

    expect(spans('box.exec.ws')).toHaveLength(1)
    expect(spans('box.exec.ws')[0].status.code).toBe(SpanStatusCode.ERROR)
  })

  it('finishes authentication when the client closes as authentication starts', async () => {
    const { service } = wsHarness()
    const clientSocket = socket()
    Object.defineProperty(clientSocket, 'destroyed', {
      get: jest.fn().mockReturnValueOnce(false).mockReturnValueOnce(true),
    })

    await service.upgrade(
      {
        url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
        headers: { authorization: 'Bearer blk_live_test' },
      } as any,
      clientSocket as any,
      Buffer.alloc(0),
    )

    expect((service as any).apiKeyStrategy.findApiKey).not.toHaveBeenCalled()
    expect(spans('box.exec.ws_auth')[0].status.code).toBe(SpanStatusCode.ERROR)
    expect(spans('box.exec.ws')[0].status.code).toBe(SpanStatusCode.ERROR)
  })

  it('finishes lookup when the client closes as lookup starts', async () => {
    const { service } = wsHarness()
    const clientSocket = socket()
    Object.defineProperty(clientSocket, 'destroyed', {
      get: jest
        .fn()
        .mockReturnValueOnce(false)
        .mockReturnValueOnce(false)
        .mockReturnValueOnce(false)
        .mockReturnValue(true),
    })

    await service.upgrade(
      {
        url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
        headers: { authorization: 'Bearer blk_live_test' },
      } as any,
      clientSocket as any,
      Buffer.alloc(0),
    )

    expect((service as any).boxService.findOneByIdOrName).not.toHaveBeenCalled()
    expect(spans('box.exec.ws_lookup')[0].status.code).toBe(SpanStatusCode.ERROR)
    expect(spans('box.exec.ws')[0].status.code).toBe(SpanStatusCode.ERROR)
  })

  it('fails the upgrade when the box no longer exists', async () => {
    const { service } = wsHarness()
    jest.mocked((service as any).boxService.findOneByIdOrName).mockResolvedValue(null)
    const clientSocket = socket()

    await service.upgrade(
      {
        url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
        headers: { authorization: 'Bearer blk_live_test' },
      } as any,
      clientSocket as any,
      Buffer.alloc(0),
    )

    expect(clientSocket.write).toHaveBeenCalledWith(expect.stringContaining('HTTP/1.1 404 Not Found'))
    expect(spans('box.exec.ws_lookup')[0].status.code).toBe(SpanStatusCode.ERROR)
    expect(spans('box.exec.ws')[0].status.code).toBe(SpanStatusCode.ERROR)
  })

  it('fails the upgrade when the runner no longer exists', async () => {
    const { service } = wsHarness()
    jest.mocked((service as any).runnerService.findOne).mockResolvedValue(null)
    const clientSocket = socket()

    await service.upgrade(
      {
        url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
        headers: { authorization: 'Bearer blk_live_test' },
      } as any,
      clientSocket as any,
      Buffer.alloc(0),
    )

    expect(clientSocket.write).toHaveBeenCalledWith(expect.stringContaining('HTTP/1.1 404 Not Found'))
    expect(spans('box.exec.ws_lookup')[0].status.code).toBe(SpanStatusCode.ERROR)
    expect(spans('box.exec.ws')[0].status.code).toBe(SpanStatusCode.ERROR)
  })

  it('records a client disconnect during audit creation as an unsuccessful upgrade', async () => {
    const { service } = wsHarness()
    const clientSocket = socket()
    jest.mocked((service as any).auditService.createLog).mockImplementation(async () => {
      Object.assign(clientSocket, { destroyed: true })
      clientSocket.emit('close')
      return { id: 'audit-1' }
    })
    await service.upgrade(
      {
        url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
        headers: { authorization: 'Bearer blk_live_test' },
      } as any,
      clientSocket as any,
      Buffer.alloc(0),
    )

    expect(spans('box.exec.ws')).toHaveLength(1)
    expect(spans('box.exec.ws')[0].status.code).toBe(SpanStatusCode.ERROR)
  })

  it('finishes authentication when the client closes before it completes', async () => {
    const { service } = wsHarness()
    const clientSocket = socket()
    let release!: (value: null) => void
    jest
      .mocked((service as any).apiKeyStrategy.findApiKey)
      .mockReturnValue(new Promise((resolve) => (release = resolve)))
    const pending = service.upgrade(
      {
        url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
        headers: { authorization: 'Bearer blk_live_test' },
      } as any,
      clientSocket as any,
      Buffer.alloc(0),
    )

    clientSocket.emit('close')
    release(null)
    await pending
    clientSocket.emit('close')

    expect(spans('box.exec.ws_auth')).toHaveLength(1)
    expect(spans('box.exec.ws_auth')[0].status.code).toBe(SpanStatusCode.ERROR)
  })

  it('finishes lookup when the client closes before it completes', async () => {
    const { service } = wsHarness()
    const clientSocket = socket()
    let release!: (value: unknown) => void
    let markStarted!: () => void
    const started = new Promise<void>((resolve) => (markStarted = resolve))
    jest.mocked((service as any).apiKeyStrategy.findApiKey).mockResolvedValue({
      organizationId: 'org-1',
      userId: 'user-1',
      expiresAt: null,
      permissions: [OrganizationResourcePermission.WRITE_BOXES],
    })
    jest.mocked((service as any).boxService.findOneByIdOrName).mockImplementation(() => {
      Object.assign(clientSocket, { destroyed: true })
      clientSocket.emit('close')
      markStarted()
      return new Promise((resolve) => (release = resolve))
    })
    const pending = service.upgrade(
      {
        url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
        headers: { authorization: 'Bearer blk_live_test' },
      } as any,
      clientSocket as any,
      Buffer.alloc(0),
    )

    await started
    release({ id: 'box-uuid', runnerId: 'runner-1', autoResume: false })
    await pending
    clientSocket.emit('close')

    expect(spans('box.exec.ws_lookup')).toHaveLength(1)
    expect(spans('box.exec.ws_lookup')[0].status.code).toBe(SpanStatusCode.ERROR)
  })

  it('closes handshake and root spans on a socket error without open or close events', async () => {
    const { service, options } = wsHarness()
    const clientSocket = socket()
    const req = {
      url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
      headers: { authorization: 'Bearer blk_live_test' },
    }
    await service.upgrade(req as any, clientSocket as any, Buffer.alloc(0))
    options.on!.proxyReqWs!(proxyRequest() as any, req as any, clientSocket as any, {} as any, Buffer.alloc(0))

    clientSocket.emit('error', new Error('client vanished'))
    clientSocket.emit('close')

    expect(spans('box.exec.ws_handshake')).toHaveLength(1)
    expect(spans('box.exec.ws_handshake')[0].status.code).toBe(SpanStatusCode.ERROR)
    expect(spans('box.exec.ws')).toHaveLength(1)
    expect(spans('box.exec.ws')[0].status.code).toBe(SpanStatusCode.ERROR)
  })

  it('marks the root as failed when the runner never completes the upgrade', async () => {
    const { service, options } = wsHarness()
    const clientSocket = socket()
    const req = {
      url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
      headers: { authorization: 'Bearer blk_live_test' },
    }
    await service.upgrade(req as any, clientSocket as any, Buffer.alloc(0))
    options.on!.proxyReqWs!(proxyRequest() as any, req as any, clientSocket as any, {} as any, Buffer.alloc(0))

    clientSocket.emit('close')

    expect(spans('box.exec.ws_handshake')[0].status.code).toBe(SpanStatusCode.ERROR)
    expect(spans('box.exec.ws')[0].status.code).toBe(SpanStatusCode.ERROR)
  })

  it('observes non-101 responses without imposing a telemetry deadline', async () => {
    jest.useFakeTimers()
    try {
      const { service, options } = wsHarness()
      const clientSocket = socket()
      const req = {
        url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
        headers: { authorization: 'Bearer blk_live_test' },
      }
      await service.upgrade(req as any, clientSocket as any, Buffer.alloc(0))
      const upstreamReq = proxyRequest()
      options.on!.proxyReqWs!(upstreamReq as any, req as any, clientSocket as any, {} as any, Buffer.alloc(0))

      await jest.advanceTimersByTimeAsync(10_000)
      expect(upstreamReq.destroy).not.toHaveBeenCalled()
      expect(spans('box.exec.ws_handshake')).toHaveLength(0)
      jest.useRealTimers()
      const errorMetricCount = async () =>
        (await histogramPoints('box_exec_ws_handshake_duration'))
          .filter((point) => point.attributes.status === 'error')
          .reduce((count, point) => count + point.value.count, 0)
      const beforeCount = await errorMetricCount()

      upstreamReq.emit('response', { statusCode: 403 })

      expect(upstreamReq.destroy).not.toHaveBeenCalled()
      expect(upstreamReq.listenerCount('upgrade')).toBe(0)
      expect(upstreamReq.listenerCount('response')).toBe(0)
      expect(spans('box.exec.ws_handshake')[0].status.code).toBe(SpanStatusCode.ERROR)
      expect(spans('box.exec.ws')[0].status.code).toBe(SpanStatusCode.ERROR)
      expect(await errorMetricCount()).toBe(beforeCount + 1)

      options.on!.error!(new Error('late failure'), req as any, {} as any)
      expect(await errorMetricCount()).toBe(beforeCount + 1)
    } finally {
      jest.useRealTimers()
    }
  })

  it('uses a monotonic clock for timed operation durations', async () => {
    let wallClock = 5_000
    const dateNow = jest.spyOn(Date, 'now').mockImplementation(() => wallClock)
    try {
      const operation = startTimedOperation('box.monotonic_test')
      wallClock = 4_000
      operation.finish()
    } finally {
      dateNow.mockRestore()
    }

    const points = await histogramPoints('box_monotonic_test_duration')
    expect(points).toHaveLength(1)
    expect(points[0].value.sum).toBeGreaterThanOrEqual(0)
  })

  it('truncates attach request duration and completion log at 101 while keeping box.exec.ws open until close', async () => {
    const { service, options } = wsHarness()
    const clientSocket = socket()
    const req = {
      url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
      headers: { authorization: 'Bearer blk_live_test', 'x-request-id': 'req-attach-101' },
    }
    await service.upgrade(req as any, clientSocket as any, Buffer.alloc(0))

    const upstreamReq = proxyRequest()
    options.on!.proxyReqWs!(upstreamReq as any, req as any, clientSocket as any, {} as any, Buffer.alloc(0))
    const upstreamSocket = socket()
    upstreamReq.emit('upgrade', {}, upstreamSocket, Buffer.alloc(0))
    options.on!.open!(upstreamSocket as any)

    expect(spans('box.exec.ws')).toHaveLength(0)
    const pointsAt101 = (await histogramPoints('http.server.request.duration')).filter(
      (point) => point.attributes['http.operation'] === 'box.attach',
    )
    expect(pointsAt101).toHaveLength(1)
    expect(pointsAt101[0].attributes).toMatchObject({
      'http.operation': 'box.attach',
      'http.route': '/api/v1/boxes/:boxId/executions/:execId/attach',
      'http.response.status_code': 101,
    })
    const logsAt101 = attachCompletionLogs()
    expect(logsAt101).toHaveLength(1)
    const handshakeDurationMs = logsAt101[0].attributes.duration_ms as number
    expect(logsAt101[0].attributes).toMatchObject({
      'http.operation': 'box.attach',
      'http.response.status_code': 101,
      outcome: 'success',
      request_id: 'req-attach-101',
    })

    await new Promise((resolve) => setTimeout(resolve, 25))
    options.on!.close!({} as any, upstreamSocket as any, Buffer.alloc(0))
    clientSocket.emit('close')

    expect(spans('box.exec.ws')).toHaveLength(1)
    expect(logsAt101[0].spanContext?.traceId).toBe(spans('box.exec.ws')[0].spanContext().traceId)
    expect(attachCompletionLogs()).toHaveLength(1)
    expect(attachCompletionLogs()[0].attributes.duration_ms).toBe(handshakeDurationMs)
    const pointsAfterClose = (await histogramPoints('http.server.request.duration')).filter(
      (point) => point.attributes['http.operation'] === 'box.attach',
    )
    expect(pointsAfterClose).toHaveLength(1)
  })

  it('records runner non-101 responses (including 202 and delayed bodies) at client socket finish and mid-body disconnects as client_disconnect', async () => {
    const { service, options } = wsHarness()
    const clientSocket = Object.assign(socket(), { writableFinished: false })
    const req = {
      url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
      headers: { authorization: 'Bearer blk_live_test' },
    }
    await service.upgrade(req as any, clientSocket as any, Buffer.alloc(0))
    const upstreamReq = proxyRequest()
    options.on!.proxyReqWs!(upstreamReq as any, req as any, clientSocket as any, {} as any, Buffer.alloc(0))

    upstreamReq.emit('response', { statusCode: 202 })
    expect(attachCompletionLogs()).toHaveLength(0)

    await new Promise((resolve) => setTimeout(resolve, 20))
    clientSocket.writableFinished = true
    clientSocket.emit('finish')
    clientSocket.emit('close')

    expect(attachCompletionLogs()).toHaveLength(1)
    expect(attachCompletionLogs()[0].attributes.duration_ms as number).toBeGreaterThanOrEqual(15)
    expect(attachCompletionLogs()[0].attributes).toMatchObject({
      'http.operation': 'box.attach',
      'http.response.status_code': 202,
      outcome: 'accepted',
    })

    logExporter.reset()
    const disconnectedSocket = Object.assign(socket(), { writableFinished: false })
    const req2 = {
      url: '/api/v1/org-1/boxes/public-box/executions/exec-2/attach',
      headers: { authorization: 'Bearer blk_live_test' },
    }
    await service.upgrade(req2 as any, disconnectedSocket as any, Buffer.alloc(0))
    const upstreamReq2 = proxyRequest()
    options.on!.proxyReqWs!(upstreamReq2 as any, req2 as any, disconnectedSocket as any, {} as any, Buffer.alloc(0))
    upstreamReq2.emit('response', { statusCode: 503 })
    expect(attachCompletionLogs()).toHaveLength(0)

    disconnectedSocket.emit('close')
    expect(attachCompletionLogs()).toHaveLength(1)
    expect(attachCompletionLogs()[0].attributes.outcome).toBe('client_disconnect')
    expect(attachCompletionLogs()[0].attributes).not.toHaveProperty('http.response.status_code')
  })

  it('records 504 AttachHandshake expiry at the client write/finish edge with outcome=timeout', async () => {
    jest.useFakeTimers()
    try {
      const { service, options } = wsHarness()
      const clientSocket = socket()
      const req = {
        url: '/api/v1/org-1/boxes/public-box/executions/exec-1/attach',
        headers: { authorization: 'Bearer blk_live_test' },
      }
      await service.upgrade(req as any, clientSocket as any, Buffer.alloc(0))
      const upstreamReq = proxyRequest()
      options.on!.proxyReqWs!(upstreamReq as any, req as any, clientSocket as any, {} as any, Buffer.alloc(0))

      await jest.advanceTimersByTimeAsync(120_000)

      expect(clientSocket.write).toHaveBeenCalledWith(expect.stringContaining('504 Gateway Timeout'))
      expect(attachCompletionLogs()).toHaveLength(1)
      expect(attachCompletionLogs()[0].attributes).toMatchObject({
        'http.operation': 'box.attach',
        'http.response.status_code': 504,
        outcome: 'timeout',
      })
    } finally {
      jest.useRealTimers()
    }
  })

  it.each([
    [true, 'sync'],
    [false, 'async'],
  ] as const)('propagates boxlite.exec.mode=%s across box.exec.http and upstream proxy stages', async (sync, mode) => {
    jest.mocked(createProxyMiddleware).mockClear()
    let proxyOptions: any
    jest.mocked(createProxyMiddleware).mockImplementation(((opts: any) => {
      proxyOptions = opts
      return jest.fn()
    }) as never)

    const autoResume = { ensureReady: jest.fn().mockResolvedValue(undefined) }
    const controller = new BoxliteProxyController(
      {
        findStartedExecAdmissionById: jest.fn().mockResolvedValue(null),
        findOneByIdOrName: jest.fn().mockResolvedValue({
          id: 'box-uuid',
          organizationId: 'org-1',
          runnerId: 'runner-1',
          autoResume: true,
          autoStop: 0,
          state: 'stopped',
          desiredState: 'stopped',
        }),
        updateLastActivityAt: jest.fn().mockResolvedValue(undefined),
      } as any,
      {
        findOne: jest.fn().mockResolvedValue({
          apiUrl: 'http://runner.local',
          apiKey: 'runner-key',
          capabilities: ['sync-exec'],
        }),
      } as any,
      autoResume as any,
      {} as any,
      { forTarget: () => ({}), forTransfer: () => ({}) } as any,
      { assertOrganizationIsNotSuspended: () => undefined } as any,
    )

    const req: any = { method: 'POST', url: '/exec', body: sync ? { cmd: 'ls', sync: true } : { cmd: 'ls' } }
    const res: any = Object.assign(new EventEmitter(), {
      statusCode: sync ? 200 : 201,
      writableFinished: false,
      destroyed: false,
      closed: false,
    })

    await controller.proxyExec(
      { organizationId: 'org-1', organization: { id: 'org-1', suspended: false } } as any,
      'box-uuid',
      req,
      res,
      jest.fn(),
    )

    expect(autoResume.ensureReady).toHaveBeenCalledWith(
      expect.objectContaining({ id: 'box-uuid' }),
      expect.objectContaining({ id: 'org-1' }),
      expect.any(Function),
      expect.any(Object),
      false,
      'exec',
    )

    const upstreamReq = proxyRequest()
    proxyOptions.on.proxyReq(upstreamReq, req, res)
    upstreamReq.reusedSocket = true
    upstreamReq.emit('socket', socket())
    const upstreamRes = Object.assign(new EventEmitter(), { statusCode: sync ? 200 : 201, readableEnded: true })
    proxyOptions.on.proxyRes(upstreamRes, req, res)
    upstreamRes.emit('end')
    res.writableFinished = true
    res.emit('finish')

    for (const metricName of [
      'box_exec_http_duration',
      'box_runner_proxy_connect_duration',
      'box_runner_proxy_ttfb_duration',
      'box_runner_proxy_upstream_duration',
    ]) {
      const points = await histogramPoints(metricName)
      expect(points.some((point) => point.attributes['boxlite.exec.mode'] === mode)).toBe(true)
    }
  })
})
