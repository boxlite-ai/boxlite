/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Logger } from '@nestjs/common'
import { DataSource, DataSourceOptions, Migration } from 'typeorm'
import pg from 'pg'
import { TCP_KEEPALIVE_IDLE_MS } from '../common/utils/database-pool-warmup'

// Session-level advisory lock serializing TypeORM startup migrations across
// Cloud Run instances of one deployment. A fresh database must still bootstrap
// through RUN_MIGRATIONS=true (see apps/infra gcp-pitfalls tests), so the lock
// gates execution rather than removing it. The key pair spells 'BOXL' 'MIGR'.
const MIGRATION_LOCK_KEY = [0x424f584c, 0x4d494752] as const
const MIGRATION_LOCK_POLL_INTERVAL_MS = 250
const MIGRATION_LOCK_WARN_INTERVAL_MS = 30_000
const DEFAULT_MIGRATION_LOCK_TIMEOUT_MS = 120_000
const DEFAULT_CONNECTION_TIMEOUT_MS = 5_000

const logger = new Logger('StartupMigrations')

// A zero or negative knob would make every replica time out on its first
// probe and fail its boot, so anything non-positive falls back to the default.
function readMigrationLockTimeoutMs(): number {
  const raw = Number(process.env.MIGRATION_LOCK_TIMEOUT_MS)
  return Number.isFinite(raw) && raw > 0 ? raw : DEFAULT_MIGRATION_LOCK_TIMEOUT_MS
}

/**
 * The dataSourceFactory this module hands to TypeOrmModule: creates the
 * DataSource itself, so migrations no longer run inside TypeORM's unlocked
 * `initialize()`. `migrationsRun` is forced off the concrete DataSource and
 * re-read here as the gate; concurrent CREATE INDEX CONCURRENTLY migrations
 * deadlocking each other is what destroyed `idx_job_resource_created_at` in
 * production. A Redis lock is unavailable here — migrations run before the
 * Nest (and Redis) modules exist — and its TTL could expire mid-migration;
 * a session lock is released by PostgreSQL itself when the connection dies.
 */
export async function createAdvisoryLockedDataSource(options?: DataSourceOptions): Promise<DataSource> {
  // SKIP_CONNECTIONS must keep producing an uninitialized DataSource.
  const manualInitialization =
    !options || (options as DataSourceOptions & { manualInitialization?: boolean }).manualInitialization === true
  if (!options || manualInitialization) return new DataSource(options ?? ({} as DataSourceOptions))

  const { migrationsRun: shouldRunMigrations } = options as DataSourceOptions & { migrationsRun?: boolean }
  const dataSource = new DataSource({ ...options, migrationsRun: false })
  const startedAt = Date.now()
  await dataSource.initialize()
  const initMs = Date.now() - startedAt
  if (!shouldRunMigrations) return dataSource
  try {
    const { lockWaitMs, migrationsMs, executed } = await runMigrationsUnderAdvisoryLock(dataSource)
    // The one-line record of the boot's high-risk I/O phases: pool setup,
    // the advisory-lock wait, and the migration executor (whose cost is
    // dominated by CREATE INDEX CONCURRENTLY builds).
    logger.log(
      `startup migrations finished in ${Date.now() - startedAt}ms ` +
        `(init ${initMs}ms, lock wait ${lockWaitMs}ms, executor ${migrationsMs}ms), ` +
        `${executed.length} executed${executed.length ? `: ${executed.map((migration) => migration.name).join(', ')}` : ' none'}`,
    )
  } catch (error) {
    logger.error(
      `startup migrations FAILED after ${Date.now() - startedAt}ms (init ${initMs}ms): ` +
        `${error instanceof Error ? error.message : String(error)}`,
    )
    await dataSource.destroy().catch(() => undefined)
    throw error
  }
  return dataSource
}

