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
import { hostname } from 'node:os'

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
  SwaggerModule: { createDocument: jest.fn(() => ({})), setup: jest.fn() },
}))
jest.mock('node:fs', () => ({
  readFileSync: jest.fn(),
  readdirSync: jest.fn(() => ['index.html']),
  statSync: jest.fn(() => ({ isDirectory: () => false })),
  writeFileSync: jest.fn(),
}))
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
jest.mock('./common/utils/cpu-quota.util', () => ({ detectCpuQuota: jest.fn() }))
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
jest.mock('node:cluster', () => {
  const cluster = {
    isPrimary: true,
    isWorker: false,
    setupPrimary: jest.fn(),
    fork: jest.fn(),
    on: jest.fn(),
  }
  return { __esModule: true, default: cluster, isPrimary: cluster.isPrimary, isWorker: cluster.isWorker }
})

type ClusterMock = {
  isPrimary: boolean
  isWorker: boolean
  setupPrimary: jest.Mock
  fork: jest.Mock
  on: jest.Mock
}

type ForkedWorker = { process: { pid: number; kill: jest.Mock }; on: jest.Mock }

// resetModules() recreates every mock between tests, so each lookup goes through
// require to reach the instance main.ts sees.
const clusterMock = () => require('node:cluster').default as ClusterMock
const detectCpuQuota = () => require('./common/utils/cpu-quota.util').detectCpuQuota as jest.Mock
const nestFactory = () => jest.mocked((require('@nestjs/core') as { NestFactory: typeof NestFactory }).NestFactory)
const fsMock = () =>
  require('node:fs') as { readFileSync: jest.Mock; writeFileSync: jest.Mock; readdirSync: jest.Mock; statSync: jest.Mock }
const loggerMock = () =>
  (require('@nestjs/common') as { Logger: { log: jest.Mock; warn: jest.Mock; error: jest.Mock } }).Logger
const flush = () => new Promise<void>((resolve) => setImmediate(resolve))

// A handler the primary registered, invoked by hand in place of cluster.
const registeredHandler = (calls: unknown[][], event: string) => {
  const handler = calls.find(([name]) => name === event)?.[1]
  if (typeof handler !== 'function') throw new Error(`primary did not register a ${event} handler`)
  return handler as (...args: never[]) => void
}
const exitHandler = (cluster: ClusterMock) =>
  registeredHandler(cluster.on.mock.calls, 'exit') as (
    worker: ForkedWorker,
    code: number | null,
    signal: string | null,
  ) => void

// Jest's process facade does not dispatch signal events through emit(), so the
// SIGTERM handler is fetched from the listener list and called directly.
const sigtermHandler = () => process.listeners('SIGTERM').at(-1) as () => void

function mockBootstrapApp(config: Record<string, unknown> = {}) {
  const listen = jest.fn().mockResolvedValue(undefined)
  const httpServer = { on: jest.fn(), requestTimeout: -1 }
  const service = {
    get: (key: string) => (key === 'port' ? 3300 : config[key]),
    register: jest.fn(),
    start: jest.fn().mockResolvedValue(undefined),
    matchAttachPath: jest.fn(() => false),
    matches: jest.fn(() => false),
    upgrade: jest.fn(),
    upgradeIngress: jest.fn().mockResolvedValue(undefined),
    setOptions: jest.fn(),
    findDefaultForUser: jest.fn().mockResolvedValue({ id: 'default-org' }),
    createApiKey: jest.fn().mockResolvedValue({ value: 'admin-key' }),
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
    getHttpAdapter: () => ({ getInstance: () => ({ get: jest.fn() }) }),
    connectMicroservice: () => ({ listen: jest.fn().mockResolvedValue(undefined) }),
    getHttpServer: () => httpServer,
    listen,
  }
  nestFactory().create.mockResolvedValue(app as never)
  return { app, listen, httpServer, service }
}

