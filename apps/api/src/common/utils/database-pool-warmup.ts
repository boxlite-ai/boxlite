/*
 * SPDX-License-Identifier: AGPL-3.0-only
 * Copyright (c) 2026 BoxLite AI
 */

import { BeforeApplicationShutdown, Injectable, Logger, OnApplicationBootstrap } from '@nestjs/common'
import { InjectDataSource } from '@nestjs/typeorm'
import type { DataSource } from 'typeorm'
import type { DatabasePoolSettings } from '../../config/configuration'
import { TypedConfigService } from '../../config/typed-config.service'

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
 * the switch off, only the four pool knobs are passed. A setting the
 * configuration does not hold is passed as undefined, which leaves pg-pool's
 * own default in place.
 */
export function poolClientOptions(pool?: Partial<PoolSettings>) {
  return {
    max: pool?.max,
    min: pool?.min,
    idleTimeoutMillis: pool?.idleTimeoutMillis,
    connectionTimeoutMillis: pool?.connectionTimeoutMillis,
    ...(pool?.warmup?.enabled ? { keepAlive: true, keepAliveInitialDelayMillis: TCP_KEEPALIVE_IDLE_MS } : {}),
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
export class DatabasePoolWarmup implements OnApplicationBootstrap, BeforeApplicationShutdown {
  private readonly logger = new Logger(DatabasePoolWarmup.name)
  private readonly lifecycle = new AbortController()
  /** Idle connections that already answered in the current cycle. */
  private readonly proven = new WeakSet<object>()
  private timer?: NodeJS.Timeout
  private busy = false
  /** The tick or fill that is running; it may hold checked-out clients. */
  private inflight?: Promise<unknown>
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

  /**
   * Runs in the `beforeApplicationShutdown` phase, which Nest completes for
   * every module before any `onApplicationShutdown` hook fires, and TypeORM
   * ends the pool from its own `onApplicationShutdown`: a run still holding
   * clients would keep `pool.end()` waiting for its probe to time out.
   */
  async beforeApplicationShutdown(): Promise<void> {
    this.lifecycle.abort()
    clearInterval(this.timer)
    await this.inflight
  }

  /** Fills the pool to its ceiling; `listen()` should not wait longer than the timeout. */
  async warmAtBoot(): Promise<void> {
    // A tick that started during app.init owns the pool, and its fill reaches
    // the ceiling too, so the boot fill defers to it instead of stacking on.
    if (this.busy || this.lifecycle.signal.aborted) return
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
    this.track(filling)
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
    // One tick at a time: a slow database must not stack probes on probes. A
    // skipped tick tracks nothing, so the run that holds clients stays in
    // `inflight` for the shutdown to wait for.
    if (this.busy || this.lifecycle.signal.aborted) return
    const run = (async () => {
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
    })()
    this.track(run)
    await run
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
    this.lifecycle.signal.addEventListener('abort', releaseHeld, { once: true })
    try {
      // A waiter means a request needs a connection now; leave the rest to it.
      while (!signal.aborted && !this.lifecycle.signal.aborted && pool.waitingCount === 0) {
        const deficit = Math.min(CONCURRENCY, target - pool.totalCount)
        if (!(deficit > 0)) break
        const opening = await this.start(pool, deficit, target, signal)
        // A refused checkout means the pool is closing; there is nothing to fill.
        if (!opening) break
        const opened = await Promise.allSettled(opening)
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
      this.lifecycle.signal.removeEventListener('abort', releaseHeld)
      releaseHeld()
    }
    return results
  }

  /**
   * Starts `count` connections and hands back the promises that settle once
   * each has answered. pg-pool hands out an idle client before it opens one,
   * so the idle connections are checked out while the new ones are started and
   * returned untouched before any of them answers; only microtasks run in
   * between, so no request finds the pool empty. Nothing is started when an
   * idle client cannot be checked out: the pool is closing. A request that
   * starts waiting, or a shutdown, while the drain runs gets the borrowed idle
   * clients back immediately and nothing is opened, and the deficit is
   * recomputed so a pool that reached its ceiling meanwhile opens nothing.
   */
  private async start(
    pool: Pool,
    count: number,
    target: number,
    signal: AbortSignal,
  ): Promise<Promise<PoolClient>[] | undefined> {
    const idle: PoolClient[] = []
    let steppedAside = false
    while (pool.idleCount > 0) {
      if (pool.waitingCount > 0 || signal.aborted || this.lifecycle.signal.aborted) {
        steppedAside = true
        break
      }
      try {
        idle.push(await this.checkout(pool))
      } catch {
        this.returnOldestFirst(idle)
        return undefined
      }
    }
    if (steppedAside || pool.waitingCount > 0 || signal.aborted || this.lifecycle.signal.aborted) {
      this.returnOldestFirst(idle)
      return undefined
    }
    // Nothing is idle now, so each of these opens a connection.
    const spawn = Math.min(count, target - pool.totalCount)
    if (!(spawn > 0)) {
      this.returnOldestFirst(idle)
      return undefined
    }
    const opening = Array.from({ length: spawn }, () => this.open(pool))
    this.returnOldestFirst(idle)
    return opening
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
        // A refused checkout means the pool is closing; hand back what the
        // drain holds instead of probing a partial batch.
        this.returnOldestFirst(idle)
        return
      }
      idle.push(client)
    }
    if (idle.length === 0) return
    // A request that queued, or a shutdown that began, during the drain needs
    // the connections more than the batch does.
    if (this.lifecycle.signal.aborted || pool.waitingCount > 0) {
      this.returnOldestFirst(idle)
      return
    }
    const unproven = idle.filter((client) => !this.proven.has(client))
    if (unproven.length === 0) {
      for (const client of idle) this.proven.delete(client)
    }
    // The drain is most recent first, so the longest-idle batch is at the end.
    const batch = (unproven.length > 0 ? unproven : idle).slice(-CONCURRENCY)
    this.returnOldestFirst(idle, new Set(batch))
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
   * Returns clients drained from the pool oldest first, which leaves pg-pool's
   * idle order as it was found. The ones in `kept` stay checked out.
   */
  private returnOldestFirst(clients: PoolClient[], kept?: ReadonlySet<PoolClient>): void {
    for (let index = clients.length - 1; index >= 0; index -= 1) {
      if (!kept?.has(clients[index])) this.release(clients[index])
    }
  }

  /** Follows a run until it has returned every client it checked out. */
  private track(run: Promise<unknown>): void {
    this.inflight = run
    const settle = () => {
      if (this.inflight === run) this.inflight = undefined
    }
    void run.then(settle, settle)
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
