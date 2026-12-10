/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { HttpException, HttpStatus } from '@nestjs/common'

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
export function reportedBy(error: unknown): { code: string; name: string } {
  if (error === null || typeof error !== 'object') return { code: '', name: '' }
  return {
    code: 'code' in error && typeof error.code === 'string' ? error.code : '',
    name: 'name' in error && typeof error.name === 'string' ? error.name : '',
  }
}

/** Whether a dependency failed on the socket, so it could not be reached at all. */
export function isUnreachable(error: unknown): boolean {
  return SOCKET_OUTAGE.test(reportedBy(error).code)
}

/** Whether Postgres is down rather than the query wrong. */
export function isPostgresOutage(error: unknown): boolean {
  const code = reportedBy(error).code
  return SOCKET_OUTAGE.test(code) || POSTGRES_OUTAGE.test(code)
}

/** Socket errors identify Redis only where the caller knows the failing dependency. */
export function isRedisOutage(error: unknown, source: 'redis' | 'unknown' = 'redis'): boolean {
  const { code, name } = reportedBy(error)
  return REDIS_OUTAGE.test(name) || (source === 'redis' && SOCKET_OUTAGE.test(code))
}
