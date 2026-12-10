/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import express from 'express'
import { EventEmitter } from 'node:events'
import { createServer } from 'node:http'
import { connect, type AddressInfo } from 'node:net'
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
jest.mock('typeorm', () => ({
  DataSource: class {},
  MigrationExecutor: class {
    executePendingMigrations = jest.fn().mockResolvedValue(undefined)
    undoLastMigration = jest.fn().mockResolvedValue(undefined)
  },
}))
jest.mock('kafkajs', () => ({ Partitioners: {} }))
jest.mock('nestjs-pino', () => ({ Logger: class {}, LoggerErrorInterceptor: jest.fn() }))
jest.mock('@nestjs/swagger', () => ({
  SwaggerModule: { createDocument: jest.fn(() => ({ paths: {} })), setup: jest.fn() },
}))
jest.mock('node:fs', () => ({
  readFileSync: jest.fn(() => '{}'),
  readdirSync: jest.fn(() => []),
  statSync: jest.fn(() => ({ isDirectory: () => false })),
  writeFileSync: jest.fn(),
  // primary.ts's lifecycle lines go through writeSync(1, …); the mock lets
  // tests pin the §11 derivation line without touching the real stdout.
  writeSync: jest.fn(),
}))
jest.mock('node:cluster', () => {
  const cluster = {
    isPrimary: true,
    isWorker: false,
    SCHED_RR: 'rr',
    setupPrimary: jest.fn(),
    fork: jest.fn(),
    on: jest.fn(),
  }
  return { __esModule: true, default: cluster, isPrimary: cluster.isPrimary, isWorker: cluster.isWorker }
})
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
jest.mock('./common/utils/database-pool-warmup', () => ({
  DatabasePoolWarmup: class {},
  POOL_WARMUP_TIMEOUT_MS: 30_000,
}))
jest.mock('./boxlite-rest/boxlite-ws-proxy.service', () => ({ BoxliteWsProxyService: class {} }))
jest.mock('./cloud-app/cloud-app.service', () => ({ CloudAppService: class {} }))
jest.mock('./cloud-app/cloud-app-websocket', () => ({ CloudAppWebsocket: class {} }))
jest.mock('./mcp/mcp.controller', () => ({ mcpStrategy: {} }))
// The proxy controller's decorators and the relay's AuthGuard need the real
// Nest Logger, which this spec mocks with a plain object; main only needs
// the proxy's route list.
jest.mock('./analytics/posthog-proxy.controller', () => ({
  POSTHOG_PROXY_ROUTES: ['ingest/e', 'ingest/i/v0/e', 'ingest/batch', 'ingest/flags', 'ingest/array/:token/config'],
}))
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

type ClusterMock = {
  isPrimary: boolean
  isWorker: boolean
  SCHED_RR: string
  schedulingPolicy?: string
  setupPrimary: jest.Mock
  fork: jest.Mock
  on: jest.Mock
}

const clusterMock = (): ClusterMock => require('node:cluster').default as ClusterMock
const fsMock = (): {
  readFileSync: jest.Mock
  writeFileSync: jest.Mock
  readdirSync: jest.Mock
  statSync: jest.Mock
  writeSync: jest.Mock
} => require('node:fs') as never
const nestFactory = (): { create: jest.Mock } =>
  (require('@nestjs/core') as { NestFactory: { create: jest.Mock } }).NestFactory

// Two flushes: the entry dispatches through a dynamic import, so bootstrap's
// whole promise chain has to drain before the assertions look at it.
const flush = async (): Promise<void> => {
  await new Promise<void>((resolve) => setImmediate(resolve))
  await new Promise<void>((resolve) => setImmediate(resolve))
}