beforeEach(() => {
  fsMock().readFileSync.mockReset()
  fsMock().readFileSync.mockImplementation(((path: string) =>
    String(path).endsWith('index.html')
      ? '<script src="%BOXLITE_BASE_API_URL%/main.js"></script>'
      : '{}') as typeof import('node:fs').readFileSync)
  fsMock().writeFileSync.mockReset()
})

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
    delete process.env.API_CLUSTER_WORKERS
    delete process.env.WORKER_INDEX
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
    nestFactory().create.mockResolvedValue(app as never)
    // Reset modules lets each case execute the real bootstrap entry again.
    require('./main')
    await flush()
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
    expect(fsMock().readFileSync).toHaveBeenCalledWith(expect.stringContaining('/openapi/box.openapi.yaml'), 'utf8')
    if (specs) {
      expect(fsMock().readFileSync).toHaveBeenCalledWith('/repo/openapi/box.openapi.yaml', 'utf8')
      expect(fsMock().readFileSync).not.toHaveBeenCalledWith(expect.stringContaining('/src/assets/openapi/'), 'utf8')
    } else {
      expect(fsMock().readFileSync).toHaveBeenCalledWith(expect.stringContaining('/assets/openapi/box.openapi.yaml'), 'utf8')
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

describe('API process model', () => {
  const environment = process.env
  const argv = process.argv
  const send = process.send
  let exit: jest.SpyInstance
  let nextPid: number

  // Executes the real entry with the given environment; main.ts reads everything at import.
  const startEntry = (options: {
    workers?: string
    argv?: string[]
    workerIndex?: string
    primary?: boolean
  }) => {
    process.env = { ...environment, OTEL_ENABLED: 'false', CERT_PATH: '', CERT_KEY_PATH: '' }
    delete process.env.BOXLITE_LISTEN_HOST
    delete process.env.API_CLUSTER_WORKERS
    delete process.env.WORKER_INDEX
    if (options.workers !== undefined) process.env.API_CLUSTER_WORKERS = options.workers
    if (options.workerIndex !== undefined) process.env.WORKER_INDEX = options.workerIndex
    process.argv = options.argv ?? ['node', 'main.js']
    const cluster = clusterMock()
    cluster.isPrimary = options.primary ?? true
    cluster.isWorker = !cluster.isPrimary
    require('./main')
    return cluster
  }

  const startPrimary = (workers: string | undefined) => {
    const cluster = startEntry({ workers })
    return {
      cluster,
      forked: cluster.fork.mock.results.map((result) => result.value as ForkedWorker),
      sigterm: sigtermHandler(),
    }
  }

  beforeEach(() => {
    exit = jest.spyOn(process, 'exit').mockImplementation((() => undefined) as never)
    nextPid = 1000
    const cluster = clusterMock()
    cluster.setupPrimary.mockReset()
    cluster.fork.mockReset()
    cluster.on.mockReset()
    cluster.fork.mockImplementation(() => ({ process: { pid: nextPid++, kill: jest.fn() }, on: jest.fn() }))
    detectCpuQuota().mockReset()
    mockBootstrapApp()
  })

  afterEach(() => {
    process.env = environment
    process.argv = argv
    process.send = send
    process.removeAllListeners('SIGTERM')
    exit.mockRestore()
    jest.resetModules()
  })

  it.each(['0', '1'])('stays single for an explicit API_CLUSTER_WORKERS=%j without probing', async (workers) => {
    const { cluster } = startPrimary(workers)
    await flush()
    expect(cluster.setupPrimary).not.toHaveBeenCalled()
    expect(cluster.fork).not.toHaveBeenCalled()
    expect(detectCpuQuota()).not.toHaveBeenCalled()
    expect(nestFactory().create).toHaveBeenCalledTimes(1)
  })

  it.each(['-1', 'abc', '2.5', '1e1'])('warns and stays single for a malformed API_CLUSTER_WORKERS=%j', async (workers) => {
    const { cluster } = startPrimary(workers)
    await flush()
    expect(cluster.fork).not.toHaveBeenCalled()
    expect(detectCpuQuota()).not.toHaveBeenCalled()
    expect(nestFactory().create).toHaveBeenCalledTimes(1)
    expect(loggerMock().warn.mock.calls[0][0]).toMatch(new RegExp(`^API_CLUSTER_WORKERS=${workers} is not a whole number or auto; .*host=${hostname()}$`))
  })

  it.each([undefined, '', ' '])('probes the cgroup CPU limit by default for API_CLUSTER_WORKERS=%j', (workers) => {
    detectCpuQuota().mockReturnValue({ cpus: 2, source: 'cgroup-v2' })
    const { cluster } = startPrimary(workers)
    expect(detectCpuQuota()).toHaveBeenCalledTimes(1)
    expect(cluster.fork).toHaveBeenCalledTimes(2)
    expect(loggerMock().log.mock.calls.map(([message]) => message)).toEqual([
      'Detected 2 CPU from cgroup-v2 host=' + hostname(),
      'Forked worker 0 pid=1000 host=' + hostname(),
      'Forked worker 1 pid=1001 host=' + hostname(),
    ])
  })

  it('falls back to a single process with a warning when no cgroup CPU limit is readable', async () => {
    detectCpuQuota().mockReturnValue(undefined)
    const { cluster } = startPrimary(undefined)
    await flush()
    expect(cluster.fork).not.toHaveBeenCalled()
    expect(nestFactory().create).toHaveBeenCalledTimes(1)
    expect(loggerMock().warn.mock.calls[0][0]).toBe(
      `API_CLUSTER_WORKERS=auto: no cgroup CPU limit is readable; running a single process host=${hostname()}`,
    )
  })

  it('forks one worker per configured count with a stable index', () => {
    const listenersBefore = process.listeners('SIGTERM').length
    const { cluster } = startPrimary('2')
    expect(cluster.setupPrimary).toHaveBeenCalledTimes(1)
    expect(cluster.fork.mock.calls).toEqual([
      [{ WORKER_INDEX: '0', NODE_APP_INSTANCE: '0', WORKER_COUNT: '2' }],
      [{ WORKER_INDEX: '1', NODE_APP_INSTANCE: '1', WORKER_COUNT: '2' }],
    ])
    expect(process.listeners('SIGTERM')).toHaveLength(listenersBefore + 1)
    expect(cluster.on.mock.calls.map(([event]) => event)).toContain('exit')
    expect(nestFactory().create).not.toHaveBeenCalled()
  })

  it('honours any explicit count above the vCPU pairing', () => {
    const { cluster } = startPrimary('3')
    expect(cluster.fork).toHaveBeenCalledTimes(3)
    expect(cluster.fork.mock.calls[2][0]).toEqual({ WORKER_INDEX: '2', NODE_APP_INSTANCE: '2', WORKER_COUNT: '3' })
  })

  it('accepts an explicit auto and ignores surrounding whitespace', () => {
    detectCpuQuota().mockReturnValue({ cpus: 2, source: 'cgroup-v1' })
    const { cluster } = startPrimary(' auto ')
    expect(detectCpuQuota()).toHaveBeenCalledTimes(1)
    expect(cluster.fork).toHaveBeenCalledTimes(2)
    expect(loggerMock().log.mock.calls[0][0]).toBe('Detected 2 CPU from cgroup-v1 host=' + hostname())
  })

  it('stays single for auto on a one-CPU cgroup', async () => {
    detectCpuQuota().mockReturnValue({ cpus: 1, source: 'cgroup-v1' })
    const { cluster } = startPrimary('auto')
    await flush()
    expect(cluster.fork).not.toHaveBeenCalled()
  })

  it.each([
    { flags: ['--migration-run'] },
    { flags: ['--migration-revert'] },
    { flags: ['--create-admin-api-key', 'ops'] },
  ])('never forks for CLI mode $flags', async ({ flags }) => {
    const cli = startEntry({ workers: '2', argv: ['node', 'main.js', ...flags] })
    await flush()
    expect(exit).toHaveBeenCalledWith(0)
    expect(cli.fork).not.toHaveBeenCalled()
    expect(cli.setupPrimary).not.toHaveBeenCalled()
    expect(detectCpuQuota()).not.toHaveBeenCalled()
    expect(nestFactory().create).toHaveBeenCalledTimes(1)
  })

  it('runs bootstrap inside a worker and reports ready instead of forking', async () => {
    process.send = jest.fn() as never
    const { listen } = mockBootstrapApp()
    const cluster = startEntry({ workers: '2', workerIndex: '1', primary: false })
    await flush()
    expect(cluster.fork).not.toHaveBeenCalled()
    expect(listen).toHaveBeenCalledWith(3300, '0.0.0.0')
    expect(process.send).toHaveBeenCalledWith('ready')
  })

  it('forwards SIGTERM to every worker, does not respawn, and exits once all have', () => {
    const { cluster, forked, sigterm } = startPrimary('2')
    sigterm()
    for (const worker of forked) expect(worker.process.kill).toHaveBeenCalledWith('SIGTERM')
    exitHandler(cluster)(forked[0], null, 'SIGTERM')
    expect(cluster.fork).toHaveBeenCalledTimes(2)
    expect(exit).not.toHaveBeenCalled()
    expect(loggerMock().error).not.toHaveBeenCalled()
    exitHandler(cluster)(forked[1], null, 'SIGTERM')
    expect(exit).toHaveBeenCalledTimes(1)
    expect(exit).toHaveBeenCalledWith(0)
  })

  it('restarts the container instead of respawning when a worker dies outside shutdown', () => {
    const { cluster, forked } = startPrimary('2')
    exitHandler(cluster)(forked[1], 1, null)
    expect(loggerMock().error.mock.calls[0][0]).toMatch(
      /Worker 1 exited code=1 signal=null; restarting container host=/,
    )
    expect(loggerMock().error.mock.calls[0][1]).toBe('ClusterPrimary')
    expect(exit).toHaveBeenCalledTimes(1)
    expect(exit).toHaveBeenCalledWith(1)
    expect(cluster.fork).toHaveBeenCalledTimes(2)
  })

  it('ignores exit events for workers it did not fork', () => {
    const { cluster } = startPrimary('2')
    exitHandler(cluster)({ process: { pid: 4242, kill: jest.fn() }, on: jest.fn() }, 1, null)
    expect(cluster.fork).toHaveBeenCalledTimes(2)
    expect(exit).not.toHaveBeenCalled()
  })

  it('logs the worker process error with its stack and restarts the container', () => {
    const { forked } = startPrimary('2')
    const onError = registeredHandler(forked[0].on.mock.calls, 'error') as (err: Error) => void
    onError(new Error('channel closed'))
    expect(loggerMock().error.mock.calls[0]).toEqual([
      'Worker 0 process error host=' + hostname(),
      expect.stringMatching(/^Error: channel closed\n\s+at /),
      'ClusterPrimary',
    ])
    expect(exit).toHaveBeenCalledTimes(1)
    expect(exit).toHaveBeenCalledWith(1)
  })

  describe('dashboard placeholder rewrite under cluster', () => {
    const rewrite = (workerIndex: string | undefined) => {
      const { listen } = mockBootstrapApp({ production: true, dashboardBaseApiUrl: 'https://api.example.test' })
      const cluster = startEntry({ workers: '2', workerIndex, primary: false })
      return { cluster, listen, done: flush() }
    }

    it.each([undefined, '0'])('rewrites the bundle when WORKER_INDEX=%j', async (workerIndex) => {
      const { done } = rewrite(workerIndex)
      await done
      expect(fsMock().writeFileSync).toHaveBeenCalledTimes(1)
      expect(fsMock().writeFileSync).toHaveBeenCalledWith(
        expect.stringMatching(/dashboard\/index\.html$/),
        '<script src="https://api.example.test/main.js"></script>',
      )
    })

    it('leaves the bundle to worker 0 while still listening from worker 1', async () => {
      const { cluster, listen, done } = rewrite('1')
      await done
      expect(fsMock().writeFileSync).not.toHaveBeenCalled()
      expect(listen).toHaveBeenCalledWith(3300, '0.0.0.0')
      expect(cluster.fork).not.toHaveBeenCalled()
    })
  })
})
