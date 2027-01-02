/*
 * SPDX-License-Identifier: AGPL-3.0
 * Copyright (c) 2025 BoxLite AI
 */

import { InsufficientBalanceError } from '../box/errors/insufficient-balance.error'
import { billingAdmission } from '../box/services/billing-admission'
import {
  BadRequestException,
  HttpException,
  Inject,
  Injectable,
  Logger,
  NotFoundException,
  ServiceUnavailableException,
  UnauthorizedException,
} from '@nestjs/common'
import { STATUS_CODES, type Agent, type ClientRequest, type IncomingMessage } from 'node:http'
import type { Socket } from 'node:net'
import { createProxyMiddleware, type RequestHandler } from 'http-proxy-middleware'
import { RunnerErrorBody } from './runner-error-body'
import {
  errorCodeForStatus,
  isUnreachable,
  reportedBy,
  reportedOutage,
  runnerResponseError,
  runnerTransportError,
  transientRetryAfterSeconds,
} from '../exceptions/dependency-outage.exception'
import { ApiKeyStrategy, type ApiKeyUserCache } from '../auth/api-key.strategy'
import { JWT_REGEX } from '../auth/constants/jwt-regex.constant'
import { JwtStrategy, jwtUserId } from '../auth/jwt.strategy'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { OrganizationService } from '../organization/services/organization.service'
import { Organization } from '../organization/entities/organization.entity'
import { User } from '../user/user.entity'
import { InjectRedis } from '@nestjs-modules/ioredis'
import Redis from 'ioredis'
import { OrganizationAccessCache } from '../organization/services/organization-access-cache.service'
import { RunnerProxyAgents } from './runner-proxy-agents'
import { SystemRole } from '../user/enums/system-role.enum'
import type { ApiKey } from '../api-key/api-key.entity'
import { BoxState } from '../box/enums/box-state.enum'
import { BoxReadinessError, type BoxFailure } from '../box/errors/box-readiness.error'
import { BoxService } from '../box/services/box.service'
import { isBoxCommerciallyAdmitted } from '../box/utils/box-admission.util'
import { RunnerService } from '../box/services/runner.service'
import type { Runner } from '../box/entities/runner.entity'
import { BoxAutoResumeService, boxResumeRefusal } from '../box/services/box-auto-resume.service'
import { hasOrganizationResourcePermissions } from '../organization/guards/organization-resource-action.guard'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { AttachTicketService } from '../box/services/attach-ticket.service'
import { AttachHandshake, getPendingAttachRefusal, respondAndClose, type AttachError } from './attach-handshake'
import { AuditService } from '../audit/services/audit.service'
import { AttachAuditSession } from './attach-audit-session'
import { performance } from 'node:perf_hooks'
import { extractRequestId } from '../common/utils/http-telemetry.util'
import { requestTiming } from '../common/utils/request-timing.util'
import { context, propagation, SpanKind } from '@opentelemetry/api'
import {
  recordHttpServerRequestTelemetry,
  startTimedOperation,
  TimedOperation,
} from '../common/decorators/otel.decorator'
import { startRunnerConnectionInstrumentation } from './runner-connection-telemetry'

const TERMINAL_ACTIVITY_MS = 50_000
const CANONICAL_ATTACH_ROUTE = '/api/v1/boxes/:boxId/executions/:execId/attach'

type RunnerUpgradeRequest = IncomingMessage & {
  __boxliteRunner?: Runner
  __boxliteRunnerBoxId?: string
  __boxliteFailedBox?: BoxFailure & { id: string }
  __boxliteAttachAudit?: AttachAuditSession
  __boxliteAttachHandshake?: AttachHandshake
  __boxliteExecutionId?: string
  __boxliteWsRoot?: TimedOperation
  __boxliteWsHandshake?: TimedOperation
  __boxliteWsConnect?: TimedOperation
  __boxliteWsHandshakeSucceeded?: boolean
  __boxliteClientSocket?: Socket
  __boxliteRecordAttachHandshake?: (statusCode?: number, disconnected?: boolean, error?: unknown) => void
}

// Matches /api/v1/boxes/<id>/executions/<id>/attach and the
// /api/v1/<tenant>/boxes/<id>/executions/<id>/attach shape with optional query string.
// Named groups: `tenant` (optional org id / path prefix), `boxId` and `execId`.
const ATTACH_PATH =
  /^\/api\/v1\/(?:(?<tenant>[^/?]+)\/)?boxes\/(?<boxId>[^/?]+)(?:\/executions\/(?<execId>[^/?]+))?\/attach(?:\?.*)?$/

type AttachMatch = { boxId: string; execId?: string; tenant?: string }
type AttachAuth = { organization: Organization; user: User; ticketBoxId?: string }
type AttachRefusal = { status: number; error: AttachError; retryAfter?: number }

const internalError = { message: 'An unexpected error occurred.', code: 'internal' }

