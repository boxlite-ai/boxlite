/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { NestFactory } from '@nestjs/core'
import express from 'express'
import type { AddressInfo } from 'node:net'
import { EventEmitter } from 'node:events'
import { join } from 'node:path'

jest.mock('./tracing', () => ({ otelSdk: { start: jest.fn() } }))
jest.mock('./app.module', () => ({ AppModule: class {} }))
jest.mock('./ci/ci-listener.service', () => ({ CiListenerService: class {} }))
jest.mock('@nestjs/core', () => ({ NestFactory: { create: jest.fn() } }))
jest.mock('@nestjs/common', () => ({
  Logger: { log: jest.fn(), warn: jest.fn(), error: jest.fn() },
  ValidationPipe: jest.fn(),
}))
jest.mock('@nestjs/microservices', () => ({ Transport: {} }))
jest.mock('typeorm', () => ({ DataSource: class {}, MigrationExecutor: class {} }))
jest.mock('kafkajs', () => ({ Partitioners: {} }))
jest.mock('nestjs-pino', () => ({ Logger: class {}, LoggerErrorInterceptor: jest.fn() }))
jest.mock('@nestjs/swagger', () => ({
  SwaggerModule: { createDocument: jest.fn(() => ({})), setup: jest.fn() },
}))
jest.mock('node:fs', () => ({ readFileSync: jest.fn(() => '{}') }))
jest.mock('./config/typed-config.service', () => ({ TypedConfigService: class {} }))
jest.mock('./auth/failed-auth-tracker.service', () => ({ FailedAuthTrackerService: class {} }))
jest.mock('./filters/all-exceptions.filter', () => ({ AllExceptionsFilter: jest.fn() }))
jest.mock('./interceptors/metrics.interceptor', () => ({ MetricsInterceptor: jest.fn() }))
jest.mock('./analytics/services/analytics.service', () => ({ AnalyticsService: class {} }))
jest.mock('./audit/interceptors/audit.interceptor', () => ({ AuditInterceptor: class {} }))
jest.mock('./api-key/api-key.service', () => ({ ApiKeyService: class {} }))
jest.mock('./app.service', () => ({ BOXLITE_ADMIN_USER_ID: 'admin' }))
jest.mock('./organization/services/organization.service', () => ({ OrganizationService: class {} }))
jest.mock('./openapi.config', () => ({ getOpenApiConfig: jest.fn(() => ({})) }))
jest.mock('./common/utils/app-mode', () => ({
  isApiEnabled: () => true,
  isWorkerEnabled: () => false,
}))
jest.mock('./boxlite-rest/boxlite-ws-proxy.service', () => ({ BoxliteWsProxyService: class {} }))
jest.mock('./cloud-app/cloud-app.service', () => ({ CloudAppService: class {} }))
jest.mock('./cloud-app/cloud-app-websocket', () => ({ CloudAppWebsocket: class {} }))
jest.mock('./mcp/mcp.controller', () => ({ mcpStrategy: {} }))
jest.mock('./mcp/mcp-auth-metadata', () => ({ MCP_ROOT_ROUTES: [] }))
jest.mock('./box/controllers/secret-credential.controller', () => ({
  SECRET_CREDENTIAL_PATH: 'internal/v1/credentials/introspect',
}))
jest.mock('./mcp/mcp-body', () => ({ useApiBodyParsers: jest.fn() }))
jest.mock('./mcp/mcp-tools', () => ({ McpTools: class {} }))
jest.mock('./mcp/mcp-routes', () => ({ servedOperations: () => [] }))
jest.mock('./boxlite-rest/request-replay.interceptor', () => ({ RequestReplayInterceptor: class {} }))
jest.mock('./boxlite-rest/request-replay-policy', () => ({
  RequestReplayPolicy: class RequestReplayPolicy {},
  REPLAY_LIFETIME: 'PT24H',
}))
jest.mock('./common/replay-validation.pipe', () => ({ ReplayValidationPipe: class {} }))

