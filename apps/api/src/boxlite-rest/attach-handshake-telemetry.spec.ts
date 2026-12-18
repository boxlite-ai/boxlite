/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { context, metrics, propagation, trace } from '@opentelemetry/api'
import { logs } from '@opentelemetry/api-logs'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import { W3CTraceContextPropagator } from '@opentelemetry/core'
import { InMemoryLogRecordExporter, LoggerProvider, SimpleLogRecordProcessor } from '@opentelemetry/sdk-logs'
import {
  AggregationTemporality,
  DataPointType,
  InMemoryMetricExporter,
  MeterProvider,
  PeriodicExportingMetricReader,
} from '@opentelemetry/sdk-metrics'
import { BasicTracerProvider, InMemorySpanExporter, SimpleSpanProcessor } from '@opentelemetry/sdk-trace-base'
import { Agent as HttpAgent, createServer, type IncomingMessage, type Server } from 'node:http'
import { Agent as HttpsAgent } from 'node:https'
import { connect as tcpConnect, type AddressInfo, type Socket } from 'node:net'
import { setTimeout as delay } from 'node:timers/promises'
import { FakeRedis } from '../../test/fake-redis'
import { billingAdmission } from '../box/services/billing-admission'
import { captureNodeRequestTiming } from '../common/utils/request-timing.util'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { BoxliteWsProxyService } from './boxlite-ws-proxy.service'

jest.mock('http-proxy-middleware', () =>
  process.getBuiltinModule('node:module').createRequire(__filename)('http-proxy-middleware'),
)
jest.mock('uuid', () => ({ v4: jest.fn(() => 'mock-uuid'), validate: jest.fn(() => true) }))