function respondToRunnerWsError(
  response: IncomingMessage,
  socket: Socket,
  failedBox?: RunnerUpgradeRequest['__boxliteFailedBox'],
): void {
  const rawStatus = response.statusCode ?? 502
  const headerCode = response.headers['x-boxlite-error-code']
  const headerRetryAfter = parseRetryAfterSeconds(response.headers['retry-after'])
  const finish = (bodyCode?: unknown, bodyMessage?: string) => {
    const reportedCode = headerCode ?? bodyCode
    if (failedBox && rawStatus === 502 && reportedCode === 'upstream_unavailable') {
      const refusal = attachRefusal(new BoxReadinessError(failedBox, failedBox.id))
      respondAndClose(socket, refusal.status, refusal.error, refusal.retryAfter)
      return
    }
    const { status, code } = runnerResponseError(rawStatus, reportedCode)
    const retryAfter = transientRetryAfterSeconds(status, code, headerRetryAfter)
    const fallback =
      code === 'not_found' ? 'Execution not found' : (STATUS_CODES[status] ?? 'Runner refused WebSocket upgrade')
    const message = rawStatus !== 401 && status !== 502 && status !== 500 && bodyMessage ? bodyMessage : fallback
    respondAndClose(socket, status, { message, code }, retryAfter)
  }
  if (typeof response.on !== 'function') {
    response.resume?.()
    finish()
    return
  }
  const body = new RunnerErrorBody()
  let settled = false
  const abortUpstream = () => {
    if (!response.destroyed) response.destroy()
  }
  const settle = (bodyCode?: unknown, bodyMessage?: string) => {
    if (settled) return
    settled = true
    clearTimeout(bodyTimer)
    socket.off('close', abortUpstream)
    finish(bodyCode, bodyMessage)
  }
  const fallback = () => {
    settle()
    abortUpstream()
  }
  const bodyTimer = setTimeout(fallback, REUSED_RUNNER_HANDSHAKE_TIMEOUT_MS)
  bodyTimer.unref()
  socket.once('close', abortUpstream)
  response.on('data', (chunk: Buffer | string) => {
    if (!body.append(chunk)) fallback()
  })
  response.once('end', () => {
    const { detail, message, legacy } = body.parse()
    settle(detail.code, message || legacy)
  })
  response.once('error', () => settle())
  response.once('close', () => settle())
}

function parseRetryAfterSeconds(header: string | string[] | undefined): number | undefined {
  const raw = Array.isArray(header) ? header[0] : header
  if (typeof raw !== 'string' || !/^\d+$/.test(raw.trim())) return undefined
  const seconds = Number(raw.trim())
  return Number.isSafeInteger(seconds) && seconds > 0 ? seconds : undefined
}

function attachRefusal(error: unknown): AttachRefusal {
  if (error instanceof HttpException) {
    const status = error.getStatus() === 408 ? 504 : error.getStatus()
    const body = error.getResponse() as Partial<AttachError>
    const code = typeof body.code === 'string' ? body.code : errorCodeForStatus(status)
    const retryAfter = transientRetryAfterSeconds(
      status,
      code,
      'retryAfterSeconds' in error ? error.retryAfterSeconds : undefined,
    )
    return {
      status,
      error: {
        message: typeof body.message === 'string' ? body.message : error.message,
        code,
        ...(body.boxId ? { boxId: body.boxId } : {}),
        ...(typeof body.recoverable === 'boolean' ? { recoverable: body.recoverable } : {}),
        ...(typeof body.jobStatus === 'string' ? { jobStatus: body.jobStatus } : {}),
      },
      ...(retryAfter !== undefined ? { retryAfter } : {}),
    }
  }
  const code = reportedOutage(error)
  if (!code) return { status: 500, error: internalError }
  return {
    status: 503,
    error: { message: 'An attach dependency is temporarily unavailable', code },
    retryAfter: transientRetryAfterSeconds(503, code),
  }
}

// `/attach` streams to an execution's stdin — interactive exec — so a WS upgrade
// needs the same box-write permission the HTTP exec routes now require.
const ATTACH_REQUIRED_PERMISSIONS = [OrganizationResourcePermission.WRITE_BOXES]

// Bounds only a reused runner-side socket's WebSocket upgrade: the agent handed
// out a connection whose peer may already be gone, and waiting AttachHandshake's
// full client-facing window on it would only delay the retry.
const REUSED_RUNNER_HANDSHAKE_TIMEOUT_MS = 10_000

/**
 * Singleton WebSocket proxy for `/attach` upgrades.
 *
 * Express middleware/guards don't run on Node's `upgrade` event, so the
 * NestJS controller `@Get(':boxId/executions/:execId/attach')` route never
 * fires for actual WS upgrade requests — it's HTTP-only and gets bypassed.
 * Main.ts registers `server.on('upgrade', wsProxy.upgrade)` and routes
 * matching paths through this service, which mirrors the API-key half of
 * CombinedAuthGuard inline, resolves the runner, and hands off to a shared
 * `createProxyMiddleware({ ws: true, ... })` instance per target protocol.
 */
@Injectable()
export class BoxliteWsProxyService {
  private readonly logger = new Logger(BoxliteWsProxyService.name)
  private readonly proxy: RequestHandler
  private readonly upgrades = new WeakMap<Socket, RunnerUpgradeRequest>()
  private tlsProxy?: RequestHandler
  @InjectRedis() private readonly redis: Redis
  private accessCache?: OrganizationAccessCache

