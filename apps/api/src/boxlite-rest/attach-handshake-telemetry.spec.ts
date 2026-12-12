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
  let apiServer: Server
  let apiPort: number
  let runnerMode: 'upgrade-101' | 'delayed-202' | 'stream-503' = 'upgrade-101'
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
      socket.on('error', () => undefined)
      if (runnerMode === 'delayed-202') {
        socket.write(
          'HTTP/1.1 202 Accepted\r\nContent-Type: text/plain\r\nContent-Length: 12\r\nConnection: close\r\n\r\n',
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
      socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n')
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

  beforeEach(() => {
    billingAdmission.replace([])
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
      '',
      '',
    ].join('\r\n')
  }

  it('waits for delayed runner non-101 body delivery over real httpxy before recording completion', async () => {
    runnerMode = 'delayed-202'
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
    expect(fullPayload).toContain('HTTP/1.1 202 Accepted')
    expect(fullPayload.endsWith('hello world!')).toBe(true)

    const records = attachLogs()
    expect(records).toHaveLength(1)
    expect(records[0].attributes).toMatchObject({
      'http.operation': 'box.attach',
      'http.response.status_code': 202,
      outcome: 'accepted',
    })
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
    const firstData = new Promise<void>((resolve) => client.once('data', () => resolve()))

    await headersFlushed
    await firstData
    expect(attachLogs()).toHaveLength(0)

    client.resetAndDestroy()
    await waitForAttachLogCount(1)
    releaseRunnerBody?.()

    const records = attachLogs()
    expect(records).toHaveLength(1)
    expect(records[0].attributes.outcome).toBe('client_disconnect')
    expect(records[0].attributes).not.toHaveProperty('http.response.status_code')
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
    })
    expect(spanExporter.getFinishedSpans().filter((s) => s.name === 'box.exec.ws')).toHaveLength(0)

    await delay(40)
    client.end()
    await new Promise<void>((resolve) => client.once('close', () => resolve()))
    await delay(15)

    expect(attachLogs()).toHaveLength(1)
    expect(attachLogs()[0].attributes.duration_ms).toBe(durationAt101)
    expect(spanExporter.getFinishedSpans().filter((s) => s.name === 'box.exec.ws')).toHaveLength(1)
  })
})
