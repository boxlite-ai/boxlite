/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { spawn, type ChildProcess } from 'node:child_process'
import { writeSync } from 'node:fs'
import cluster, { type Worker } from 'node:cluster'
import { hostname } from 'node:os'
import type { ClusterConfig } from './cluster-config'

/**
 * The cluster primary. It only supervises: one init child for migrations, N
 * forked workers, the release handshake, the heartbeat and ready watchdogs,
 * and the shutdown sequence. It loads no application module — no Nest, no
 * database pool, no Redis client, no Kafka consumer, no OTEL exporter — so
 * the container pays for none of that a second time.
 *
 * This module intentionally imports nothing but Node builtins. Everything it
 * loads statically is loaded in every role, and the process-model tests run
 * this exact file inside forked children without the application on their
 * module path.
 */

const CONTEXT = 'ClusterPrimary'

/**
 * Lifecycle lines go out through synchronous writes: the primary follows most
 * of them with `process.exit`, and a piped stdout would otherwise truncate the
 * line that explains the exit — in the test harness and on Cloud Run alike.
 */
const write = (fd: number, message: string): void => {
  try {
    writeSync(fd, `${CONTEXT}: ${message}\n`)
  } catch {
    // A closed stdout must never turn a lifecycle event into a crash.
  }
}

/** Every lifecycle line ends with `host=` so lines from one instance group in a plain grep. */
const log = (message: string): void => write(1, message)
const error = (message: string): void => write(2, message)

/** The IPC protocol between the primary and its workers. */
type WorkerMessage = { type: 'awaiting-release' } | { type: 'release-ack' } | { type: 'ready' } | { type: 'heartbeat' }

/** And the one message going the other way. */
type PrimaryMessage = { type: 'release' }

const isWorkerMessage = (message: unknown): message is WorkerMessage =>
  typeof message === 'object' && message !== null && typeof (message as { type?: unknown }).type === 'string'