  constructor(
    private readonly apiKeyStrategy: ApiKeyStrategy,
    private readonly organizationUserService: OrganizationUserService,
    private readonly organizationService: OrganizationService,
    private readonly boxService: BoxService,
    private readonly runnerService: RunnerService,
    private readonly autoResume: BoxAutoResumeService,
    // Exported by AuthModule (already imported here). Resolves to `undefined`
    // when `skipConnections` is set, so the JWT path guards on it.
    @Inject(JwtStrategy) private readonly jwtStrategy: JwtStrategy | undefined,
    private readonly attachTickets: AttachTicketService,
    private readonly auditService: AuditService,
    private readonly proxyAgents: RunnerProxyAgents,
  ) {
    this.proxy = this.createProxy(this.proxyAgents.http)
  }

  private createProxy(agent: Agent): RequestHandler {
    // Upstream TLS stays verified: a runner certificate the API does not trust
    // must fail the upgrade rather than receive the runner bearer token.
    return createProxyMiddleware({
      agent,
      ws: true,
      changeOrigin: true,
      // Drop the public `/api/v1/` or `/api/v1/<tenant>/` prefix; runner mounts routes at `/v1/...`.
      pathRewrite: (path: string, req: IncomingMessage) => {
        const runnerBoxId = (req as RunnerUpgradeRequest).__boxliteRunnerBoxId
        if (!runnerBoxId) {
          throw new Error('ws proxy: runner box id not resolved before upgrade — bug in caller')
        }
        return path.replace(/^\/api\/v1\/(?:[^/]+\/)?boxes\/[^/]+/, `/v1/boxes/${runnerBoxId}`)
      },
      // Target is resolved per-upgrade and stashed on the request before
      // delegating into the proxy.
      router: (req: IncomingMessage) => {
        const runner = (req as RunnerUpgradeRequest).__boxliteRunner
        if (!runner) {
          throw new Error('ws proxy: runner not resolved before upgrade — bug in caller')
        }
        return runner.apiUrl || (runner as Runner & { proxyUrl?: string }).proxyUrl || ''
      },
      on: {
        proxyReqWs: (proxyReq: ClientRequest, req: IncomingMessage, socket: Socket) => {
          const upgradeReq = req as RunnerUpgradeRequest
          const runner = upgradeReq.__boxliteRunner
          if (runner?.apiKey) proxyReq.setHeader('Authorization', `Bearer ${runner.apiKey}`)
          const root = upgradeReq.__boxliteWsRoot
          if (root) {
            upgradeReq.__boxliteWsHandshakeSucceeded = false
            const target = runner?.apiUrl || (runner as (Runner & { proxyUrl?: string }) | undefined)?.proxyUrl || ''
            const protocol = target.toLowerCase().startsWith('https:') ? 'https' : 'http'
            const handshakeMetrics: Record<string, string> = {
              component: BoxliteWsProxyService.name,
              method: 'upgrade',
              protocol,
              reused_socket: 'unknown',
            }
            const handshake = startTimedOperation(
              'box.exec.ws_handshake',
              {
                component: BoxliteWsProxyService.name,
                method: 'upgrade',
                box_id: upgradeReq.__boxliteRunnerBoxId ?? '',
                execution_id: upgradeReq.__boxliteExecutionId ?? '',
                'runner.protocol': protocol,
              },
              handshakeMetrics,
              root.ctx,
            )
            upgradeReq.__boxliteWsHandshake = handshake
            upgradeReq.__boxliteWsConnect = startRunnerConnectionInstrumentation(
              'box.exec.ws_connect',
              proxyReq,
              protocol,
              {
                component: BoxliteWsProxyService.name,
                method: 'upgrade',
                box_id: upgradeReq.__boxliteRunnerBoxId ?? '',
                execution_id: upgradeReq.__boxliteExecutionId ?? '',
              },
              handshakeMetrics,
              handshake.ctx,
            )
            const recordSocket = () => {
              const reused = proxyReq.reusedSocket === true
              handshakeMetrics.reused_socket = String(reused)
              handshake.setAttributes({ 'runner.reused_socket': reused })
            }
            proxyReq.once('socket', recordSocket)
            if (proxyReq.socket) recordSocket()
            const onUpgrade = (_proxyRes: IncomingMessage, proxySocket: Socket) => {
              proxyReq.off('response', onResponse)
              this.upgrades.set(proxySocket, upgradeReq)
            }
            const onResponse = (proxyRes: IncomingMessage) => {
              proxyReq.off('upgrade', onUpgrade)
              const error = new Error(`runner websocket handshake returned ${proxyRes.statusCode ?? 0}`)
              upgradeReq.__boxliteWsConnect?.finish('error', error)
              upgradeReq.__boxliteWsHandshake?.finish('error', error)
              upgradeReq.__boxliteWsRoot?.finish('error', error)
            }
            proxyReq.once('response', onResponse)
            proxyReq.once('upgrade', onUpgrade)
            proxyReq.prependOnceListener('response', (response: IncomingMessage) => {
              respondToRunnerWsError(response, socket, upgradeReq.__boxliteFailedBox)
            })
            propagation.inject(handshake.ctx, {}, { set: (_carrier, key, value) => proxyReq.setHeader(key, value) })
          }
          // A reused keep-alive socket whose peer went silent never completes the
          // upgrade on its own; bound that wait so the client socket is released
          // quickly. A fresh connection is left to AttachHandshake's wider deadline.
          const bindReusedSocketDeadline = () => {
            if (proxyReq.reusedSocket === true) this.bindRunnerHandshakeDeadline(proxyReq)
          }
          if (proxyReq.socket) bindReusedSocketDeadline()
          else proxyReq.once('socket', bindReusedSocketDeadline)
          upgradeReq.__boxliteAttachAudit?.bind(proxyReq)
          upgradeReq.__boxliteAttachHandshake?.bind(proxyReq)
          if (root) {
            // httpxy attaches its own verbatim non-upgrade `response` listener right after
            // `proxyReqWs` returns; detach only that listener before any response arrives so
            // `respondToRunnerWsError` can buffer and normalize the Runner's error body.
            const ownListeners = new Set(proxyReq.rawListeners('response'))
            queueMicrotask(() => {
              for (const listener of proxyReq.rawListeners('response')) {
                if (!ownListeners.has(listener)) {
                  proxyReq.removeListener('response', listener as (...args: unknown[]) => void)
                }
              }
            })
          }
        },
        open: (proxySocket) => {
          const upgradeReq = this.upgrades.get(proxySocket)
          if (upgradeReq) upgradeReq.__boxliteWsHandshakeSucceeded = true
          upgradeReq?.__boxliteRecordAttachHandshake?.(101, false)
          upgradeReq?.__boxliteWsConnect?.finish()
          upgradeReq?.__boxliteWsHandshake?.finish()
        },
        close: (_proxyRes, proxySocket) => {
          const upgradeReq = this.upgrades.get(proxySocket)
          if (!upgradeReq) return
          const earlyCloseError = new Error('runner socket closed before the upgrade completed')
          if (
            !upgradeReq.__boxliteWsHandshakeSucceeded &&
            (!upgradeReq.__boxliteClientSocket ||
              getPendingAttachRefusal(upgradeReq.__boxliteClientSocket) === undefined)
          ) {
            upgradeReq.__boxliteRecordAttachHandshake?.(undefined, false, earlyCloseError)
          }
          upgradeReq.__boxliteWsConnect?.finish('error', new Error('runner socket closed during handshake'))
          upgradeReq.__boxliteWsHandshake?.finish('error', new Error('runner socket closed during handshake'))
          upgradeReq.__boxliteWsRoot?.finish(
            upgradeReq.__boxliteWsHandshakeSucceeded === false ? 'error' : 'success',
            upgradeReq.__boxliteWsHandshakeSucceeded === false ? earlyCloseError : undefined,
          )
        },
        error: (error, req, socket) => {
          const upgradeReq = req as RunnerUpgradeRequest
          const { status, code, message } = runnerTransportError(error)
          const failure = new Error(code)
          upgradeReq.__boxliteWsConnect?.finish('error', failure)
          upgradeReq.__boxliteWsHandshake?.finish('error', failure)
          upgradeReq.__boxliteWsRoot?.finish('error', failure)
          if (upgradeReq.__boxliteWsHandshakeSucceeded) return
          if (upgradeReq.__boxliteWsHandshake) {
            respondAndClose(socket as Socket, status, { code, message })
          } else if (socket) {
            respondAndClose(socket as Socket, 500, internalError)
          }
        },
      },
    })
  }

