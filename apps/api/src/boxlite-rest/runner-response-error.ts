/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { STATUS_CODES } from 'node:http'
import { reportedBy } from '../exceptions/dependency-outage.exception'

const codesByStatus: Record<number, string> = {
  401: 'unauthenticated',
  403: 'permission_denied',
  404: 'not_found',
  408: 'timeout',
  409: 'invalid_state',
  410: 'session_reaped',
  422: 'invalid_argument',
  429: 'resource_exhausted',
  501: 'unsupported',
  502: 'upstream_unavailable',
  503: 'upstream_unavailable',
  504: 'timeout',
}

export function errorCodeForStatus(status: number): string {
  return codesByStatus[status] ?? (status >= 500 ? 'internal' : 'invalid_argument')
}

export function runnerTransportError(error: unknown): { status: number; code: string; message: string } {
  const { code } = reportedBy(error)
  const status =
    code === 'ETIMEDOUT' || code === 'ESOCKETTIMEDOUT' || code === 'ERR_UPSTREAM_UPGRADE_TIMEOUT' ? 504 : 502
  return { status, code: errorCodeForStatus(status), message: STATUS_CODES[status]! }
}
