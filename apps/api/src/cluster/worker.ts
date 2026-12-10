/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { Server } from 'node:http'
import type { ClusterConfig } from './cluster-config'

/**
 * The worker role: the same full application a single process runs, plus an
 * identity. The application loads while the init child runs its migrations —
 * module loading has no side effects that touch the database — but it is
 * started only after the release handshake is in flight, so the process never
 * boots Nest before the primary has confirmed the schema is current.
 *
 * Like `primary.ts`, this file imports nothing but Node builtins, so the
 * process-model tests can run it in forked children with the application
 * replaced by a fixture.
 */

export interface WorkerDeps {
  /**
   * Runs the application and returns its HTTP server, for the drain
   * deadline. Defaults to the real `bootstrap()`.
   */
  bootstrap?: () => Promise<Server | undefined>
  /** Pre-empts loading `bootstrap.ts`; tests inject `bootstrap` instead. */
  loadApplication?: () => Promise<void>
}

const isMessage = (message: unknown, type: string): boolean =>
  typeof message === 'object' && message !== null && (message as { type?: unknown }).type === type

export async function runWorker(config: ClusterConfig, deps: WorkerDeps = {}): Promise<void> {
  const bootstrap = deps.bootstrap ?? defaultBootstrap
  let server: Server | undefined
  let heartbeat: NodeJS.Timeout | undefined
  let shuttingDown = false

  const drain = (): void => {
    shuttingDown = true
    if (heartbeat !== undefined) clearInterval(heartbeat)
    // Nest's shutdown hook closes the connections that were idle when it ran,
    // but not the ones that go idle after finishing an in-flight request — and
    // with a 65-minute keep-alive they would outlive the platform's SIGKILL
    // window. The drain deadline cuts them, and with them the workers that
    // are only still alive because of them.
    setTimeout(() => {
      server?.closeAllConnections()
      setTimeout(() => process.exit(0), 500).unref()
    }, config.workerDrainMs).unref()
  }

  // Every listener goes on before the first await, and the release
  // notification goes out only once its receiver exists: Node's IPC does not
  // buffer a message sent to a worker that has not registered a listener yet,
  // which is the entire reason the handshake exists.
  process.on('disconnect', () => process.exit(shuttingDown ? 0 : 1))
  process.on('SIGTERM', drain)
  let released = false
  const release = new Promise<void>((ok) => {
    process.on('message', (message: unknown) => {
      if (!released && isMessage(message, 'release')) {
        released = true
        process.send?.({ type: 'release-ack' })
        ok()
      }
    })
  })
  if (process.connected) process.send?.({ type: 'awaiting-release' })

  // The application's modules load while the init child migrates; the import
  // is awaited only after the release, never before the handshake exists.
  // Tests inject `bootstrap` and skip the real module load entirely.
  const loading = deps.loadApplication ?? (deps.bootstrap !== undefined ? noop : preloadApplication)
  const loaded = loading()

  await release

  // SIGTERM may land during the handshake or the bootstrap below. The drain
  // deadline would cut whatever this boot opens anyway, so skip the boot
  // instead of opening a pool just to close it six seconds later.
  if (shuttingDown) return

  heartbeat = setInterval(() => process.send?.({ type: 'heartbeat' }), config.heartbeatIntervalMs)
  await loaded
  server = await bootstrap()
}

async function preloadApplication(): Promise<void> {
  await import('../bootstrap.js')
}

function noop(): Promise<void> {
  return Promise.resolve()
}

async function defaultBootstrap(): Promise<Server | undefined> {
  const { bootstrap } = await import('../bootstrap.js')
  return bootstrap()
}