  private bindRunnerHandshakeDeadline(proxyReq: ClientRequest): void {
    const clear = () => {
      clearTimeout(timer)
      proxyReq.off('upgrade', clear)
      proxyReq.off('response', clear)
      proxyReq.off('error', clear)
      proxyReq.off('close', clear)
    }
    const timer = setTimeout(() => {
      clear()
      proxyReq.destroy(Object.assign(new Error('runner websocket handshake timed out'), { code: 'ETIMEDOUT' }))
    }, REUSED_RUNNER_HANDSHAKE_TIMEOUT_MS)
    timer.unref()
    proxyReq.once('upgrade', clear)
    proxyReq.once('response', clear)
    proxyReq.once('error', clear)
    proxyReq.once('close', clear)
  }

  private proxyFor(target: string): RequestHandler {
    if (!target.toLowerCase().startsWith('https:')) return this.proxy
    this.tlsProxy ??= this.createProxy(this.proxyAgents.https)
    return this.tlsProxy
  }

  /**
   * Box, execution and optional tenant/org id when the URL is an `/attach` WS
   * upgrade. The tenant is the organization for JWT and ticket auth (an API key
   * carries its own org).
   */
  matchAttachPath(url: string | undefined): AttachMatch | null {
    if (!url) return null
    const groups = url.match(ATTACH_PATH)?.groups as AttachMatch | undefined
    if (!groups) return null
    return { boxId: groups.boxId, execId: groups.execId, tenant: groups.tenant }
  }