describe('Attach handshake telemetry over real TCP and httpxy sockets', () => {
  const metricExporter = new InMemoryMetricExporter(AggregationTemporality.DELTA)
  const metricReader = new PeriodicExportingMetricReader({ exporter: metricExporter, exportIntervalMillis: 600_000 })
  const meterProvider = new MeterProvider({ readers: [metricReader] })
  const spanExporter = new InMemorySpanExporter()
  const tracerProvider = new BasicTracerProvider({ spanProcessors: [new SimpleSpanProcessor(spanExporter)] })
  const logExporter = new InMemoryLogRecordExporter()
  const loggerProvider = new LoggerProvider({ processors: [new SimpleLogRecordProcessor(logExporter)] })

  let runnerServer: Server
  let runnerPort: number
  let runnerTraceparent: string | undefined
  let apiServer: Server
  let apiPort: number
  let runnerMode: 'upgrade-101' | 200 | 202 | 'stream-503' = 'upgrade-101'
  let releaseRunnerBody: (() => void) | undefined
  let runnerHeadersFlushed: (() => void) | undefined
  let httpAgent: HttpAgent
  let httpsAgent: HttpsAgent

  function attachLogs() {
    return logExporter
      .getFinishedLogRecords()
      .filter(
        (record) => record.body === 'http.request.completed' && record.attributes['http.operation'] === 'box.attach',
      )
  }

  async function waitForAttachLogCount(expected: number, timeoutMs = 2_000): Promise<void> {
    const deadline = performance.now() + timeoutMs
    while (attachLogs().length < expected && performance.now() < deadline) {
      await delay(10)
    }
  }

  beforeAll(async () => {
    context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable())
    metrics.setGlobalMeterProvider(meterProvider)
    trace.setGlobalTracerProvider(tracerProvider)
    logs.setGlobalLoggerProvider(loggerProvider)
    propagation.setGlobalPropagator(new W3CTraceContextPropagator())

    httpAgent = new HttpAgent({ keepAlive: false })
    httpsAgent = new HttpsAgent({ keepAlive: false })

    runnerServer = createServer()
    runnerServer.on('upgrade', async (_req: IncomingMessage, socket: Socket) => {
      runnerTraceparent = _req.headers.traceparent as string | undefined
      socket.on('error', () => undefined)
      if (typeof runnerMode === 'number') {
        const status = runnerMode === 200 ? '200 OK' : '202 Accepted'
        socket.write(
          `HTTP/1.1 ${status}\r\nContent-Type: text/plain\r\nContent-Length: 12\r\nConnection: close\r\n\r\n`,
        )
        socket.write('hello ')
        runnerHeadersFlushed?.()
        await delay(40)
        if (!socket.destroyed) socket.end('world!')
        return
      }
      if (runnerMode === 'stream-503') {
        socket.write(
          'HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/octet-stream\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n',
        )
        socket.write(Buffer.alloc(1024, 0x61))
        runnerHeadersFlushed?.()
        await new Promise<void>((resolve) => {
          releaseRunnerBody = resolve
        })
        if (!socket.destroyed) socket.destroy()
        return
      }
      const header = _req.url === '/v1/boxes/box-uuid/attach?stdin=0' ? 'X-BoxLite-Execution-Id: init-id\r\n' : ''
      socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n${header}\r\n`)
      socket.on('end', () => socket.end())
      socket.on('data', (chunk) => {
        if (!socket.destroyed) socket.write(chunk)
      })
    })
    await new Promise<void>((resolve) => runnerServer.listen(0, '127.0.0.1', resolve))
    runnerPort = (runnerServer.address() as AddressInfo).port

    const apiKeyStrategy = {
      findApiKey: jest.fn().mockResolvedValue({
        organizationId: 'org-1',
        userId: 'user-1',
        expiresAt: null,
        permissions: [OrganizationResourcePermission.WRITE_BOXES],
      }),
      findUser: jest.fn().mockResolvedValue({ id: 'user-1', role: 'user', email: 'dev@acme.test' }),
      findApiKeyByHash: jest.fn(),
    }
    const wsProxy = new BoxliteWsProxyService(
      apiKeyStrategy as never,
      { findOne: jest.fn().mockResolvedValue({ organizationId: 'org-1', userId: 'user-1' }) } as never,
      { findOne: jest.fn().mockResolvedValue({ id: 'org-1', suspended: false }) } as never,
      {
        findOneByIdOrName: jest.fn().mockResolvedValue({
          id: 'box-uuid',
          organizationId: 'org-1',
          runnerId: 'runner-1',
          autoResume: false,
        }),
        updateLastActivityAt: jest.fn().mockResolvedValue(undefined),
      } as never,
      {
        findOne: jest.fn().mockResolvedValue({
          apiUrl: `http://127.0.0.1:${runnerPort}`,
          apiKey: 'runner-key',
        }),
      } as never,
      { ensureReady: jest.fn() } as never,
      undefined,
      {} as never,
      {
        createLog: jest.fn().mockResolvedValue({ id: 'audit-1' }),
        updateLog: jest.fn().mockResolvedValue({}),
      } as never,
      { http: httpAgent, https: httpsAgent } as never,
    )
    Object.assign(wsProxy, { apiKeyStrategy, redis: new FakeRedis() })

    apiServer = createServer()
    captureNodeRequestTiming(apiServer)
    apiServer.on('upgrade', (req, socket, head) => {
      void wsProxy.upgrade(req, socket as Socket, head)
    })
    await new Promise<void>((resolve) => apiServer.listen(0, '127.0.0.1', resolve))
    apiPort = (apiServer.address() as AddressInfo).port
  })

  beforeEach(async () => {
    billingAdmission.replace([])
    await metricReader.forceFlush()
    metricExporter.reset()
    spanExporter.reset()
    logExporter.reset()
    releaseRunnerBody = undefined
    runnerHeadersFlushed = undefined
  })

  afterAll(async () => {
    billingAdmission.replace([])
    httpAgent.destroy()
    httpsAgent.destroy()
    await new Promise<void>((resolve) => apiServer.close(() => resolve()))
    await new Promise<void>((resolve) => runnerServer.close(() => resolve()))
    await loggerProvider.shutdown()
    await meterProvider.shutdown()
    await tracerProvider.shutdown()
    logs.disable()
    metrics.disable()
    trace.disable()
    propagation.disable()
    context.disable()
  })

  function rawUpgradeRequest(): string {
    return [
      'GET /api/v1/org-1/boxes/public-box/executions/exec-1/attach HTTP/1.1',
      `Host: 127.0.0.1:${apiPort}`,
      'Connection: Upgrade',
      'Upgrade: websocket',
      'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==',
      'Sec-WebSocket-Version: 13',
      'Authorization: Bearer blk_live_test',
      'X-Request-Id: req-attach-101',
      '',
      '',
    ].join('\r\n')
  }

  it.each([400, 403])('records one local %i rejection over TCP', async (status) => {
    if (status === 403) billingAdmission.replace(['org-1'])
    const request =
      status === 400
        ? rawUpgradeRequest().replace('Connection: Upgrade', 'Connection: Upgrade\r\nIdempotency-Key: rejected')
        : rawUpgradeRequest()
    const client = tcpConnect({ host: '127.0.0.1', port: apiPort }, () => client.write(request))
    const chunks: Buffer[] = []
    client.on('data', (chunk) => chunks.push(chunk))
    await new Promise<void>((resolve, reject) => {
      client.once('error', reject)
      client.once('close', () => resolve())
    })
    await waitForAttachLogCount(1)
    expect(attachLogs().map((log) => log.attributes)).toMatchObject([
      {
        'http.response.status_code': status,
        outcome: 'client_error',
        'attach.stage': status === 400 ? 'validation' : 'lookup',
        'attach.reason': status === 400 ? 'invalid_argument' : 'insufficient_balance',
      },
    ])
    if (status === 403) expect(Buffer.concat(chunks).toString()).toContain('insufficient_balance')
  })

  it.each([200, 202] as const)('records one 502 after reading the non-upgrade HTTP %i body', async (status) => {
    runnerMode = status
    const headersFlushed = new Promise<void>((resolve) => {
      runnerHeadersFlushed = resolve
    })

    const receivedChunks: Buffer[] = []
    const client = tcpConnect({ host: '127.0.0.1', port: apiPort }, () => {
      client.write(rawUpgradeRequest())
    })
    client.on('data', (chunk) => receivedChunks.push(chunk))
    const closed = new Promise<void>((resolve) => client.once('close', () => resolve()))

    await headersFlushed
    await delay(5)
    expect(attachLogs()).toHaveLength(0)

    await closed
    await waitForAttachLogCount(1)

    const fullPayload = Buffer.concat(receivedChunks).toString('utf8')
    expect(fullPayload).toContain('HTTP/1.1 502 Bad Gateway')
    expect(fullPayload).toContain('X-BoxLite-Error-Code: upstream_unavailable')

    const records = attachLogs()
    expect(records).toHaveLength(1)
    expect(records[0].attributes).toMatchObject({
      'http.operation': 'box.attach',
      'http.response.status_code': 502,
      'attach.stage': 'runner',
      'attach.reason': 'upstream_unavailable',
      outcome: 'server_error',
    })
    expect(runnerTraceparent?.split('-')[1]).toEqual(expect.stringMatching(/^[0-9a-f]{32}$/))
    expect(records[0].spanContext?.traceId).toBe(runnerTraceparent?.split('-')[1])
    expect(records[0].attributes.duration_ms as number).toBeGreaterThanOrEqual(35)
  })

  it('records client_disconnect rather than 503 when client TCP resets mid-body on a real runner non-101 stream', async () => {
    runnerMode = 'stream-503'
    const headersFlushed = new Promise<void>((resolve) => {
      runnerHeadersFlushed = resolve
    })

    const client = tcpConnect({ host: '127.0.0.1', port: apiPort }, () => {
      client.write(rawUpgradeRequest())
    })
    await headersFlushed
    expect(attachLogs()).toHaveLength(0)

    client.resetAndDestroy()
    await waitForAttachLogCount(1)
    releaseRunnerBody?.()

    const records = attachLogs()
    expect(records).toHaveLength(1)
    expect(records[0].attributes.outcome).toBe('client_disconnect')
    expect(records[0].attributes['attach.reason']).toBe('client_disconnect')
    expect(records[0].attributes).not.toHaveProperty('http.response.status_code')
  })

  it.each(['/api/v1/org-1', '/api/v1'])('forwards %s Box attach and returns the resolved execution', async (prefix) => {
    runnerMode = 'upgrade-101'
    const request = rawUpgradeRequest().replace(/GET .* HTTP/, `GET ${prefix}/boxes/public-box/attach?stdin=0 HTTP`)
    const client = tcpConnect({ host: '127.0.0.1', port: apiPort }, () => client.write(request))
    try {
      const response = await new Promise<string>((resolve, reject) => {
        let data = ''
        client.on('data', (chunk) => {
          data += chunk
          if (data.includes('\r\n\r\n')) resolve(data)
        })
        client.once('close', () => resolve(data))
        client.once('error', reject)
      })
      expect(response).toMatch(/^HTTP\/1.1 101/)
      expect(response).toMatch(/x-boxlite-execution-id: init-id/i)
      await waitForAttachLogCount(1)
      expect(attachLogs().map((log) => log.attributes)).toMatchObject([
        { 'http.route': '/api/v1/boxes/:boxId/attach', 'http.response.status_code': 101 },
      ])
    } finally {
      if (!client.closed) {
        await new Promise<void>((resolve) => {
          client.once('close', resolve)
          client.end()
        })
      }
    }
    const deadline = performance.now() + 2000
    while (
      !spanExporter.getFinishedSpans().some((span) => span.name === 'box.exec.ws') &&
      performance.now() < deadline
    ) {
      await delay(10)
    }
    expect(spanExporter.getFinishedSpans().filter((span) => span.name === 'box.exec.ws')).toHaveLength(1)
  })

  it('records 101 handshake completion over real TCP before the subsequent WebSocket session closes', async () => {
    runnerMode = 'upgrade-101'
    const client = tcpConnect({ host: '127.0.0.1', port: apiPort }, () => {
      client.write(rawUpgradeRequest())
    })
    await new Promise<void>((resolve) => client.once('data', () => resolve()))
    await waitForAttachLogCount(1)

    const recordsAt101 = attachLogs()
    expect(recordsAt101).toHaveLength(1)
    const durationAt101 = recordsAt101[0].attributes.duration_ms as number
    expect(recordsAt101[0].attributes).toMatchObject({
      'http.operation': 'box.attach',
      'http.response.status_code': 101,
      outcome: 'success',
      request_id: 'req-attach-101',
    })
    expect(spanExporter.getFinishedSpans().filter((s) => s.name === 'box.exec.ws')).toHaveLength(0)
    const attachPoints = async () => {
      await metricReader.forceFlush()
      return metricExporter
        .getMetrics()
        .flatMap((batch) => batch.scopeMetrics)
        .flatMap((scope) => scope.metrics)
        .filter((metric) => metric.descriptor.name === 'http.server.request.duration')
        .flatMap((metric) => (metric.dataPointType === DataPointType.HISTOGRAM ? metric.dataPoints : []))
        .filter((point) => point.attributes['http.operation'] === 'box.attach')
    }
    const points = await attachPoints()
    expect(points.map((point) => point.value.count)).toEqual([1])
    expect(points[0].attributes).toMatchObject({
      'http.route': '/api/v1/boxes/:boxId/executions/:execId/attach',
      'http.response.status_code': 101,
    })

    await delay(40)
    client.end()
    await new Promise<void>((resolve) => client.once('close', () => resolve()))
    await delay(15)

    expect(attachLogs()).toHaveLength(1)
    expect(attachLogs()[0].attributes.duration_ms).toBe(durationAt101)
    const sessions = spanExporter.getFinishedSpans().filter((s) => s.name === 'box.exec.ws')
    expect(sessions).toHaveLength(1)
    expect(recordsAt101[0].spanContext?.traceId).toBe(sessions[0].spanContext().traceId)
    expect((await attachPoints()).map((point) => point.value.count)).toEqual([1])
  })
})
