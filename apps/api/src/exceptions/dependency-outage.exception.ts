/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { HttpStatus } from '@nestjs/common'
import { TypeORMError } from 'typeorm'

/** Whole seconds a caller waits before asking a recovering dependency again. */
export const DEPENDENCY_OUTAGE_RETRY_AFTER_SECONDS = 5

const TRANSIENT_503_CODES: Record<string, true> = {
  upstream_unavailable: true,
  engine_unavailable: true,
  database_error: true,
  idempotency_storage_unavailable: true,
}

const STATUS_ERROR_CODES: Record<number, string> = {
  400: 'invalid_argument',
  401: 'unauthenticated',
  403: 'permission_denied',
  404: 'not_found',
  405: 'invalid_argument',
  408: 'timeout',
  409: 'invalid_state',
  410: 'session_reaped',
  413: 'invalid_argument',
  415: 'unsupported',
  422: 'invalid_argument',
  428: 'invalid_state',
  429: 'resource_exhausted',
  500: 'internal',
  501: 'unsupported',
  502: 'upstream_unavailable',
  503: 'upstream_unavailable',
  504: 'timeout',
}

export function errorCodeForStatus(status: number): string {
  return STATUS_ERROR_CODES[status] ?? (status >= 500 ? 'internal' : 'invalid_argument')
}

// Runner authentication uses the platform credential. Its rejection is a gateway failure.
export function runnerResponseError(status: number, reportedCode: unknown): { status: number; code: string } {
  if (status === 401 || status < 400) return { status: 502, code: 'upstream_unavailable' }
  const code =
    typeof reportedCode === 'string' && /^[a-z][a-z0-9_]*$/.test(reportedCode)
      ? reportedCode
      : errorCodeForStatus(status)
  return { status: status === 500 && code === 'upstream_unavailable' ? 503 : status, code }
}

export function runnerTransportError(error: unknown): { status: number; code: string; message: string } {
  if (reportedBy(error).code === 'ETIMEDOUT') {
    return { status: 504, code: 'timeout', message: 'Runner did not respond in time' }
  }
  return { status: 502, code: 'upstream_unavailable', message: 'Failed to reach Runner' }
}

/** Retry-After seconds for an explicit hint or a transient 503 outage code. */
export function transientRetryAfterSeconds(statusCode: number, code?: string, explicit?: unknown): number | undefined {
  if (typeof explicit === 'number' && Number.isSafeInteger(explicit) && explicit > 0) return explicit
  if (statusCode === HttpStatus.SERVICE_UNAVAILABLE && code && Object.hasOwn(TRANSIENT_503_CODES, code)) {
    return DEPENDENCY_OUTAGE_RETRY_AFTER_SECONDS
  }
  return undefined
}

const SOCKET_OUTAGE = /^ECONN(REFUSED|RESET)$|^(ETIMEDOUT|ENOTFOUND|EHOSTUNREACH)$/
const POSTGRES_OUTAGE = /^(08|53)\d{3}$|^57P0[123]$/
const REDIS_OUTAGE = /^(MaxRetriesPerRequestError|ClusterAllFailedError)$/

/** What an error says about itself across realms without relying on `instanceof Error`. */
export function reportedBy(error: unknown): { code: string; name: string } {
  if (error === null || typeof error !== 'object') return { code: '', name: '' }
  return {
    code: 'code' in error && typeof error.code === 'string' ? error.code : '',
    name: 'name' in error && typeof error.name === 'string' ? error.name : '',
  }
}

export function isUnreachable(error: unknown): boolean {
  return SOCKET_OUTAGE.test(reportedBy(error).code)
}

// pg-pool rejects queued acquisitions with a plain Error without a SQLSTATE.
function isPoolTimeout(error: unknown): boolean {
  return error instanceof Error && error.message === 'timeout exceeded when trying to connect'
}

/** Use when the caller knows the operation failed in Postgres. */
export function isPostgresOutage(error: unknown): boolean {
  const { code } = reportedBy(error)
  return SOCKET_OUTAGE.test(code) || POSTGRES_OUTAGE.test(code) || isPoolTimeout(error)
}

export function reportedOutage(error: unknown): 'database_error' | 'upstream_unavailable' | undefined {
  if (error instanceof TypeORMError) return isPostgresOutage(error) ? 'database_error' : undefined
  const { name, code } = reportedBy(error)
  if (POSTGRES_OUTAGE.test(code) || isPoolTimeout(error)) return 'database_error'
  return REDIS_OUTAGE.test(name) || SOCKET_OUTAGE.test(code) ? 'upstream_unavailable' : undefined
}