export async function runPrimary(config: ClusterConfig): Promise<void> {
  const host = hostname()
  const workers = new Map<number, Worker>()
  const awaitingRelease = new Set<number>()
  const releaseSentAt = new Map<number, number>()
  const acknowledged = new Set<number>()
  const readyWorkers = new Set<number>()
  const lastHeartbeat = new Map<number, number>()
  const releaseIntervals = new Map<number, NodeJS.Timeout>()
  const releaseWaiters = new Map<number, () => void>()
  let sweeper: NodeJS.Timeout | undefined
  let initTimeout: NodeJS.Timeout | undefined
  let init: ChildProcess | null = null
  let initSucceeded: boolean
  let shuttingDown = false
  let sigtermAt: number | undefined

  const fail = (reason: string): void => {
    if (shuttingDown) return
    error(`${reason}; restarting container host=${host}`)
    // The platform reclaims the whole container, but an explicit sweep keeps
    // local debug runs and the process-model tests from leaking children —
    // including an init child still in the middle of its migrations.
    if (init !== null && init.exitCode === null && init.signalCode === null) init.kill('SIGKILL')
    for (const worker of workers.values()) {
      if (worker.process.exitCode === null && worker.process.signalCode === null) worker.process.kill('SIGKILL')
    }
    process.exit(1)
  }

  const stopReleaseResend = (index: number): void => {
    const interval = releaseIntervals.get(index)
    if (interval !== undefined) clearInterval(interval)
    releaseIntervals.delete(index)
  }

  const forget = (index: number): void => {
    stopReleaseResend(index)
    awaitingRelease.delete(index)
    releaseSentAt.delete(index)
    readyWorkers.delete(index)
    lastHeartbeat.delete(index)
    releaseWaiters.get(index)?.()
    releaseWaiters.delete(index)
  }

  /** Sends one worker its release and starts the re-send-until-ack loop. */
  const dispatchRelease = (worker: Worker, index: number): void => {
    if (releaseSentAt.has(index) || shuttingDown) return
    releaseSentAt.set(index, Date.now())
    // The worker registers its IPC listener just before sending
    // awaiting-release, so the first release already has a receiver; the
    // re-send covers a worker that misses it anyway, because Node's IPC does
    // not buffer a message delivered while the receiver is still loading.
    const send = (): void => {
      if (worker.isConnected()) worker.send({ type: 'release' } satisfies PrimaryMessage)
    }
    send()
    releaseIntervals.set(
      index,
      setInterval(() => {
        if (!acknowledged.has(index)) send()
      }, 1_000),
    )
    releaseWaiters.get(index)?.()
    releaseWaiters.delete(index)
  }

  const onWorkerExit = (worker: Worker, code: number | null, signal: string | null): void => {
    const index = [...workers].find(([, entry]) => entry === worker)?.[0]
    if (index === undefined) return
    workers.delete(index)
    forget(index)
    if (shuttingDown) {
      if (workers.size === 0) {
        log(`All workers exited in ${((Date.now() - (sigtermAt ?? Date.now())) / 1000).toFixed(1)}s host=${host}`)
        process.exit(0)
      }
      return
    }
    fail(`worker ${index} exited code=${code} signal=${signal}`)
  }

  const beginShutdown = (): void => {
    if (shuttingDown) return
    shuttingDown = true
    sigtermAt = Date.now()
    if (sweeper !== undefined) clearInterval(sweeper)
    log(`SIGTERM; draining host=${host}`)
    if (init !== null && init.exitCode === null && init.signalCode === null) init.kill('SIGTERM')
    for (const worker of workers.values()) {
      if (worker.process.exitCode === null && worker.process.signalCode === null) worker.process.kill('SIGTERM')
    }
    // The platform SIGKILLs the container 10 s after SIGTERM; the grace must
    // end before that, and whatever is still running at this point is not a
    // graceful exit any more.
    setTimeout(() => {
      for (const worker of workers.values()) {
        if (worker.process.exitCode === null && worker.process.signalCode === null) worker.process.kill('SIGKILL')
      }
      process.exit(0)
    }, config.shutdownGraceMs)
  }

  // Listeners and signal handlers go on before the first await: a worker that
  // dies during the init phase must take the container down through this same
  // path, and SIGTERM must be honoured from the very first millisecond.
  cluster.on('exit', (worker, code, signal) => onWorkerExit(worker, code, signal))
  process.once('SIGTERM', () => beginShutdown())
  process.once('SIGINT', () => beginShutdown())
  // With no init child there is nothing to wait for; otherwise releases wait
  // for the migration child to have exited cleanly.
  initSucceeded = !config.migrate

  // Explicit rather than the default, so the scheduling policy never depends
  // on a platform default changing underneath the distribution algorithm.
  cluster.schedulingPolicy = cluster.SCHED_RR
  cluster.setupPrimary({
    execArgv:
      config.heapMb !== undefined ? [...process.execArgv, `--max-old-space-size=${config.heapMb}`] : process.execArgv,
  })
  log(
    `mode=cluster cpu=${config.cpus ?? '-'} source=${config.cpuSource} memMiB=${config.memMiB ?? '-'} ` +
      `workers=${config.workers} heapCapMiB=${config.heapMb ?? '-'} host=${host}`,
  )

  // One init child, one migration pass. `--migration-run` is the existing CLI
  // path: a full Nest bootstrap that executes the pending migrations and
  // exits. Workers stay unreleased until it has succeeded, so none of them
  // touches the database before the schema is current.
  if (config.migrate) {
    init = spawn(process.execPath, [process.argv[1], '--migration-run'], {
      env: { ...process.env, RUN_MIGRATIONS: 'false' },
      stdio: 'inherit',
    })
    initTimeout = setTimeout(() => {
      error(`init timed out after ${config.initTimeoutMs / 1000}s host=${host}`)
      init?.kill('SIGKILL')
    }, config.initTimeoutMs)
    init.once('exit', () => clearTimeout(initTimeout))
  }

  for (let index = 0; index < config.workers; index++) {
    const env: NodeJS.ProcessEnv = {
      ...process.env,
      WORKER_INDEX: String(index),
      WORKER_COUNT: String(config.workers),
      NODE_APP_INSTANCE: String(index),
      RUN_MIGRATIONS: 'false',
      // `@Cron` jobs hold Redis locks; every worker holding them again only
      // multiplies the contention, so they stay on worker 0.
      ...(index >= 1 ? { DISABLE_CRON_JOBS: 'true' } : {}),
    }
    const worker = cluster.fork(env)
    workers.set(index, worker)
    worker.on('message', (message: unknown) => {
      if (!isWorkerMessage(message)) return
      switch (message.type) {
        case 'awaiting-release':
          // The release itself only goes out once the init child has
          // succeeded; a worker that announces itself during migrations is
          // held until then, so nothing touches the database before the
          // schema is current.
          if (!awaitingRelease.has(index)) {
            awaitingRelease.add(index)
            if (initSucceeded) dispatchRelease(worker, index)
          }
          break
        case 'release-ack':
          acknowledged.add(index)
          stopReleaseResend(index)
          break
        case 'ready':
          acknowledged.add(index)
          stopReleaseResend(index)
          readyWorkers.add(index)
          lastHeartbeat.set(index, Date.now())
          break
        case 'heartbeat':
          lastHeartbeat.set(index, Date.now())
          break
      }
    })
    // cluster forwards the child process's own error events (spawn failure,
    // IPC channel errors) onto the Worker.
    worker.on('error', (err: Error) => fail(`worker ${index} process error: ${err.stack ?? err.message}`))
    log(`Forked worker ${index}/${config.workers} pid=${worker.process.pid} host=${host}`)
  }

  if (init !== null) {
    const child = init
    const outcome = await new Promise<{ code: number | null; signal: string | null }>((resolve) =>
      child.once('exit', (code, signal) => resolve({ code, signal })),
    )
    if (outcome.code !== 0) {
      if (!shuttingDown) fail(`init exited code=${outcome.code ?? '-'} signal=${outcome.signal ?? '-'}`)
      return
    }
    initSucceeded = true
    log(`init exited code=0 host=${host}`)
    // Workers that announced themselves while migrations ran get their
    // release now; later arrivals are dispatched as they announce.
    for (const [index, worker] of workers) {
      if (awaitingRelease.has(index)) dispatchRelease(worker, index)
    }
  }

  // RunPrimary's own work ends here: from now on the sweeper below holds the
  // process alive, and every exit path is an explicit `process.exit`.
  if ([...workers.keys()].some((index) => !releaseSentAt.has(index))) {
    await Promise.all(
      [...workers.keys()]
        .filter((index) => !releaseSentAt.has(index))
        .map(
          (index) =>
            new Promise<void>((resolve) => {
              releaseWaiters.set(index, resolve)
            }),
        ),
    )
  }

  // Heartbeats prove the event loop answers; readiness proves the worker
  // serves. A worker stuck inside an await during its bootstrap heartbeats
  // happily and never listens, and without the ready watchdog the instance
  // would run at (N−1)/N capacity with every probe answered by its peers.
  if (!shuttingDown) {
    sweeper = setInterval(() => {
      const now = Date.now()
      for (const [index, at] of releaseSentAt) {
        if (readyWorkers.has(index)) {
          const stale = now - (lastHeartbeat.get(index) ?? at)
          if (stale > config.heartbeatTimeoutMs) {
            fail(`worker ${index} heartbeat stale ${Math.round(stale / 1000)}s`)
            return
          }
        } else if (now - at > config.readyTimeoutMs) {
          fail(`worker ${index} not ready after ${config.readyTimeoutMs / 1000}s`)
          return
        }
      }
    }, 1_000)
  }
}