  /**
   * Resolve auth + box + runner, then hand the upgrade to the shared
   * proxy middleware. Closes the socket cleanly on any failure, and stops
   * once the client is gone.
   */
  async upgrade(req: IncomingMessage, socket: Socket, head: Buffer): Promise<void> {
    const timing = requestTiming(req)
    const match = this.matchAttachPath(req.url)
    if (!match) {
      respondAndClose(socket, 404, { message: 'Not Found' })
      return
    }

    const upgradeReq = req as RunnerUpgradeRequest
    const parent = propagation.extract(context.active(), req.headers)
    const route = match.execId ? CANONICAL_ATTACH_ROUTE : '/api/v1/boxes/:boxId/attach'
    let stage = 'validation'
    const root = startTimedOperation(
      'box.exec.ws',
      {
        component: BoxliteWsProxyService.name,
        method: 'upgrade',
        box_id: match.boxId,
        ...(match.execId && { execution_id: match.execId }),
        'http.request.method': req.method ?? 'GET',
        'http.route': match.tenant ? route.replace('/boxes/', '/:prefix/boxes/') : route,
      },
      { component: BoxliteWsProxyService.name, method: 'upgrade' },
      parent,
      false,
      SpanKind.SERVER,
    )
    let handshakeRecorded = false
    const onClientFinish = () => {
      const pending = getPendingAttachRefusal(socket)
      if (pending) recordAttachHandshake(pending.status)
    }
    const recordAttachHandshake = (statusCode?: number, disconnected = false, error?: unknown) => {
      if (handshakeRecorded) return
      handshakeRecorded = true
      socket.off('finish', onClientFinish)
      recordHttpServerRequestTelemetry({
        method: req.method ?? 'GET',
        scheme: 'encrypted' in socket && socket.encrypted === true ? 'https' : 'http',
        durationMs: Math.max(0, performance.now() - timing.monotonicStart),
        route,
        attachFailure:
          statusCode === 101
            ? undefined
            : {
                stage,
                reason: disconnected
                  ? 'client_disconnect'
                  : (getPendingAttachRefusal(socket)?.code ?? 'upstream_unavailable'),
              },
        operation: 'box.attach',
        statusCode: disconnected ? undefined : statusCode,
        disconnected,
        error,
        requestId: extractRequestId(req.headers),
        spanContext: root.ctx,
      })
    }
    const clientGone = () => (socket.destroyed ? (recordAttachHandshake(undefined, true), true) : false)
    socket.on('finish', onClientFinish)
    upgradeReq.__boxliteClientSocket = socket
    upgradeReq.__boxliteRecordAttachHandshake = recordAttachHandshake
    upgradeReq.__boxliteExecutionId = match.execId
    upgradeReq.__boxliteWsRoot = root
    upgradeReq.__boxliteWsHandshakeSucceeded = false
    let authentication: TimedOperation | undefined
    let lookup: TimedOperation | undefined
    let socketError: unknown
    socket.once('error', (error) => {
      socketError = error
      if (upgradeReq.__boxliteWsHandshakeSucceeded !== true) recordAttachHandshake(undefined, true)
      authentication?.finish('error', error)
      lookup?.finish('error', error)
      upgradeReq.__boxliteWsConnect?.finish('error', error)
      upgradeReq.__boxliteWsHandshake?.finish('error', error)
      root.finish('error', error)
    })
    socket.once('close', () => {
      if (upgradeReq.__boxliteWsHandshakeSucceeded !== true) {
        const status = socket.writableFinished ? getPendingAttachRefusal(socket)?.status : undefined
        recordAttachHandshake(status, status === undefined)
      }
      const error = new Error('client socket closed during handshake')
      authentication?.finish('error', error)
      lookup?.finish('error', error)
      upgradeReq.__boxliteWsConnect?.finish('error', error)
      upgradeReq.__boxliteWsHandshake?.finish('error', error)
      const upgradeFailed = upgradeReq.__boxliteWsHandshakeSucceeded === false
      root.finish(
        socketError !== undefined || upgradeFailed ? 'error' : 'success',
        socketError ?? (upgradeFailed ? new Error('client socket closed before the upgrade completed') : undefined),
      )
    })

    if (clientGone()) {
      root.finish('error', new Error('client socket closed before the upgrade completed'))
      return
    }
    if (req.headers['idempotency-key'] !== undefined) {
      root.finish('error', new Error('idempotency-key header not supported on attach upgrade'))
      respondAndClose(socket, 400, { message: 'Idempotency-Key is not supported for attach' })
      return
    }
    // Node removes the HTTP server's socket `error` listener before emitting `upgrade`,
    // and the proxy installs its own only once the runner request starts.
    const handshake = new AttachHandshake(socket)
    stage = 'authentication'
    authentication = startTimedOperation(
      'box.exec.ws_auth',
      { component: BoxliteWsProxyService.name, method: 'upgrade' },
      { component: BoxliteWsProxyService.name, method: 'upgrade' },
      root.ctx,
    )
    if (clientGone()) {
      const error = new Error('client socket closed during authentication')
      authentication.finish('error', error)
      root.finish('error', error)
      return
    }
    let authFinished = false
    try {
      // Browsers cannot set `Authorization` on a WebSocket; they send a ticket.
      const auth = await context.with(authentication.ctx, () =>
        req.headers['authorization'] ? this.authenticate(req, match.tenant) : this.authenticateTicket(req, match),
      )

      if (socket.destroyed) return
      if (!auth) {
        const unauthorized = { message: 'Unauthorized', code: 'unauthenticated' }
        authentication.finish('error', unauthorized)
        root.finish('error', unauthorized)
        respondAndClose(socket, 401, unauthorized)
        return
      }
      authentication.finish()
      authFinished = true
      // The runner authenticates the proxy, not the ticket. Drop it before
      // anything below can log the URL or forward it to the runner.
      stage = 'validation'
      const parsed = new URL(req.url ?? '', 'http://attach.invalid')
      parsed.searchParams.delete('ticket')
      req.url = parsed.pathname + parsed.search
      const stdin = parsed.searchParams.getAll('stdin')
      if (stdin.length > 1 || (stdin.length === 1 && !['0', '1', 'false', 'true'].includes(stdin[0]))) {
        const message = 'stdin must be a single 0, 1, false or true'
        root.finish('error', new Error(message))
        respondAndClose(socket, 400, { message, code: 'invalid_argument' })
        return
      }

      stage = 'lookup'
      lookup = startTimedOperation(
        'box.exec.ws_lookup',
        {
          component: BoxliteWsProxyService.name,
          method: 'upgrade',
          ...(match.execId && { execution_id: match.execId }),
        },
        { component: BoxliteWsProxyService.name, method: 'upgrade' },
        root.ctx,
      )
      if (socket.destroyed) {
        const error = new Error('client socket closed during lookup')
        lookup.finish('error', error)
        root.finish('error', error)
        return
      }
      // A ticket used with a Box name needs the scoped lookup to verify its grant.
      if (auth.ticketBoxId === undefined || auth.ticketBoxId === match.boxId)
        billingAdmission.assertAllowed(auth.organization.id)
      const box = await context.with(lookup.ctx, () =>
        this.boxService.findOneByIdOrName(match.boxId, auth.organization.id),
      )
      if (socket.destroyed) return
      if (!box) throw new NotFoundException('Box not found')
      if (!isBoxCommerciallyAdmitted(box)) {
        // Every sibling early-return finishes its spans; leaving them open
        // here would strand the trace with an unended lookup.
        const error = new Error('box not commercially admitted')
        lookup.finish('error', error)
        root.finish('error', error)
        respondAndClose(socket, 409, { message: 'Box is not commercially admitted' })
        return
      }
      root.setAttributes({ box_id: box.id })
      lookup.setAttributes({ box_id: box.id })
      // A ticket names the box it was issued for, by id; the URL may use a name.
      if (auth.ticketBoxId !== undefined && auth.ticketBoxId !== box.id) {
        throw new NotFoundException('Box not found')
      }
      billingAdmission.assertAllowed(box.organizationId)
      if (!box.runnerId) {
        const refusal = boxResumeRefusal(box)
        if (refusal) throw refusal
        throw new ServiceUnavailableException('No Runner is assigned to the Box')
      }
      if (box.autoResume) {
        stage = 'resume'
        await context.with(lookup.ctx, () =>
          this.autoResume.ensureReady(box, auth.organization, undefined, timing, false, 'attach'),
        )
        if (socket.destroyed) return
      } else if (box.state === BoxState.ERROR) {
        // The Runner may still have a live session. Only use the cause if it refuses the upgrade.
        upgradeReq.__boxliteFailedBox = box
      }
      stage = 'lookup'
      // Opening a WS attach is user activity,
      // so the autostop cron does not reap a session that's still connected.
      // Best-effort: do not fail the upgrade if this errors.
      billingAdmission.assertAllowed(box.organizationId)
      this.boxService.updateLastActivityAt(box.id, new Date(), false, 'heartbeat').catch((err) => {
        const { error } = attachRefusal(err)
        this.logger.warn(`attach activity update failed route=${route} stage=activity code=${error.code}`)
      })
      void this.keepAwake(socket, box.id, box.organizationId)
      const runner = await context.with(lookup.ctx, () => this.runnerService.findOne(box.runnerId))
      if (socket.destroyed) return
      if (!runner) throw new HttpException(internalError, 500)
      lookup.finish()
      upgradeReq.__boxliteRunner = runner
      upgradeReq.__boxliteRunnerBoxId = box.id
      // The audit insert is queued behind the upgrade, never ahead of it: a slow
      // audit write must not hold the client's handshake.
      const session = AttachAuditSession.start(
        this.auditService,
        socket,
        {
          actorId: auth.user.id,
          actorEmail: auth.user.email ?? '',
          organizationId: auth.organization.id,
          targetId: box.id,
        },
        match.execId,
      )
      if (!session) {
        recordAttachHandshake(undefined, true)
        root.finish('error', new Error('client socket closed before the upgrade completed'))
        return
      }
      billingAdmission.assertAllowed(box.organizationId)
      upgradeReq.__boxliteAttachAudit = session
      upgradeReq.__boxliteAttachHandshake = handshake
      stage = 'runner'
      const proxy = this.proxyFor(runner.apiUrl || runner.proxyUrl || '')
      ;(
        proxy as unknown as {
          upgrade: (req: IncomingMessage, socket: Socket, head: Buffer) => void
        }
      ).upgrade(req, socket, head)
    } catch (err) {
      const { error, status, retryAfter } = attachRefusal(err)
      // Dependency messages can contain credentials. Spans also record the supplied exception.
      const failure = new Error(`upgrade failed route=${route} stage=${stage} code=${error.code}`)
      if (!authFinished) authentication.finish('error', failure)
      else lookup?.finish('error', failure)
      root.finish('error', failure)
      if (err instanceof InsufficientBalanceError) {
        respondAndClose(socket, status, {
          ...error,
          statusCode: status,
          timestamp: new Date().toISOString(),
          path: req.url?.split('?')[0],
        })
        return
      }
      if (status >= 500) this.logger.warn(failure.message)
      respondAndClose(socket, status, error, retryAfter)
    }
  }