// The stub Nest app every entry test runs against. `service.get` answers
// TypedConfigService lookups; everything else is the shared stub web server.
function stubApp(service: Record<string, any>) {
  const listen = jest.fn().mockResolvedValue(undefined)
  const httpServer = Object.assign(new EventEmitter(), { requestTimeout: -1 })
  const router = express()
  const full = {
    query: jest.fn().mockResolvedValue([{ '?column?': 1 }]),
    warmAtBoot: jest.fn().mockResolvedValue(undefined),
    register: jest.fn(),
    start: jest.fn().mockResolvedValue(undefined),
    setOptions: jest.fn(),
    findDefaultForUser: jest.fn().mockResolvedValue({ id: 'default-org' }),
    createApiKey: jest.fn().mockResolvedValue({ value: 'admin-key' }),
    matchAttachPath: jest.fn(() => false),
    matches: jest.fn(() => false),
    upgrade: jest.fn(),
    upgradeIngress: jest.fn().mockResolvedValue(undefined),
    ...service,
  }
  const app = {
    get: jest.fn((key: unknown) =>
      (key as { name?: string } | undefined)?.name === 'RequestReplayPolicy' ? { configure: jest.fn() } : full,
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
  return { app, listen, httpServer, router, service: full, setGlobalPrefix: app.setGlobalPrefix }
}

describe('API bootstrap listener', () => {
  const environment = process.env
  const argv = process.argv

  afterEach(() => {
    process.env = environment
    process.argv = argv
    jest.resetModules()
    jest.useRealTimers()
  })

  function resetProcess(overrides: Record<string, string | undefined> = {}) {
    delete process.env.BOXLITE_OPENAPI_DIR
    process.env = { ...environment, OTEL_ENABLED: 'false', CERT_PATH: '', CERT_KEY_PATH: '', ...overrides }
    // The entry must stay on the single-process path regardless of what the
    // developer's shell or a previous test left behind.
    delete process.env.NODE_ENV
    delete process.env.WORKER_INDEX
    process.env.API_CLUSTER_WORKERS = '1'
    process.argv = ['node', 'main.js']
    const cluster = clusterMock()
    cluster.isPrimary = true
    cluster.isWorker = false
    cluster.setupPrimary.mockReset()
    cluster.fork.mockReset()
    cluster.on.mockReset()
  }

  // Runs the real bootstrap entry against the same fixture the listener test
  // uses.
  async function runBootstrap(service: Record<string, any>) {
    const fs = jest.requireActual<typeof import('node:fs')>('node:fs')
    const expected = fs.readFileSync(join(__dirname, '../../../openapi/apps.openapi.yaml'), 'utf8')
    const { readFileSync } = require('node:fs')
    readFileSync.mockImplementation((path: string) => (path.endsWith('/apps.openapi.yaml') ? expected : '{}'))
    const stub = stubApp(service)
    // Reset modules lets each case execute the real bootstrap entry again.
    jest.mocked(nestFactory().create).mockResolvedValue(stub.app as never)
    require('./main')
    await flush()
    return { ...stub, readFileSync }
  }

  it('flushes a complete 404 for unknown upgrades before closing TCP', async () => {
    resetProcess({})
    const { httpServer, service } = await runBootstrap({ get: () => undefined })
    const server = createServer()
    server.on('upgrade', (...args) => httpServer.emit('upgrade', ...args))
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    try {
      const { port } = server.address() as AddressInfo
      for (const path of ['/', '/raw', '/ws', '/socket.io/', '/api/v1/raw']) {
        const client = connect(port, '127.0.0.1')
        client.write(`GET ${path} HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n`)
        let response = ''
        for await (const chunk of client) response += chunk
        expect(response).toBe('HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n')
      }
      expect(service.upgrade).not.toHaveBeenCalled()
    } finally {
      server.close()
    }
    // The first bootstrap also loads and transpiles main's module graph.
  }, 20_000)

  it.each([
    [undefined, undefined],
    ['', undefined],
    ['127.0.0.1', '/repo/openapi'],
  ])('binds host=%s with specs=%s and disables request body timeout', async (host, specs) => {
    resetProcess(specs ? { BOXLITE_OPENAPI_DIR: specs } : {})
    if (host !== undefined) process.env.BOXLITE_LISTEN_HOST = host
    else delete process.env.BOXLITE_LISTEN_HOST
    const { listen, httpServer, router, service, readFileSync, setGlobalPrefix } = await runBootstrap({
      get: (key: string) => {
        if (key === 'port') return 3300
        if (key === 'database.pool.min') return 2
        return undefined
      },
    })
    expect(listen).toHaveBeenCalledWith(3300, host || '0.0.0.0')
    expect(httpServer.listeners('request')).toHaveLength(1)
    expect(setGlobalPrefix).toHaveBeenCalledWith('api', {
      exclude: [
        'internal/v1/credentials/introspect',
        'ingest/e',
        'ingest/i/v0/e',
        'ingest/batch',
        'ingest/flags',
        'ingest/array/:token/config',
      ],
    })
    expect(service.query).toHaveBeenCalledTimes(2)
    expect(service.query).toHaveBeenCalledWith('SELECT 1')
    expect(service.query.mock.invocationCallOrder[1]).toBeLessThan(listen.mock.invocationCallOrder[0])
    const { SwaggerModule } = require('@nestjs/swagger') as typeof import('@nestjs/swagger')
    const [mount, , document, options] = jest.mocked(SwaggerModule.setup).mock.calls[0]
    expect(mount).toBe('api')
    expect(options).not.toHaveProperty('explorer')
    expect(options.swaggerOptions).not.toHaveProperty('urls')
    const swagger = typeof document === 'function' ? document() : document
    expect(swagger.paths['/api/v1/{organizationId}/apps'].get.tags).toEqual(['Applet'])
    expect(service.register).toHaveBeenCalledWith(expect.objectContaining({ dashboard: { paths: {} } }))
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
    const notification = { end: jest.fn(), destroy: jest.fn() }
    httpServer.emit('upgrade', { url: '/api/socket.io/?transport=websocket' }, notification, head)
    expect(notification.end).not.toHaveBeenCalled()
    expect(notification.destroy).not.toHaveBeenCalled()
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
    expect(router.router.stack.map((layer) => layer.route?.path)).not.toContain('/api/apps.openapi.yaml')
  })

  it('skips pool warmup when connections are skipped and still binds', async () => {
    resetProcess()
    const query = jest.fn()
    const { listen, service } = await runBootstrap({
      get: (key: string) => {
        if (key === 'port') return 3300
        if (key === 'skipConnections') return true
        if (key === 'database.pool.min') return 2
        return undefined
      },
      query,
    })

    expect(query).not.toHaveBeenCalled()
    expect(service.warmAtBoot).not.toHaveBeenCalled()
    expect(listen).toHaveBeenCalledWith(3300, '0.0.0.0')
  })

  it('reports failed warmup probes and still binds', async () => {
    resetProcess()
    const query = jest.fn().mockRejectedValue(new Error('down'))
    const { listen } = await runBootstrap({
      get: (key: string) => {
        if (key === 'port') return 3300
        if (key === 'database.pool.min') return 2
        return undefined
      },
      query,
    })

    const { Logger } = require('@nestjs/common')
    expect(Logger.warn).toHaveBeenCalledWith('PG pool warmup: 2/2 connections failed', 'Bootstrap')
    expect(listen).toHaveBeenCalledWith(3300, '0.0.0.0')
  })

  it('gives up on a stalled warmup after the deadline and still binds', async () => {
    resetProcess()
    jest.useFakeTimers({ doNotFake: ['setImmediate', 'queueMicrotask'] })
    const query = jest.fn(() => new Promise(() => {}))
    const pending = runBootstrap({
      get: (key: string) => {
        if (key === 'port') return 3300
        if (key === 'database.pool.min') return 2
        return undefined
      },
      query,
    })
    await jest.advanceTimersByTimeAsync(30_000)
    const { listen } = await pending

    const { Logger } = require('@nestjs/common')
    expect(Logger.warn).toHaveBeenCalledWith(expect.stringContaining('exceeded'), 'Bootstrap')
    expect(listen).toHaveBeenCalledWith(3300, '0.0.0.0')
  })

  it('fills to the ceiling through the pool warmup while it is aggressive', async () => {
    resetProcess()
    const { listen, service } = await runBootstrap({
      get: (key: string) => {
        if (key === 'port') return 3300
        if (key === 'database.pool.warmup.enabled') return true
        if (key === 'database.pool.min') return 2
        return undefined
      },
    })

    expect(service.warmAtBoot).toHaveBeenCalledTimes(1)
    expect(service.warmAtBoot.mock.invocationCallOrder[0]).toBeLessThan(listen.mock.invocationCallOrder[0])
    expect(service.query).not.toHaveBeenCalled()
  })

  it('leaves the pool warmup alone while it is not aggressive', async () => {
    resetProcess()
    const { service } = await runBootstrap({
      get: (key: string) => {
        if (key === 'port') return 3300
        if (key === 'database.pool.min') return 2
        return undefined
      },
    })

    expect(service.warmAtBoot).not.toHaveBeenCalled()
    expect(service.query).toHaveBeenCalledTimes(2)
  })
})

describe('single-process entry', () => {
  const environment = process.env
  const argv = process.argv

  afterEach(() => {
    process.env = environment
    process.argv = argv
    jest.resetModules()
    const cluster = clusterMock()
    cluster.isPrimary = true
    cluster.isWorker = false
  })

  function resetEntry(overrides: Record<string, string | undefined> = {}) {
    process.env = { ...environment, OTEL_ENABLED: 'false', CERT_PATH: '', CERT_KEY_PATH: '', ...overrides }
    process.argv = ['node', 'main.js']
    nestFactory().create.mockReset()
  }

  it('rewrites the dashboard bundle once, before the role is chosen, and never forks', async () => {
    resetEntry({ NODE_ENV: 'production', DASHBOARD_BASE_API_URL: 'https://api.example.com/api' })
    const fs = fsMock()
    fs.readdirSync.mockReturnValue(['index.html'] as never)
    fs.readFileSync.mockImplementation(((path: string) =>
      String(path).endsWith('index.html')
        ? '<script src="%BOXLITE_BASE_API_URL%/main.js"></script>'
        : '{}') as typeof import('node:fs').readFileSync)
    const stub = stubApp({
      get: (key: string) => (key === 'port' ? 3300 : undefined),
    })
    nestFactory().create.mockReset()
    nestFactory().create.mockResolvedValue(stub.app as never)
    const logSpy = jest.spyOn(console, 'log').mockImplementation(() => {})
    require('./main')
    await flush()
    // §11: a single process also announces itself, so an accidental silent
    // mode flip shows up in the logs either way.
    expect(logSpy).toHaveBeenCalledWith(expect.stringContaining('ClusterPrimary: mode=single'))
    logSpy.mockRestore()
    const written = fs.writeFileSync.mock.calls.map(([path, content]) => [String(path), String(content)])
    expect(written).toEqual([
      [
        expect.stringMatching(/dashboard[/\\]index\.html$/),
        '<script src="https://api.example.com/api/main.js"></script>',
      ],
    ])
    expect(fs.writeFileSync).toHaveBeenCalledTimes(1)
    const cluster = clusterMock()
    expect(cluster.setupPrimary).not.toHaveBeenCalled()
    expect(cluster.fork).not.toHaveBeenCalled()
    expect(nestFactory().create).toHaveBeenCalledTimes(1)
    expect(stub.listen).toHaveBeenCalledWith(3300, '0.0.0.0')
  })

  it('does not touch the dashboard outside production and still boots single', async () => {
    resetEntry()
    const fs = fsMock()
    fs.writeFileSync.mockClear()
    const stub = stubApp({
      get: (key: string) => (key === 'port' ? 3300 : undefined),
    })
    nestFactory().create.mockReset()
    nestFactory().create.mockResolvedValue(stub.app as never)
    require('./main')
    await flush()
    expect(fs.writeFileSync).not.toHaveBeenCalled()
    expect(clusterMock().fork).not.toHaveBeenCalled()
    expect(nestFactory().create).toHaveBeenCalledTimes(1)
    expect(stub.listen).toHaveBeenCalledWith(3300, '0.0.0.0')
  })
})

describe('entry role dispatch', () => {
  const environment = process.env
  const argv = process.argv

  afterEach(() => {
    process.env = environment
    process.argv = argv
    jest.resetModules()
    const cluster = clusterMock()
    cluster.isPrimary = true
    cluster.isWorker = false
  })

  it.each([
    { flags: ['--migration-run'] },
    { flags: ['--migration-revert'] },
    { flags: ['--create-admin-api-key', 'ops'] },
  ])('never forks for CLI mode $flags', async ({ flags }) => {
    process.env = { ...environment, OTEL_ENABLED: 'false', CERT_PATH: '', CERT_KEY_PATH: '', API_CLUSTER_WORKERS: '2' }
    process.argv = ['node', 'main.js', ...flags]
    const readFileSync = fsMock().readFileSync
    readFileSync.mockImplementation(((path: string) =>
      String(path).endsWith('.openapi.yaml') ? '{}' : '') as typeof import('node:fs').readFileSync)
    const stub = stubApp({
      get: (key: string) => (key === 'port' ? 3300 : undefined),
    })
    nestFactory().create.mockReset()
    nestFactory().create.mockResolvedValue(stub.app as never)
    const exit = jest.spyOn(process, 'exit').mockImplementation((() => undefined) as never)
    try {
      require('./main')
      await flush()
      expect(exit).toHaveBeenCalledWith(0)
    } finally {
      exit.mockRestore()
    }
    if (flags[0] === '--create-admin-api-key') {
      expect(stub.service.createApiKey).toHaveBeenCalled()
    } else {
      expect(stub.service.setOptions).toHaveBeenCalled()
    }
    const cluster = clusterMock()
    expect(cluster.fork).not.toHaveBeenCalled()
    expect(cluster.setupPrimary).not.toHaveBeenCalled()
  })

  it('forks the explicit override instead of bootstrapping the application', async () => {
    process.env = {
      ...environment,
      NODE_ENV: 'production',
      OTEL_ENABLED: 'false',
      CERT_PATH: '',
      CERT_KEY_PATH: '',
      DASHBOARD_BASE_API_URL: 'https://api.example.com/api',
      API_CLUSTER_WORKERS: '2',
    }
    process.argv = ['node', 'main.js']
    const cluster = clusterMock()
    const fs = fsMock()
    fs.readdirSync.mockReturnValue(['index.html'] as never)
    fs.readFileSync.mockImplementation(((path: string) =>
      String(path).endsWith('index.html')
        ? '<script src="%BOXLITE_BASE_API_URL%/main.js"></script>'
        : '{}') as typeof import('node:fs').readFileSync)
    let pid = 1000
    cluster.fork.mockImplementation(() => ({
      process: { pid: pid++, kill: jest.fn() },
      on: jest.fn(),
      isConnected: () => true,
      send: jest.fn(),
    }))
    require('./main')
    await flush()
    // The dashboard rewrite runs in the entry before the role dispatch: a
    // cluster primary rewrites the bundle exactly once, same as a single process.
    expect(fs.writeFileSync).toHaveBeenCalledTimes(1)
    const [writtenPath, writtenContent] = fs.writeFileSync.mock.calls[0].map(String)
    expect(writtenPath).toMatch(/dashboard[/\\]index\.html$/)
    expect(writtenContent).toBe('<script src="https://api.example.com/api/main.js"></script>')
    expect(cluster.setupPrimary).toHaveBeenCalledTimes(1)
    expect(cluster.schedulingPolicy).toBe(cluster.SCHED_RR)
    expect(cluster.setupPrimary.mock.calls[0][0]).toMatchObject({ execArgv: process.execArgv })
    // §11: the primary announces the derivation on one line, no memory limit readable.
    expect(fs.writeSync).toHaveBeenCalledWith(
      1,
      expect.stringContaining('mode=cluster cpu=- source=explicit memMiB=- workers=2 heapCapMiB=-'),
    )
    const workerEnvs = cluster.fork.mock.calls.map((call) => call[0])
    expect(workerEnvs).toEqual([
      expect.objectContaining({ WORKER_INDEX: '0', WORKER_COUNT: '2', NODE_APP_INSTANCE: '0' }),
      expect.objectContaining({
        WORKER_INDEX: '1',
        WORKER_COUNT: '2',
        NODE_APP_INSTANCE: '1',
        DISABLE_CRON_JOBS: 'true',
      }),
    ])
    // objectContaining tolerates extra keys, so the two silent-failure gates
    // get explicit assertions: worker 0 keeps cron, and nobody migrates in
    //-process — that is the init child's job.
    expect(workerEnvs[0].DISABLE_CRON_JOBS).toBeUndefined()
    expect(workerEnvs.every((env) => env.RUN_MIGRATIONS === 'false')).toBe(true)
    expect(nestFactory().create).not.toHaveBeenCalled()
  })

  it('caps each worker heap from the cgroup memory limit', async () => {
    process.env = {
      ...environment,
      NODE_ENV: 'production',
      OTEL_ENABLED: 'false',
      CERT_PATH: '',
      CERT_KEY_PATH: '',
      API_CLUSTER_WORKERS: '2',
    }
    process.argv = ['node', 'main.js']
    const cluster = clusterMock()
    fsMock().readFileSync.mockImplementation(((path: string) =>
      path === '/sys/fs/cgroup/memory.max' ? '4294967296' : '{}') as typeof import('node:fs').readFileSync)
    cluster.fork.mockImplementation(() => ({
      process: { pid: 1000, kill: jest.fn() },
      on: jest.fn(),
      isConnected: () => true,
      send: jest.fn(),
    }))
    require('./main')
    await flush()
    // 4096 MiB over 2 workers: per-worker budget 1779, heap floor64(1779 − 640) = 1088.
    // This is the OOM line of defence: losing the flag means uncapped worker heaps.
    expect(cluster.setupPrimary).toHaveBeenCalledWith({
      execArgv: [...process.execArgv, '--max-old-space-size=1088'],
    })
  })

  it('runs the worker path in a forked process without forking or booting an app', async () => {
    process.env = {
      ...environment,
      OTEL_ENABLED: 'false',
      CERT_PATH: '',
      CERT_KEY_PATH: '',
      API_CLUSTER_WORKERS: '2',
      WORKER_INDEX: '1',
      WORKER_COUNT: '2',
    }
    process.argv = ['node', 'main.js']
    const cluster = clusterMock()
    cluster.isPrimary = false
    cluster.isWorker = true
    const send = process.send
    const connected = (process as unknown as { connected?: boolean }).connected
    // `process.connected` is only true inside a real fork; jest's in-band
    // runner is not one, so the test pins it explicitly.
    ;(process as unknown as { connected?: boolean }).connected = true
    process.send = jest.fn() as never
    try {
      require('./main')
      await flush()
      expect(cluster.fork).not.toHaveBeenCalled()
      expect(nestFactory().create).not.toHaveBeenCalled()
      expect(process.send).toHaveBeenCalledWith({ type: 'awaiting-release' })
    } finally {
      process.send = send
      ;(process as unknown as { connected?: boolean }).connected = connected
    }
  })
})
