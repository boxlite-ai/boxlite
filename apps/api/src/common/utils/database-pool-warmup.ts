/*
 * SPDX-License-Identifier: AGPL-3.0-only
 * Copyright (c) 2026 BoxLite AI
 */

import { Injectable, Logger, OnApplicationBootstrap, OnApplicationShutdown } from '@nestjs/common'
import { InjectDataSource } from '@nestjs/typeorm'
import type { DataSource } from 'typeorm'
import type { DatabasePoolSettings } from '../../config/configuration'
import type { TypedConfigService } from '../../config/typed-config.service'

/** How long bootstrap waits for the pool to fill before it listens anyway. */
export const POOL_WARMUP_TIMEOUT_MS = 30_000
/**
 * How long a connection gets to answer `SELECT 1` before it is discarded. It
 * is shorter than the connect timeout on purpose: a ping round holds every
 * idle connection, and a request arriving meanwhile waits for that round.
 */
export const PROBE_TIMEOUT_MS = 2_000
/**
 * Idle time before the kernel probes a pooled socket. It sits below the
 * shortest connection-tracking timeout on the network path (350 seconds on
 * current AWS instance types), where a longer-idle flow is forgotten and its
 * replies are dropped.
 */
export const TCP_KEEPALIVE_IDLE_MS = 60_000
/** Connections a fill opens at once. */
const CONCURRENCY = 5
const TICK_MS = 10_000

type PoolClient = {
  connection?: { stream?: { destroy: () => void } }
  query: (config: { text: string; query_timeout: number }) => Promise<unknown>
  release: (err?: Error | boolean) => void
  on: (event: 'error', listener: (error: Error) => void) => unknown
  removeListener: (event: 'error', listener: (error: Error) => void) => unknown
}

type Pool = {
  totalCount: number
  idleCount: number
  waitingCount: number
  connect: () => Promise<PoolClient>
}

type PoolSettings = DatabasePoolSettings & { connectionTimeoutMillis: number }

/**
 * What TypeORM hands pg-pool as `extra`. TCP keepalive joins only under the
 * aggressive warmup: only then do connections outlive the idle timeout. With
 * the switch off, only the four pool knobs are passed.
 */
export function poolClientOptions(pool: PoolSettings) {
  return {
    max: pool.max,
    min: pool.min,
    idleTimeoutMillis: pool.idleTimeoutMillis,
    connectionTimeoutMillis: pool.connectionTimeoutMillis,
    ...(pool.warmup.enabled ? { keepAlive: true, keepAliveInitialDelayMillis: TCP_KEEPALIVE_IDLE_MS } : {}),
  }
}

/**
 * Holds the PostgreSQL pool at its ceiling under `DB_POOL_AGGRESSIVE_WARMUP_ENABLED`:
 * fills it before the server listens, replaces connections the database or the
 * network drops, and proves the idle ones still answer. With the switch off
 * nothing here runs: the pool keeps only its `DB_POOL_MIN` floor, warmed once
 * at boot, and gets no keepalive.
 */
@Injectable()
export class DatabasePoolWarmup implements OnApplicationBootstrap, OnApplicationShutdown {
  private readonly logger = new Logger(DatabasePoolWarmup.name)
  private readonly lifecycle = new AbortController()
  private timer?: NodeJS.Timeout
  private busy = false
  private probedAt = 0
  private readonly onClientError = () => undefined

  constructor(
    @InjectDataSource() private readonly dataSource: DataSource,
    private readonly config: TypedConfigService,
  ) {}

  onApplicationBootstrap(): void {
    if (!this.config.get('database.pool.warmup.enabled') || this.config.get('skipConnections')) return
    if (!this.pool()) return
    this.probedAt = Date.now()
    this.timer = setInterval(() => void this.tick(), TICK_MS)
    this.timer.unref()
  }

  onApplicationShutdown(): void {
    this.lifecycle.abort()
    clearInterval(this.timer)
  }

  /** Fills the pool to its ceiling; `listen()` should not wait longer than the timeout. */
  async warmAtBoot(): Promise<void> {
    const target = this.config.get('database.pool.max')
    const deadline = new AbortController()
    let expire: NodeJS.Timeout | undefined
    const timedOut = new Promise<'timeout'>((resolve) => {
      expire = setTimeout(() => {
        deadline.abort()
        resolve('timeout')
      }, POOL_WARMUP_TIMEOUT_MS)
    })
    this.busy = true
    // `busy` follows the fill, not the wait: a batch still in flight at the
    // deadline keeps holding connections until it settles, and no tick may
    // stack onto it.
    const filling = this.fill(target, deadline.signal).finally(() => {
      this.busy = false
    })
    const outcome = await Promise.race([filling, timedOut]).catch((error: Error) => {
      this.logger.warn(`PG pool warmup failed: ${error.message}`)
      return [] as PromiseSettledResult<unknown>[]
    })
    clearTimeout(expire)
    // Every connection the fill opened has just answered, so the ping
    // interval starts here rather than at the timer.
    this.probedAt = Date.now()
    if (outcome === 'timeout') {
      this.logger.warn(`PG pool warmup exceeded ${POOL_WARMUP_TIMEOUT_MS}ms; continuing startup`)
      return
    }
    const failed = outcome.filter((result) => result.status === 'rejected').length
    if (failed > 0) this.logger.warn(`PG pool warmup: ${failed}/${target} connections failed`)
  }

