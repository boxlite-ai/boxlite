/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { spawn, type ChildProcess } from 'node:child_process'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { ModuleKind, ScriptTarget, transpileModule, type CompilerOptions } from 'typescript'

/**
 * Process-model tests: real `cluster.fork`, with real `primary.ts` and real
 * `worker.ts` running inside forked children and the application replaced by
 * a fixture bootstrap. Everything the cluster modules load statically is a
 * Node builtin, so the sources compile file-for-file into a temp directory
 * and the fixture requires the production code, not a copy of it.
 */

jest.setTimeout(30_000)

const SOURCES: [string, string][] = [
  ['cluster/cluster-config.ts', join(__dirname, 'cluster-config.ts')],
  ['cluster/cgroup-limits.util.ts', join(__dirname, 'cgroup-limits.util.ts')],
  ['cluster/primary.ts', join(__dirname, 'primary.ts')],
  ['cluster/worker.ts', join(__dirname, 'worker.ts')],
  ['config/pool-budget.ts', join(__dirname, '../config/pool-budget.ts')],
]

const FIXTURE = `'use strict'
const cluster = require('node:cluster')
const { resolveClusterConfig } = require('./cluster/cluster-config.js')

// Production constants stay in code; these overrides exist so a test can watch
// a watchdog fire inside seconds instead of minutes.
const TEST_TUNING = {
  heartbeatIntervalMs: 250,
  heartbeatTimeoutMs: Number(process.env.TEST_HEARTBEAT_TIMEOUT_MS || 30000),
  readyTimeoutMs: Number(process.env.TEST_READY_TIMEOUT_MS || 30000),
  initTimeoutMs: Number(process.env.TEST_INIT_TIMEOUT_MS || 10000),
  shutdownGraceMs: Number(process.env.TEST_SHUTDOWN_GRACE_MS || 4000),
  workerDrainMs: Number(process.env.TEST_WORKER_DRAIN_MS || 1500),
}

// The init child: the real primary spawns "node <entry> --migration-run", so
// the fixture plays the migration CLI and can fail or hang on command.
if (process.argv.includes('--migration-run')) {
  const mode = process.env.INIT_MODE
  if (mode === 'fail') process.exit(1)
  if (mode === 'hang') {
    setInterval(() => {}, 1000)
    return
  }
  process.exit(0)
}

if (cluster.isWorker) {
  // The worker's lifecycle overrides must match the primary's, or the drain
  // deadline (a 6 s production constant here) would lose the race against the
  // primary's shortened grace.
  const workerConfig = { ...resolveClusterConfig(process.env), ...TEST_TUNING }
  const scenario = process.env.WORKER_SCENARIO || 'ok'
  if (scenario === 'crash') process.exit(1)
  if (scenario === 'drop-first-release') {
    // Swallows the first release without acknowledging it. Only a primary
    // that re-sends until confirmed ever gets this worker to serve.
    let releases = 0
    process.on('message', (message) => {
      if (!message || message.type !== 'release') return
      releases += 1
      if (releases < 2) return
      process.send({ type: 'release-ack' })
      console.log('WORKER_READY index=' + process.env.WORKER_INDEX)
    })
    process.send({ type: 'awaiting-release' })
    return
  }
  if (scenario === 'late-release') {
    // Simulates the module load that runs before the handshake: the primary
    // must have sent nothing into this window, and must still release once
    // awaiting-release arrives.
    setTimeout(() => {
      const { runWorker } = require('./cluster/worker.js')
      const fakeBootstrap = require('./fake-bootstrap.js')
      runWorker(workerConfig, {
        bootstrap: () => fakeBootstrap('ok'),
      })
    }, 1200)
    return
  }
  const { runWorker } = require('./cluster/worker.js')
  const fakeBootstrap = require('./fake-bootstrap.js')
  runWorker(workerConfig, {
    bootstrap: () => fakeBootstrap(scenario),
  })
  return
}

const config = resolveClusterConfig(process.env)
require('./cluster/primary.js').runPrimary({
  ...config,
  ...TEST_TUNING,
  workers: Number(process.env.TEST_WORKERS || config.workers),
})
`

const FAKE_BOOTSTRAP = `'use strict'
const http = require('node:http')
let currentServer = undefined

module.exports.server = () => currentServer

module.exports = async function bootstrap(scenario) {
  if (scenario === 'ready-hang') {
    // Released and heartbeating, but never ready: only the ready watchdog
    // can catch this worker.
    console.log('WORKER_LOADED index=' + process.env.WORKER_INDEX)
    return
  }
  if (scenario === 'freeze') {
    // Reports ready, then jams its event loop: the IPC heartbeats stop while
    // the process is still alive.
    process.send({ type: 'ready' })
    console.log('WORKER_READY index=' + process.env.WORKER_INDEX)
    const stop = Date.now() + 15000
    while (Date.now() < stop) {}
    return
  }
  // A real server with a delay parameter, so a parent can hold one request in
  // flight across SIGTERM. Returned to the worker role as its HTTP server,
  // which is what the drain deadline cuts.
  currentServer = http.createServer((req, res) => {
    const delay = Number(new URL(req.url, 'http://x').searchParams.get('delay') || 0)
    setTimeout(() => {
      res.writeHead(200, { 'content-length': 2 })
      res.end('ok')
    }, delay)
  })
  await new Promise((resolve) => currentServer.listen(0, '127.0.0.1', resolve))
  console.log('WORKER_LISTENING port=' + currentServer.address().port)
  // Nest's shutdown hook closes the server; the drain deadline then cuts the
  // connections that went idle after it.
  process.on('SIGTERM', () => currentServer.close())
  process.send({ type: 'ready' })
  console.log('WORKER_READY index=' + process.env.WORKER_INDEX)
  return currentServer
}
`