  /**
   * A person can watch a terminal agent work for hours without typing, so the open terminal is the activity.
   * Runs beside the handshake: other Boxes don't wait for the lookup, and its failure refuses nobody.
   */
  private async keepAwake(socket: Socket, boxId: string, organizationId: string): Promise<void> {
    try {
      if (!(await this.boxService.isTerminalAgent(boxId))) return
    } catch {
      this.logger.warn(`terminal agent lookup failed box=${boxId}`)
      return
    }
    if (socket.destroyed) return
    const seen = () => {
      if (billingAdmission.isBlocked(organizationId)) return
      this.boxService
        .updateLastActivityAt(boxId, new Date(), false, 'heartbeat')
        .catch(() => this.logger.warn(`terminal activity update failed box=${boxId}`))
    }
    const timer = setInterval(seen, TERMINAL_ACTIVITY_MS)
    timer.unref()
    socket.once('close', () => {
      clearInterval(timer)
      seen()
    })
  }

  /**
   * Inline authentication + authorization for WS upgrades, mirroring the API-key
   * + JWT halves of CombinedAuthGuard. Browsers, which cannot send the header,
   * use `authenticateTicket` instead. Beyond org membership it requires the
   * box-write permission: `/attach` streams to an execution's stdin (interactive
   * exec), so it is gated like the HTTP exec routes on `BoxliteProxyController`,
   * which now carry `write:boxes`. It applies the same policy as
   * OrganizationResourceActionGuard — a system admin and an interactive owner
   * without an API key are exempt — so the user's system role is resolved here
   * just as the HTTP strategies resolve it.
   * Invalid credentials return null. Authorization and dependency failures throw.
   *
   * API key: the bearer must be a non-expired API key. A non-admin user must
   * still be a member of the key's organization and carry write:boxes; a system
   * admin is admitted without either. Member removal and user deletion revoke
   * the affected keys; the membership check also rejects keys left behind by
   * older deletion paths. The URL tenant is ignored (key is scoped).
   *
   * JWT (OIDC): when the bearer is not an API key, verify it via `JwtStrategy`
   * (same JWKS/issuer/audience as the HTTP path). A JWT carries no org, so the
   * organization is taken from the URL `{prefix}` (`urlTenant`); a request with
   * no tenant (or the legacy `default`) is rejected since the org is ambiguous
   * for a multi-org user. Authorization then applies identically to the API-key
   * path. `jwtStrategy` is absent when `skipConnections` is set.
   *
   * API-key and user reads share ApiKeyStrategy's Redis entries without its
   * last-used write or machine-credential fallbacks. Organization and membership
   * reads share the OrganizationAccessGuard caches' keys, TTL and invalidation,
   * and resolve concurrently.
   */
  private async authenticate(req: IncomingMessage, urlTenant?: string): Promise<AttachAuth | null> {
    const header = req.headers.authorization
    const headerValue = Array.isArray(header) ? header[0] : header
    if (!headerValue || !/^bearer\s+/i.test(headerValue)) return null
    const token = headerValue.replace(/^bearer\s+/i, '').trim()
    if (!token) return null

    // JWT-shaped tokens skip the API-key lookup, as they do for Passport.
    const apiKey = JWT_REGEX.test(token)
      ? null
      : await this.apiKeyStrategy.findApiKey(token).catch((error) => {
          if (error instanceof UnauthorizedException || error instanceof NotFoundException) return null
          throw error
        })
    if (apiKey) {
      const user = await this.findUser(apiKey.userId)
      if (!user) return null
      const organization = await this.resolveAttachOrganization(user, apiKey.organizationId, apiKey)
      return { organization, user }
    }

    if (!this.jwtStrategy || !urlTenant || urlTenant === 'default') return null
    const verified = await this.jwtStrategy.verifyToken(token).catch((error: unknown) => {
      const { code } = reportedBy(error)
      if (
        isUnreachable(error) ||
        ['EAI_AGAIN', 'ERR_JWKS_TIMEOUT', 'ERR_JWKS_INVALID', 'ERR_JOSE_GENERIC'].includes(code)
      ) {
        throw new ServiceUnavailableException('The JWT verification provider is unavailable')
      }
      if (code === 'ERR_JOSE_ALG_NOT_ALLOWED' || /^ERR_(JWS_|JWT_|JWKS_NO_MATCHING_KEY)/.test(code)) return undefined
      throw error
    })
    const userId = verified && jwtUserId(verified)
    if (!userId) return null

    const user = await this.findUser(userId)
    if (!user) return null
    const organization = await this.resolveAttachOrganization(user, urlTenant).catch((error) => {
      if (reportedBy(error).code !== '22P02') throw error
      throw new BadRequestException('Invalid organization ID')
    })
    return { organization, user }
  }