async function runMigrationsUnderAdvisoryLock(
  dataSource: DataSource,
): Promise<{ lockWaitMs: number; migrationsMs: number; executed: Migration[] }> {
  // A dedicated pg client, not a pool checkout: `runMigrations` draws its own
  // connections from the pool, so with a max-1 pool the lock holder would
  // starve it into a self-deadlock.
  const lockTimeoutMs = readMigrationLockTimeoutMs()
  const config = lockClientConfig(dataSource, lockTimeoutMs)
  const lockClient = new pg.Client(config)
  // Migrations use a separate connection and can succeed after the lock session dies.
  let lockError: Error | undefined
  lockClient.on('error', (error) => {
    lockError ??= error
  })
  const lockStartedAt = Date.now()
  let completed = false
  try {
    await lockClient.connect()
    const locked = await acquireMigrationLock(lockClient, lockStartedAt, lockTimeoutMs)
    if (lockError) throw lockError
    if (!locked) {
      throw new Error(
        'Timed out waiting for the migration advisory lock; another instance is still migrating or holds a stale connection',
      )
    }
    const lockWaitMs = Date.now() - lockStartedAt
    const migrationsStartedAt = Date.now()
    const executed = await dataSource.runMigrations({ transaction: 'each' })
    if (lockError) throw lockError
    completed = true
    return { lockWaitMs, migrationsMs: Date.now() - migrationsStartedAt, executed }
  } finally {
    // This session is never reused. Disconnecting releases its advisory lock
    // without waiting for a separate unlock query.
    if (completed) {
      await closeLockSession(lockClient, config.connectionTimeoutMillis)
    } else {
      // Preserve the original failure without adding another wait on timeout.
      void lockClient.end().catch(() => undefined)
      lockClient.connection?.stream?.destroy()
    }
  }
}

async function closeLockSession(client: pg.Client, timeoutMs: number): Promise<void> {
  let timer: NodeJS.Timeout | undefined
  try {
    await Promise.race([
      client.end(),
      new Promise<never>((_, reject) => {
        timer = setTimeout(() => reject(new Error('Timed out closing the migration lock session')), timeoutMs)
      }),
    ])
  } catch (error) {
    client.connection?.stream?.destroy()
    throw error
  } finally {
    clearTimeout(timer)
  }
}

async function acquireMigrationLock(client: pg.Client, startedAt: number, timeoutMs: number): Promise<boolean> {
  const deadline = startedAt + timeoutMs
  let lastWarnedAt = startedAt
  for (;;) {
    const remaining = deadline - Date.now()
    if (remaining <= 0) return false
    // pg's read timeout also bounds an unresponsive server. The caller closes
    // the dedicated session in finally even if a probe's result is unknown.
    const probe = {
      text: 'SELECT pg_try_advisory_lock($1, $2) AS locked',
      values: [...MIGRATION_LOCK_KEY],
      query_timeout: remaining,
    }
    const { rows } = await client.query(probe)
    // A probe that spent the whole budget acquiring the lock still holds it:
    // keep it instead of discarding a granted lock as a timeout, since the
    // wait budget bounds acquisition, not what happens after it.
    if (rows[0]?.locked === true) return true
    if (Date.now() >= deadline) return false
    if (Date.now() - lastWarnedAt >= MIGRATION_LOCK_WARN_INTERVAL_MS) {
      logger.warn(
        `still waiting for the startup-migration advisory lock (${Math.round((Date.now() - startedAt) / 1000)}s elapsed)`,
      )
      lastWarnedAt = Date.now()
    }
    const delay = Math.min(MIGRATION_LOCK_POLL_INTERVAL_MS, deadline - Date.now())
    await new Promise((resolve) => setTimeout(resolve, delay))
  }
}

function lockClientConfig(dataSource: DataSource, lockTimeoutMs: number) {
  const options = dataSource.options as Extract<DataSourceOptions, { type: 'postgres' }>
  const configured = options.extra?.connectionTimeoutMillis
  const timeout = Number.isSafeInteger(configured) && configured > 0 ? configured : DEFAULT_CONNECTION_TIMEOUT_MS
  return {
    connectionTimeoutMillis: Math.min(timeout, lockTimeoutMs),
    // The lock session sits idle for the whole migration run, and the Cloud
    // Run↔Cloud SQL path has been seen to kill idle connections — a dead
    // session silently releases the advisory lock and reopens the concurrent
    // migration window. The pool's warmed connections carry keepAlive for the
    // same reason (database-pool-warmup.ts).
    keepAlive: true,
    keepAliveInitialDelayMillis: TCP_KEEPALIVE_IDLE_MS,
    host: options.host,
    port: options.port,
    user: options.username,
    password: options.password,
    database: options.database,
    ssl: options.ssl as pg.ClientConfig['ssl'],
  }
}