const compilerOptions: CompilerOptions = {
  module: ModuleKind.CommonJS,
  target: ScriptTarget.ES2022,
  esModuleInterop: true,
}

let directory: string

beforeAll(() => {
  directory = mkdtempSync(join(tmpdir(), 'boxlite-cluster-process-'))
  for (const [name, source] of SOURCES) {
    const target = join(directory, name.replace(/\.ts$/, '.js'))
    mkdirSync(dirname(target), { recursive: true })
    writeFileSync(target, transpileModule(readFileSync(source, 'utf8'), { compilerOptions }).outputText)
  }
  writeFileSync(join(directory, 'fixture.js'), FIXTURE)
  writeFileSync(join(directory, 'fake-bootstrap.js'), FAKE_BOOTSTRAP)
})

afterAll(() => {
  rmSync(directory, { recursive: true, force: true })
})

interface ExitResult {
  code: number | null
  stdout: string
  elapsedMs: number
}

function spawnFixture(env: Record<string, string | undefined>): ChildProcess {
  return spawn(process.execPath, [join(directory, 'fixture.js')], {
    env: { ...process.env, NODE_ENV: 'production', API_CLUSTER_WORKERS: '2', ...env },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
}

const collect = (child: ChildProcess): { output: string } => {
  const state = { output: '' }
  child.stdout.on('data', (chunk: Buffer) => {
    state.output += chunk
  })
  child.stderr.on('data', (chunk: Buffer) => {
    state.output += chunk
  })
  return {
    get output() {
      return state.output
    },
  }
}

function waitForExit(child: ChildProcess, timeoutMs = 25_000): Promise<{ code: number | null; signal: string | null }> {
  return new Promise((resolve, reject) => {
    const timeout = setTimeout(() => {
      child.kill('SIGKILL')
      reject(new Error(`fixture did not exit within ${timeoutMs}ms`))
    }, timeoutMs)
    child.once('exit', (code, signal) => {
      clearTimeout(timeout)
      resolve({ code, signal })
    })
  })
}

function waitForLine(output: () => string, pattern: RegExp, timeoutMs = 15_000): Promise<RegExpExecArray> {
  return new Promise((resolve, reject) => {
    const startedAt = Date.now()
    const poll = setInterval(() => {
      const match = pattern.exec(output())
      if (match) {
        clearInterval(poll)
        resolve(match)
      } else if (Date.now() - startedAt > timeoutMs) {
        clearInterval(poll)
        reject(new Error(`line matching ${pattern} never appeared; output:\n${output()}`))
      }
    }, 50)
  })
}

async function runToExit(env: Record<string, string | undefined>): Promise<ExitResult> {
  const child = spawnFixture(env)
  const output = collect(child)
  const startedAt = Date.now()
  const { code } = await waitForExit(child)
  return { code, stdout: output.output, elapsedMs: Date.now() - startedAt }
}

/** SIGTERMs the primary once the worker reports ready, then waits for the exit. */
async function sigtermAfterReady(env: Record<string, string | undefined>): Promise<ExitResult> {
  const child = spawnFixture(env)
  const output = collect(child)
  await waitForLine(() => output.output, /WORKER_READY/)
  const startedAt = Date.now()
  child.kill('SIGTERM')
  const { code } = await waitForExit(child)
  return { code, stdout: output.output, elapsedMs: Date.now() - startedAt }
}

// No migration init child in these scenarios: production without RUN_MIGRATIONS.
const base: Record<string, string | undefined> = { RUN_MIGRATIONS: undefined, TEST_WORKERS: '1' }

describe('cluster process model', () => {
  it('takes the whole container down when a worker crashes outside shutdown', async () => {
    const result = await runToExit({ ...base, TEST_WORKERS: '2', WORKER_SCENARIO: 'crash' })
    expect(result.code).toBe(1)
    expect(result.stdout).toMatch(/worker [01] exited code=1/)
    expect(result.elapsedMs).toBeLessThan(15_000)
  })

  it('releases a worker whose handshake arrives seconds after the fork', async () => {
    const result = await sigtermAfterReady({ ...base, WORKER_SCENARIO: 'late-release' })
    expect(result.code).toBe(0)
    // §11: the primary announces the derivation on one line.
    expect(result.stdout).toMatch(/mode=cluster cpu=- source=explicit memMiB=\S+ workers=1 heapCapMiB=\S+ host=\S+/)
    expect(result.stdout).toMatch(/Forked worker 0\/1 pid=/)
    expect(result.stdout).toMatch(/All workers exited in \d/)
  })

  it('re-sends release until the worker confirms, however late the ack is', async () => {
    const result = await sigtermAfterReady({ ...base, WORKER_SCENARIO: 'drop-first-release' })
    expect(result.code).toBe(0)
    expect(result.stdout).toMatch(/All workers exited in \d/)
  })

  it('exits non-zero when the migration init child fails', async () => {
    const result = await runToExit({ ...base, RUN_MIGRATIONS: 'true', INIT_MODE: 'fail' })
    expect(result.code).toBe(1)
    expect(result.stdout).toMatch(/init exited code=1/)
  })

  it('exits non-zero when the migration init child hangs past the deadline', async () => {
    const result = await runToExit({ ...base, RUN_MIGRATIONS: 'true', INIT_MODE: 'hang', TEST_INIT_TIMEOUT_MS: '800' })
    expect(result.code).toBe(1)
    expect(result.stdout).toMatch(/init timed out after 0\.8s/)
  })

  it('holds workers until the migration init child exits cleanly, then releases them', async () => {
    // The production hot path with RUN_MIGRATIONS=true: nothing may listen or
    // report ready before the schema is current, and the released worker
    // serves and drains like any other.
    const child = spawnFixture({ ...base, RUN_MIGRATIONS: 'true' })
    const output = collect(child)
    await waitForLine(() => output.output, /WORKER_READY/)
    const initDone = output.output.indexOf('init exited code=0')
    const ready = output.output.indexOf('WORKER_READY')
    expect(initDone).toBeGreaterThanOrEqual(0)
    expect(ready).toBeGreaterThan(initDone)
    expect(output.output).not.toMatch(/not ready after/)
    child.kill('SIGTERM')
    const { code } = await waitForExit(child)
    expect(code).toBe(0)
    expect(output.output).toMatch(/All workers exited in \d/)
  })

  it('exits non-zero when a released worker never reports ready', async () => {
    const result = await runToExit({ ...base, WORKER_SCENARIO: 'ready-hang', TEST_READY_TIMEOUT_MS: '2000' })
    expect(result.code).toBe(1)
    expect(result.stdout).toMatch(/not ready after 2s/)
  })

  it('exits non-zero when a ready worker stops answering heartbeats', async () => {
    const result = await runToExit({ ...base, WORKER_SCENARIO: 'freeze', TEST_HEARTBEAT_TIMEOUT_MS: '1500' })
    expect(result.code).toBe(1)
    expect(result.stdout).toMatch(/heartbeat stale [23]s/)
  })

  it('lets an in-flight request finish on SIGTERM and exits 0', async () => {
    const http = require('node:http') as typeof import('node:http')
    const child = spawnFixture({
      ...base,
      WORKER_SCENARIO: 'inflight',
      TEST_SHUTDOWN_GRACE_MS: '4000',
      TEST_WORKER_DRAIN_MS: '1200',
    })
    const output = collect(child)
    const match = await waitForLine(() => output.output, /WORKER_LISTENING port=(\d+)/)
    const port = Number(match[1])
    const agent = new http.Agent({ keepAlive: true })
    const requestStartedAt = Date.now()
    // The request holds a delay of 500 ms: it is in flight across SIGTERM
    // (t≈100 ms) and ends before the drain deadline (t≈1300 ms) — exactly the
    // "went idle after close()" window. The fixture's own server.close() only
    // cuts connections idle at SIGTERM, so the socket close below can only
    // come from the worker's drain-deadline closeAllConnections().
    const inFlight = new Promise<{ body: string; socketClosedAt: () => number | null }>((resolve, reject) => {
      const request = http.request({ host: '127.0.0.1', port, path: '/?delay=500', agent }, (res) => {
        let body = ''
        res.on('data', (chunk: Buffer) => {
          body += chunk
        })
        let socketClosedAt: number | null = null
        request.socket?.once('close', () => {
          socketClosedAt = Date.now()
        })
        res.on('end', () => resolve({ body, socketClosedAt: () => socketClosedAt }))
      })
      request.on('error', reject)
      request.end()
      // SIGTERM while the request is still in flight.
      setTimeout(() => child.kill('SIGTERM'), 100)
    })
    const response = await inFlight
    await new Promise<void>((resolve, reject) => {
      const timeout = setTimeout(() => reject(new Error('the idle keep-alive socket was never cut')), 8_000)
      const poll = setInterval(() => {
        if (response.socketClosedAt() !== null) {
          clearTimeout(timeout)
          clearInterval(poll)
          resolve()
        }
      }, 50)
    })
    const { code, signal } = await waitForExit(child)
    agent.destroy()
    expect(response.body).toBe('ok')
    expect(response.socketClosedAt()).not.toBeNull()
    expect(response.socketClosedAt() as number).toBeGreaterThan(requestStartedAt)
    expect(code).toBe(0)
    expect(signal).toBeNull()
    expect(output.output).toMatch(/All workers exited in \d/)
  }, 30_000)
})