  /** The cached user, except that a cached administrator role is confirmed against the live row first. */
  private async findUser(userId: string): Promise<User | null> {
    const cached = await this.apiKeyStrategy.findUser(userId)
    if (!cached) return null
    if (cached.role !== SystemRole.ADMIN) return this.attachUser(cached)
    const live = await this.apiKeyStrategy.findUserUncached(userId).catch((error) => {
      if (reportedOutage(error) === 'database_error') {
        throw new ServiceUnavailableException({
          message: 'Administrator verification is temporarily unavailable',
          code: 'database_error',
        })
      }
      throw error
    })
    return live ? this.attachUser(live) : null
  }

  private attachUser(cached: ApiKeyUserCache): User {
    return Object.assign(Object.create(User.prototype), {
      id: cached.userId,
      role: cached.role,
      email: cached.email,
    }) as User
  }

  /**
   * Authorize an attach upgrade with OrganizationResourceActionGuard's policy,
   * which the WS upgrade never reaches. A system admin is not organization-scoped
   * and is admitted without membership, exactly as OrganizationAccessGuard admits
   * it on the HTTP path. Everyone else must be a current member and must carry
   * write:boxes (an org owner without an API key is exempt). Attach streams to an
   * execution's stdin, i.e. interactive exec. Resolves the organization and the
   * membership concurrently and returns the organization when admitted.
   */
  private async resolveAttachOrganization(
    user: User,
    organizationId: string,
    apiKey?: ApiKey,
    boundOrganization = apiKey !== undefined,
  ): Promise<Organization> {
    this.accessCache ??= new OrganizationAccessCache(this.redis)
    const organization = this.accessCache.getOrganization(organizationId, () =>
      this.organizationService.findOne(organizationId),
    )
    const membership =
      user.role === SystemRole.ADMIN
        ? undefined
        : this.accessCache.getOrganizationUser(organizationId, user.id, () =>
            this.organizationUserService.findOne(organizationId, user.id),
          )
    const [resolvedOrganization, resolvedMembership] = await Promise.all([organization, membership])
    if (!resolvedOrganization) {
      if (boundOrganization) throw new HttpException(internalError, 500)
      throw new NotFoundException('Organization not found')
    }
    if (
      user.role !== SystemRole.ADMIN &&
      (!resolvedMembership ||
        !hasOrganizationResourcePermissions(
          { role: user.role, organizationUser: resolvedMembership, apiKey },
          ATTACH_REQUIRED_PERMISSIONS,
        ))
    ) {
      throw new HttpException({ message: 'Permission denied', code: 'permission_denied' }, 403)
    }
    return resolvedOrganization
  }

