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
 * is shorter than the connect timeout on purpose: the connection is held for
 * the whole probe, and a request arriving meanwhile waits for it.
 */
export const PROBE_TIMEOUT_MS = 2_000
/**
 * Idle time before the kernel probes a pooled socket. It sits below the
 * shortest connection-tracking timeout on the network path (350 seconds on
 * current AWS instance types), where a longer-idle flow is forgotten and its
 * replies are dropped.
 */
export const TCP_KEEPALIVE_IDLE_MS = 60_000
/** Connections a fill opens, and a tick pings, at once. */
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
 * network drops, and keeps proving the idle ones in batches. With the switch
 * off nothing here runs: the pool keeps only its `DB_POOL_MIN` floor, warmed
 * once at boot, and gets no keepalive.
 */
@Injectable()
export class DatabasePoolWarmup implements OnApplicationBootstrap, OnApplicationShutdown {
  private readonly logger = new Logger(DatabasePoolWarmup.name)
  private readonly lifecycle = new AbortController()
  /** Idle connections that already answered in the current cycle. */
  private readonly proven = new WeakSet<object>()
  private timer?: NodeJS.Timeout
  private busy = false
  private readonly onClientError = () => undefined

  constructor(
    @InjectDataSource() private readonly dataSource: DataSource,
    private readonly config: TypedConfigService,
  ) {}

  onApplicationBootstrap(): void {
    if (!this.config.get('database.pool.warmup.enabled') || this.config.get('skipConnections')) return
    if (!this.pool()) return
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
    if (outcome === 'timeout') {
      this.logger.warn(`PG pool warmup exceeded ${POOL_WARMUP_TIMEOUT_MS}ms; continuing startup`)
      return
    }
    const failed = outcome.filter((result) => result.status === 'rejected').length
    if (failed > 0) this.logger.warn(`PG pool warmup: ${failed}/${target} connections failed`)
  }

  /** Replaces what was lost since the last tick, then proves one batch of the idle connections. */
  async tick(): Promise<void> {
    // One tick at a time: a slow database must not stack probes on probes.
    if (this.busy || this.lifecycle.signal.aborted) return
    this.busy = true
    try {
      const pool = this.pool()
      if (!pool) return
      await this.fill(this.config.get('database.pool.max'), this.lifecycle.signal)
      await this.pingBatch(pool)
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
   * Proves one batch of idle connections per tick, longest-idle first, until
   * every idle connection has answered in the cycle; the cycle then starts
   * over. Every idle connection is checked out for a moment, because pg-pool
   * hands out the most recently released one first and the longest-idle would
   * otherwise never be reached. Only the batch is held across its queries.
   */
  private async pingBatch(pool: Pool): Promise<void> {
    // A queued request needs the connections more than the batch does.
    if (pool.waitingCount > 0) return
    const idle: PoolClient[] = []
    while (pool.idleCount > 0 && pool.waitingCount === 0 && !this.lifecycle.signal.aborted) {
      let client: PoolClient | undefined
      try {
        client = await this.checkout(pool)
      } catch {
        break
      }
      idle.push(client)
    }
    if (idle.length === 0) return
    const unproven = idle.filter((client) => !this.proven.has(client))
    if (unproven.length === 0) {
      for (const client of idle) this.proven.delete(client)
    }
    // The drain is most recent first, so the longest-idle batch is at the end.
    const batch = (unproven.length > 0 ? unproven : idle).slice(-CONCURRENCY)
    const pinging = new Set(batch)
    // Returned oldest first, which leaves pg-pool's idle order as it was found.
    for (let index = idle.length - 1; index >= 0; index -= 1) {
      if (!pinging.has(idle[index])) this.release(idle[index])
    }
    const outcomes = await Promise.all(batch.map((client) => this.probe(client)))
    for (const client of batch) this.proven.add(client)
    const discarded = outcomes.filter((outcome) => outcome === 'discarded').length
    if (discarded > 0) this.logger.warn(`PG pool warmup discarded ${discarded} unresponsive connections`)
  }

  /** Runs `SELECT 1` on a checked-out connection; it is returned only if it answered. */
  private async probe(client: PoolClient): Promise<'alive' | 'discarded'> {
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
      this.proven.add(client)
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
