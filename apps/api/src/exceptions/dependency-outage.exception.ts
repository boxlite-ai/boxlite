/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { HttpException, HttpStatus } from '@nestjs/common'
import { TypeORMError } from 'typeorm'

/** Whole seconds a caller waits before asking a recovering dependency again. */
export const DEPENDENCY_OUTAGE_RETRY_AFTER_SECONDS = 5

// A dependency that cannot be reached fails on the socket. Postgres names a
// lost connection and exhausted resources by SQLSTATE as well.
const SOCKET_OUTAGE = /^ECONN(REFUSED|RESET)$|^(ETIMEDOUT|ENOTFOUND|EHOSTUNREACH)$/
const POSTGRES_OUTAGE = /^(08|53)\d{3}$|^57P0[123]$/
const REDIS_OUTAGE = /^(MaxRetriesPerRequestError|ClusterAllFailedError)$/

/**
 * A dependency the request needed is down. Not a defect and nothing the caller
 * did: the answer is 503 naming the dependency, and `Retry-After` says when to
 * come back.
 */
export class DependencyOutageError extends HttpException {
  readonly retryAfterSeconds = DEPENDENCY_OUTAGE_RETRY_AFTER_SECONDS

  constructor(
    readonly code: 'database_error' | 'upstream_unavailable',
    message: string,
  ) {
    super({ message, code }, HttpStatus.SERVICE_UNAVAILABLE)
    this.name = 'DependencyOutageError'
  }
}

/**
 * What an error says about itself. Native errors can arrive from another
 * realm, so nothing here relies on `instanceof Error`.
 */
export function reportedBy(error: unknown): { code: string; name: string; dependency: string } {
  if (error === null || typeof error !== 'object') return { code: '', name: '', dependency: '' }
  return {
    code: 'code' in error && typeof error.code === 'string' ? error.code : '',
    name: 'name' in error && typeof error.name === 'string' ? error.name : '',
    dependency: 'dependency' in error && typeof error.dependency === 'string' ? error.dependency : '',
  }
}

/** Whether a dependency failed on the socket, so it could not be reached at all. */
export function isUnreachable(error: unknown): boolean {
  return SOCKET_OUTAGE.test(reportedBy(error).code)
}

/**
 * Whether Postgres is down rather than the query wrong. A query names it by
 * SQLSTATE or socket code; a connection its pool failed to make is a bare
 * socket error, which any upstream dependency can raise as well, so the pool
 * names itself on it.
 */
export function isPostgresOutage(error: unknown): boolean {
  const { code, dependency } = reportedBy(error)
  return dependency === 'postgres' || SOCKET_OUTAGE.test(code) || POSTGRES_OUTAGE.test(code)
}

/** Name Postgres on a connection error its pool failed with. */
export function reportPostgres(error: unknown): void {
  if (error !== null && typeof error === 'object') Object.assign(error, { dependency: 'postgres' })
}

export type ConnectCallback = (error: unknown, client?: unknown, release?: () => void) => void

/** The part of a Postgres pool a connection is asked from: pg-pool takes a callback or returns a promise. */
export type PostgresPool = {
  connect(callback: ConnectCallback): void
  connect(): Promise<unknown>
}

/** Let every connection the pool fails to make name Postgres, as its queries name themselves. */
export function namePostgresInPoolFailures(pool: PostgresPool | undefined): void {
  if (!pool) return
  const connect = pool.connect.bind(pool)
  pool.connect = ((callback?: ConnectCallback) =>
    callback
      ? connect((error, client, release) => {
          if (error) reportPostgres(error)
          callback(error, client, release)
        })
      : connect().catch((error: unknown) => {
          reportPostgres(error)
          throw error
        })) as PostgresPool['connect']
}

/** Socket errors identify Redis only where the caller knows the failing dependency. */
export function isRedisOutage(error: unknown, source: 'redis' | 'unknown' = 'redis'): boolean {
  const { code, name } = reportedBy(error)
  return REDIS_OUTAGE.test(name) || (source === 'redis' && SOCKET_OUTAGE.test(code))
}

/**
 * The dependency an error reports as down: the database when a Postgres driver
 * error or a connection its pool failed to make says so, any other upstream
 * for a Redis error or a bare socket error, which can come from any of them.
 */
export function reportedOutage(error: unknown): 'database_error' | 'upstream_unavailable' | undefined {
  if (error instanceof TypeORMError) return isPostgresOutage(error) ? 'database_error' : undefined
  // A pool that failed to connect is the one bare socket error that names its dependency.
  if (reportedBy(error).dependency === 'postgres') return 'database_error'
  return isRedisOutage(error, 'unknown') || isUnreachable(error) ? 'upstream_unavailable' : undefined
}