describe('API bootstrap listener', () => {
  const environment = process.env
  const argv = process.argv

  afterEach(() => {
    process.env = environment
    process.argv = argv
    jest.resetModules()
  })

  it.each([
    [undefined, undefined],
    ['', undefined],
    ['127.0.0.1', '/repo/openapi'],
  ])('binds host=%s with specs=%s and disables request body timeout', async (host, specs) => {
    process.env = { ...environment, OTEL_ENABLED: 'false', CERT_PATH: '', CERT_KEY_PATH: '' }
    delete process.env.BOXLITE_OPENAPI_DIR
    if (specs) process.env.BOXLITE_OPENAPI_DIR = specs
    delete process.env.BOXLITE_LISTEN_HOST
    if (host !== undefined) process.env.BOXLITE_LISTEN_HOST = host
    process.argv = ['node', 'main.js']
    const listen = jest.fn().mockResolvedValue(undefined)
    const httpServer = Object.assign(new EventEmitter(), { requestTimeout: -1 })
    const router = express()
    const fs = jest.requireActual<typeof import('node:fs')>('node:fs')
    const expected = fs.readFileSync(join(__dirname, '../../../openapi/apps.openapi.yaml'), 'utf8')
    const { readFileSync } = require('node:fs')
    readFileSync.mockImplementation((path: string) => (path.endsWith('/apps.openapi.yaml') ? expected : '{}'))
    const service = {
      get: (key: string) => (key === 'port' ? 3300 : undefined),
      register: jest.fn(),
      start: jest.fn().mockResolvedValue(undefined),
      matchAttachPath: jest.fn(() => false),
      matches: jest.fn(() => false),
      upgrade: jest.fn(),
      upgradeIngress: jest.fn().mockResolvedValue(undefined),
    }
    const app = {
      get: jest.fn((key: unknown) =>
        (key as { name?: string } | undefined)?.name === 'RequestReplayPolicy' ? { configure: jest.fn() } : service,
      ),
      use: jest.fn(),
      useLogger: jest.fn(),
      flushLogs: jest.fn(),
      enableCors: jest.fn(),
      set: jest.fn(),
      useGlobalFilters: jest.fn(),
      useGlobalInterceptors: jest.fn(),
      useGlobalPipes: jest.fn(),
      setGlobalPrefix: jest.fn(),
      enableShutdownHooks: jest.fn(),
      init: jest.fn().mockResolvedValue(undefined),
      getHttpAdapter: () => ({ getInstance: () => router }),
      connectMicroservice: () => ({ listen: jest.fn().mockResolvedValue(undefined) }),
      getHttpServer: () => httpServer,
      listen,
    }
    // Reset modules lets each case execute the real bootstrap entry again.
    const factory = require('@nestjs/core').NestFactory as typeof NestFactory
    jest.mocked(factory.create).mockResolvedValue(app as never)
    require('./main')
    await new Promise<void>((resolve) => setImmediate(resolve))
    expect(listen).toHaveBeenCalledWith(3300, host || '0.0.0.0')
    expect(app.setGlobalPrefix).toHaveBeenCalledWith('api', {
      exclude: ['internal/v1/credentials/introspect'],
    })
    const { SwaggerModule } = require('@nestjs/swagger') as typeof import('@nestjs/swagger')
    expect(SwaggerModule.setup).toHaveBeenCalledWith(
      'api',
      app,
      expect.any(Function),
      expect.objectContaining({
        explorer: true,
        swaggerOptions: expect.objectContaining({
          urls: [
            { name: 'BoxLite platform', url: '/api-json' },
            { name: 'Hosted Apps', url: '/api/apps.openapi.yaml' },
          ],
        }),
      }),
    )
    const socket = { end: jest.fn(), destroy: jest.fn() }
    const head = Buffer.from('upgrade head')
    const connect = { url: '/api/v1/org/apps/demo/envs/main/db/connect' }
    service.matches.mockReturnValueOnce(true)
    httpServer.emit('upgrade', connect, socket, head)
    expect(service.upgrade).toHaveBeenCalledWith(connect, socket, head)
    const ingress = { url: '/api/internal/apps/ingress/env-preview/live' }
    httpServer.emit('upgrade', ingress, socket, head)
    expect(service.upgradeIngress).toHaveBeenCalledWith(ingress, socket, head, 'env-preview')
    expect(service.matchAttachPath).not.toHaveBeenCalled()
    service.upgradeIngress.mockRejectedValueOnce(new Error('denied'))
    httpServer.emit('upgrade', ingress, socket, head)
    await Promise.resolve()
    expect(socket.end).toHaveBeenCalledWith(expect.stringContaining('403 Forbidden'))
    expect(httpServer.requestTimeout).toBe(0)
    expect(service.start).toHaveBeenCalledTimes(1)
    expect(listen.mock.invocationCallOrder[0]).toBeLessThan(service.start.mock.invocationCallOrder[0])
    expect(readFileSync).toHaveBeenCalledWith(expect.stringContaining('/openapi/box.openapi.yaml'), 'utf8')
    if (specs) {
      expect(readFileSync).toHaveBeenCalledWith('/repo/openapi/box.openapi.yaml', 'utf8')
      expect(readFileSync).not.toHaveBeenCalledWith(expect.stringContaining('/src/assets/openapi/'), 'utf8')
    } else {
      expect(readFileSync).toHaveBeenCalledWith(expect.stringContaining('/assets/openapi/box.openapi.yaml'), 'utf8')
    }
    const server = router.listen(0, '127.0.0.1')
    try {
      await new Promise<void>((resolve, reject) => server.once('listening', resolve).once('error', reject))
      const { port } = server.address() as AddressInfo
      const response = await fetch(`http://127.0.0.1:${port}/api/apps.openapi.yaml`)
      expect(response.status).toBe(200)
      expect(response.headers.get('content-type')).toContain('application/yaml')
      expect(await response.text()).toBe(expected)
    } finally {
      await new Promise<void>((resolve, reject) => server.close((err) => (err ? reject(err) : resolve())))
    }
  })
})