  /** Replaces what was lost since the last tick, then pings the idle connections once per interval. */
  async tick(): Promise<void> {
    // One tick at a time: a slow database must not stack probes on probes.
    if (this.busy || this.lifecycle.signal.aborted) return
    this.busy = true
    try {
      const pool = this.pool()
      if (!pool) return
      await this.fill(this.config.get('database.pool.max'), this.lifecycle.signal)
      if (Date.now() - this.probedAt < this.config.get('database.pool.warmup.idlePingMillis')) return
      this.probedAt = Date.now()
      await this.pingIdle(pool)
    } catch (error) {
      this.logger.warn(`PG pool warmup tick failed: ${error instanceof Error ? error.message : error}`)
    } finally {
      this.busy = false
    }
  }

  private pool(): Pool | undefined {
    if (!this.dataSource.isInitialized) return undefined
    return (this.dataSource.driver as unknown as { master?: Pool }).master
  }

  /**
   * Opens connections until the pool holds `target`, proving each with a query.
   * An opened client stays checked out until the fill ends: released early, the
   * next batch would be handed the same clients and the pool would never grow.
   */
  private async fill(target: number, signal: AbortSignal): Promise<PromiseSettledResult<unknown>[]> {
    const pool = this.pool()
    if (!pool) return []
    const results: PromiseSettledResult<unknown>[] = []
    const held: PoolClient[] = []
    const releaseHeld = () => {
      for (const client of held.splice(0)) this.release(client)
    }
    signal.addEventListener('abort', releaseHeld, { once: true })
    try {
      // A waiter means a request needs a connection now; leave the rest to it.
      while (!signal.aborted && !this.lifecycle.signal.aborted && pool.waitingCount === 0) {
        const deficit = Math.min(CONCURRENCY, target - pool.totalCount)
        if (deficit <= 0) break
        const opened = await Promise.allSettled(Array.from({ length: deficit }, () => this.open(pool)))
        results.push(...opened)
        for (const result of opened) {
          if (result.status === 'fulfilled') held.push(result.value)
        }
        // A refused connection means the database is not answering yet; the
        // next tick retries instead of pressing a recovering primary.
        if (opened.some((result) => result.status === 'rejected')) break
      }
    } finally {
      signal.removeEventListener('abort', releaseHeld)
      releaseHeld()
    }
    return results
  }

  /**
   * Runs `SELECT 1` on every idle connection at once. pg-pool hands one idle
   * client to each concurrent checkout, so a single round reaches all of them
   * without tracking how long each has been idle.
   */
  private async pingIdle(pool: Pool): Promise<void> {
    // A queued request needs the connections more than the round does.
    if (pool.waitingCount > 0) return
    const outcomes = await Promise.all(Array.from({ length: pool.idleCount }, () => this.probe(pool)))
    const discarded = outcomes.filter((outcome) => outcome === 'discarded').length
    if (discarded > 0) this.logger.warn(`PG pool warmup discarded ${discarded} unresponsive connections`)
  }

  /** Checks one idle connection; it is returned only if it answered. */
  private async probe(pool: Pool): Promise<'alive' | 'discarded' | 'unavailable'> {
    let client: PoolClient
    try {
      client = await this.checkout(pool)
    } catch {
      return 'unavailable'
    }
    try {
      await client.query({ text: 'SELECT 1', query_timeout: PROBE_TIMEOUT_MS })
      this.release(client)
      return 'alive'
    } catch {
      this.discard(client)
      return 'discarded'
    }
  }

  /**
   * Checks a client out with an error listener in place: pg-pool removes its
   * own on checkout, and an unhandled 'error' on a held client would exit the
   * process before the next step sees the failure.
   */
  private async checkout(pool: Pool): Promise<PoolClient> {
    const client = await pool.connect()
    client.on('error', this.onClientError)
    return client
  }

  /** Opens one connection and proves it answers before it counts as warm. */
  private async open(pool: Pool): Promise<PoolClient> {
    const client = await this.checkout(pool)
    try {
      await client.query({ text: 'SELECT 1', query_timeout: PROBE_TIMEOUT_MS })
      return client
    } catch (error) {
      this.discard(client)
      throw error
    }
  }

  private release(client: PoolClient): void {
    client.removeListener('error', this.onClientError)
    client.release()
  }

  /**
   * Closes the socket before handing the client back as broken. A connection
   * that stopped answering is left mid-query, and waiting for a graceful end
   * on a half-open socket would never return.
   */
  private discard(client: PoolClient): void {
    client.connection?.stream?.destroy()
    client.release(true)
  }
}
