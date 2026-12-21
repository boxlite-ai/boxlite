/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { Context as TelemetryContext } from '@opentelemetry/api'
import { logs, SeverityNumber, type LogAttributes } from '@opentelemetry/api-logs'
import { randomUUID } from 'node:crypto'

export type HttpOperation =
  | 'box.create'
  | 'box.start'
  | 'box.stop'
  | 'box.delete'
  | 'box.exec'
  | 'box.attach'
  | 'box.resume'
export type HttpOutcome = 'success' | 'accepted' | 'timeout' | 'client_error' | 'server_error' | 'client_disconnect'
export type ExecMode = 'sync' | 'async' | 'unknown'
export type ResolvedHttpOperation = { operation: HttpOperation; route: string }

const REQUEST_EXEC_MODE = Symbol('boxlite_request_exec_mode')
const EXEC_REPLAY = Symbol('boxlite_exec_replay')
type ExecModeRequest = { [REQUEST_EXEC_MODE]?: 'sync' | 'async'; [EXEC_REPLAY]?: boolean }

export function markExecReplay(request: object): void {
  ;(request as ExecModeRequest)[EXEC_REPLAY] = true
}

export function isExecReplay(request?: object): boolean {
  return (request as ExecModeRequest | undefined)?.[EXEC_REPLAY] === true
}

export function captureRequestExecMode(request: { body?: unknown }): 'sync' | 'async' | undefined {
  const { body } = request
  if (typeof body !== 'object' || body === null || Array.isArray(body)) return undefined
  const mode = 'sync' in body && body.sync === true ? 'sync' : 'async'
  ;(request as ExecModeRequest)[REQUEST_EXEC_MODE] = mode
  return mode
}

export function getRequestExecMode(request?: object): 'sync' | 'async' | undefined {
  return (request as ExecModeRequest | undefined)?.[REQUEST_EXEC_MODE]
}

const SEG = '(?!\\.\\.?(?:\\/|$))[^/]+'
const BOXES = `/api/v1/(?:(?!boxes\\/)${SEG}\\/)?boxes`
const TARGET_ROUTES = (
  [
    ['POST', '/api/v1/boxes', `^${BOXES}$`, 'box.create'],
    ['POST', '/api/v1/boxes/:boxId/start', `^${BOXES}/${SEG}/start$`, 'box.start'],
    ['POST', '/api/v1/boxes/:boxId/stop', `^${BOXES}/${SEG}/stop$`, 'box.stop'],
    ['DELETE', '/api/v1/boxes/:boxId', `^${BOXES}/${SEG}$`, 'box.delete'],
    ['POST', '/api/v1/boxes/:boxId/exec', `^${BOXES}/${SEG}/exec$`, 'box.exec'],
    ['POST', '/api/preview/:boxId/ensure-ready', `^/api/preview/${SEG}/ensure-ready$`, 'box.resume'],
  ] as const
).map(([method, route, regex, operation]) => ({ method, pattern: new RegExp(regex), resolved: { operation, route } }))

const EXPRESS_ROUTES: Record<string, ResolvedHttpOperation> = Object.fromEntries(
  TARGET_ROUTES.map(({ method, resolved }) => [`${method} ${resolved.route}`, resolved]),
)

export function resolveHttpOperation(
  method?: string,
  route?: string,
  rawUrl?: string,
): ResolvedHttpOperation | undefined {
  const upperMethod = (method || 'GET').toUpperCase()
  if (typeof route === 'string' && route.length > 0) {
    const normalized = route.replace(/^\/api\/v1\/:prefix\//, '/api/v1/').replace(/\/+$/, '') || '/'
    return EXPRESS_ROUTES[`${upperMethod} ${normalized}`]
  }
  if (typeof rawUrl !== 'string' || rawUrl.length === 0) return undefined
  const pathname = rawUrl.split(/[?#]/, 1)[0].replace(/\/+$/, '') || '/'
  return TARGET_ROUTES.find((entry) => entry.method === upperMethod && entry.pattern.test(pathname))?.resolved
}

export function classifyHttpOutcome(statusCode?: number, disconnected = false, hasError = false): HttpOutcome {
  if (disconnected) return 'client_disconnect'
  if (hasError) return 'server_error'
  if (statusCode === undefined) return 'client_disconnect'
  if (statusCode === 101 || (statusCode >= 200 && statusCode < 300 && statusCode !== 202)) return 'success'
  if (statusCode === 202) return 'accepted'
  if (statusCode === 408 || statusCode === 504) return 'timeout'
  if (statusCode >= 400 && statusCode < 500) return 'client_error'
  return statusCode >= 500 ? 'server_error' : 'success'
}

export function extractRequestId(headers?: Record<string, string | string[] | undefined>): string | undefined {
  const raw = headers?.['x-request-id']
  return (Array.isArray(raw) ? raw[0] : raw)?.trim() || undefined
}

export function recordHttpRequestCompleted(input: {
  method: string
  route: string
  operation: HttpOperation
  durationMs: number
  statusCode?: number
  outcome: HttpOutcome
  execMode?: ExecMode
  execReplayed?: boolean
  requestId?: string
  completedAt?: Date
  spanContext?: TelemetryContext
  attachFailure?: { stage: string; reason: string }
}): void {
  const completedAt = input.completedAt ?? new Date()
  const attributes: LogAttributes = {
    event_id: randomUUID(),
    completed_at: completedAt.toISOString(),
    duration_ms: input.durationMs,
    'http.operation': input.operation,
    'http.route': input.route,
    'http.request.method': input.method,
    ...(input.statusCode !== undefined ? { 'http.response.status_code': input.statusCode } : {}),
    outcome: input.outcome,
    ...(input.operation === 'box.exec'
      ? { 'boxlite.exec.mode': input.execMode ?? 'unknown', 'boxlite.exec.replayed': input.execReplayed ?? false }
      : {}),
    ...(input.requestId ? { request_id: input.requestId } : {}),
    ...(input.attachFailure && {
      'attach.stage': input.attachFailure.stage,
      'attach.reason': input.attachFailure.reason,
    }),
  }
  logs.getLogger('boxlite.api.request').emit({
    severityNumber: SeverityNumber.INFO,
    severityText: 'INFO',
    body: 'http.request.completed',
    timestamp: completedAt,
    context: input.spanContext,
    attributes,
  })
}