  /**
   * Ticket auth for browsers (see `AttachTicketService`). The ticket is spent
   * on first use whatever the outcome, must name this execution and, when the
   * URL names one, the URL's organization (a prefix-less or `default` URL was
   * resolved to the grant's org when the ticket was issued). Its credential
   * must still pass `resolveAttachOrganization`: the API key that bought it, which
   * must still exist and be unexpired, or else the user, as on the JWT path.
   */
  private async authenticateTicket(req: IncomingMessage, match: AttachMatch): Promise<AttachAuth | null> {
    const ticket = new URL(req.url ?? '', 'http://attach.invalid').searchParams.get('ticket')
    if (!ticket) return null
    const grant = await this.attachTickets.consume(ticket)
    if (!grant) return null
    if (!match.execId || grant.execId !== match.execId) throw new NotFoundException('Execution not found')
    if (match.tenant && match.tenant !== 'default' && grant.organizationId !== match.tenant) {
      throw new NotFoundException('Organization not found')
    }
    const user = await this.findUser(grant.userId)
    if (!user) return null
    let apiKey: ApiKey | undefined
    if (grant.apiKeyHash) {
      apiKey = await this.apiKeyStrategy.findApiKeyByHash(grant.apiKeyHash).catch((error) => {
        if (error instanceof UnauthorizedException || error instanceof NotFoundException) return undefined
        throw error
      })
      if (!apiKey || apiKey.organizationId !== grant.organizationId || apiKey.userId !== grant.userId) return null
    }
    const organization = await this.resolveAttachOrganization(user, grant.organizationId, apiKey, true)
    return { organization, user, ticketBoxId: grant.boxId }
  }
}
