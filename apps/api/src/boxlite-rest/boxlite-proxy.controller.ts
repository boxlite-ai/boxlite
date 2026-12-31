/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import axios from 'axios'
import { AgentIndex, requireConsole } from './agent-console'
import { BoxModels, narrow } from '../agent-model/box-models.service'
import type { Agent } from 'node:http'
import { BillingAdmissionGuard } from '../box/guards/billing-admission.guard'
import { billingAdmission } from '../box/services/billing-admission'
import { InsufficientBalanceError } from '../box/errors/insufficient-balance.error'
import { Audit, AUDIT_TARGET_ID } from '../audit/decorators/audit.decorator'
import { AuditAction } from '../audit/enums/audit-action.enum'
import { AuditTarget } from '../audit/enums/audit-target.enum'
import {
  Controller,
  All,
  Get,
  Delete,
  Param,
  Req,
  Res,
  Next,
  UseGuards,
  Logger,
  BadRequestException,
  ConflictException,
  type RawBodyRequest,
  InternalServerErrorException,
  NotFoundException,
  NotImplementedException,
  HttpCode,
  HttpStatus,
  Post,
  Query,
  Body,
  Header,
  Optional,
  Patch,
  BadGatewayException,
  HttpException,
} from '@nestjs/common'
import { ApiTags, ApiBearerAuth, ApiExcludeController } from '@nestjs/swagger'
import { createProxyMiddleware, fixRequestBody } from 'http-proxy-middleware'
import { Request, Response, NextFunction } from 'express'
import { STATUS_CODES, type IncomingMessage } from 'node:http'
import { context, propagation, type Context as TelemetryContext } from '@opentelemetry/api'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { delegatedSource } from '../auth/mcp-delegation'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { RequiredOrganizationResourcePermissions } from '../organization/decorators/required-organization-resource-permissions.decorator'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { AuthContext } from '../common/decorators/auth-context.decorator'
import { OrganizationAuthContext } from '../common/interfaces/auth-context.interface'
import { BoxService, ProxyAdmission } from '../box/services/box.service'
import { RunnerService } from '../box/services/runner.service'
import {
  AUTO_RESUMABLE_STATES,
  BoxAutoResumeService,
  requireTunnelReadiness,
} from '../box/services/box-auto-resume.service'
import { BoxState } from '../box/enums/box-state.enum'
import { BoxDesiredState } from '../box/enums/box-desired-state.enum'
import { isBoxCommerciallyAdmitted } from '../box/utils/box-admission.util'
import { reportedBoxState } from '../box/utils/box-state.util'
import { Box } from '../box/entities/box.entity'
import { Runner } from '../box/entities/runner.entity'
import { OrganizationService } from '../organization/services/organization.service'
import { TunnelService } from '../box/services/tunnel.service'
import { PrepareTunnelDto } from '../box/dto/tunnel.dto'
import { RunnerProxyAgents } from './runner-proxy-agents'
import type { AutoResumeEntry } from '../box/services/box-auto-resume.service'
import { captureRequestExecMode, getRequestExecMode } from '../common/utils/http-telemetry.util'
import { requestTiming } from '../common/utils/request-timing.util'
import { startRunnerConnectionInstrumentation } from './runner-connection-telemetry'
import { requestContext, UserContext } from '../common/decorators/user-context.decorator'
import { Context } from '../common/context/context'
import { recordBusinessEvent, recordOutcomes } from '../common/utils/business-event.util'
import { noEffect } from '../common/replay-no-effect'
import { ReplayParseIntPipe, ReplayValidationPipe } from '../common/replay-validation.pipe'
import { trackReplayUpstream } from './request-replay-response'
import { AgentRoute, createAgentProxy, runnerUnavailable } from './agent-proxy'
import { startTimedOperation, TimedOperation, withResponseInstrumentation } from '../common/decorators/otel.decorator'
import { BoxReadinessError } from '../box/errors/box-readiness.error'
import { RunnerErrorBody } from './runner-error-body'
import {
  runnerResponseError,
  runnerTransportError,
  transientRetryAfterSeconds,
} from '../exceptions/dependency-outage.exception'
import { respondToUploadCreation, unavailableFileUpload, UPLOAD_ID, validateFileUploadChunk } from './file-upload-http'
import { TypedConfigService } from '../config/typed-config.service'

const RUNNER_ROUTE = Symbol('runnerRoute')
const EXECUTION_RUNNER_PATH = /^\/v1\/boxes\/[^/]+\/(?:exec|executions)(?:\/|$)/
type RunnerProxyRequest = Request & {
  [RUNNER_ROUTE]: {
    target: string
    agent: Agent
    path: string
    apiKey: string
    timeout: number
    boxId: string
    context: TelemetryContext
    metricAttributes?: Record<string, string>
    upload?: 'create' | 'chunk' | 'session'
    uploadHeaders?: Record<string, string>
    uploadCreate?: { locationPath: string; next: NextFunction }
  }
}

type ProxyActivityPolicy = { activity: boolean; autoResume: boolean; guestWork?: boolean }
const GUEST_WORK: ProxyActivityPolicy = { activity: true, autoResume: true, guestWork: true }
const USER_OPERATION: ProxyActivityPolicy = { activity: true, autoResume: true }
const OBSERVATION_ONLY: ProxyActivityPolicy = { activity: false, autoResume: false }
// Allow up to 300s sync exec plus auto-resume, network, and kill overhead.
const EXEC_PROXY_TIMEOUT_MS = 6 * 60 * 1000
const SYNC_EXEC_CAPABILITY = 'sync-exec'

function requireSyncExecCapability(runner: Runner, boxId: string): void {
  if (!runner.capabilities?.includes(SYNC_EXEC_CAPABILITY)) {
    throw new NotImplementedException(`Runner for box ${boxId} does not support synchronous exec`)
  }
}

// The runner can implicitly boot a stopped box on exec, so disabled cloud
// auto-resume must be enforced before forwarding the request.
function requireExecReady(box: Box, boxId: string): void {
  if (!box.autoResume && (reportedBoxState(box) !== BoxState.STARTED || box.desiredState !== BoxDesiredState.STARTED)) {
    if (box.state === BoxState.ERROR) throw new BoxReadinessError(box, box.id)
    throw new ConflictException(`Box ${boxId} is not running and auto-resume is disabled; start it first`)
  }
}

// A read that must never boot or wake a Box: the runner can implicitly start a
// stopped one, so only a Box that runs and is meant to keep running is read.
function requireRunning(box: Box, boxId: string): void {
  if (reportedBoxState(box) === BoxState.STARTED && box.desiredState === BoxDesiredState.STARTED) return
  if (box.state === BoxState.ERROR) throw new BoxReadinessError(box, box.id)
  throw new ConflictException(`Box ${boxId} is not running; start it first`)
}

const RUNNER_ERROR_BODY_TIMEOUT_MS = 2_000

async function respondToRunnerError(
  upstream: IncomingMessage,
  response: Response,
  syncExec: boolean,
  keepRunnerEnvelope: boolean,
): Promise<void> {
  const body = new RunnerErrorBody()
  const abortUpstream = () => {
    if (!upstream.destroyed) upstream.destroy()
  }
  response.once('close', abortUpstream)
  const deadline = setTimeout(() => {
    // httpxy closes the client if an incomplete upstream closes first.
    // Flush the status fallback before the response close handler cancels the read.
    if (!response.headersSent && !response.destroyed) sendRunnerError(upstream, response, syncExec, keepRunnerEnvelope)
  }, RUNNER_ERROR_BODY_TIMEOUT_MS)
  try {
    // An early break must leave cancellation to the downstream close handler.
    for await (const chunk of upstream.iterator({ destroyOnReturn: false })) {
      if (!body.append(chunk)) break
    }
  } catch (error) {
    if (response.headersSent || response.destroyed) return
    const { status, code, message } = runnerTransportError(error)
    response.status(status).json({ error: STATUS_CODES[status], message, code })
    return
  } finally {
    clearTimeout(deadline)
    if (upstream.readableEnded || upstream.destroyed) response.off('close', abortUpstream)
  }
  if (response.headersSent || response.destroyed) return
  sendRunnerError(upstream, response, syncExec, keepRunnerEnvelope, body)
}

function sendRunnerError(
  upstream: IncomingMessage,
  response: Response,
  syncExec: boolean,
  keepRunnerEnvelope: boolean,
  body = new RunnerErrorBody(),
): void {
  const { payload, envelope, detail, message, legacy } = body.parse()
  const failure = runnerResponseError(upstream.statusCode ?? 502, detail.code)
  const { code } = failure
  const status = syncExec && failure.status === 400 && code === 'unsupported' ? 501 : failure.status
  const fallback = STATUS_CODES[status] ?? 'Runner request failed'
  for (const [name, value] of Object.entries(upstream.headers)) {
    if (value !== undefined && (name.startsWith('x-') || name === 'allow' || name === 'retry-after')) {
      response.setHeader(name, value)
    }
  }
  if (upstream.headers['retry-after'] === undefined) {
    const retryAfter = transientRetryAfterSeconds(status, code)
    if (retryAfter !== undefined) response.setHeader('Retry-After', retryAfter.toString())
  }
  // A rejection of the platform credential is a gateway failure; its reason stays with the platform.
  if (upstream.statusCode === 401) {
    response.status(status).json({ error: fallback, message: fallback, code })
    return
  }
  // File, metrics and SSH routes declare the Runner's envelope, which names the class where clients
  // read it. A valid one is answered as given; exec routes and every other answer take the hosted shape.
  if (keepRunnerEnvelope && envelope && code === detail.code && typeof detail.message === 'string') {
    response.status(status).json(payload)
    return
  }
  response.status(status).json({
    error: fallback,
    message: message ?? legacy ?? fallback,
    code,
    ...(typeof detail.boxId === 'string' ? { boxId: detail.boxId } : {}),
  })
}

function requireFileUploadReady(box: Box): void {
  if (!box.autoResume && (reportedBoxState(box) !== BoxState.STARTED || box.desiredState !== BoxDesiredState.STARTED)) {
    throw unavailableFileUpload()
  }
}

// SSH configure may wake a box only the way auto-resume would, and only onto
// the image's default command: a box with an explicit cmd/entrypoint must be
// started first, as the SDKs require (openapi `configureSsh`). Joining a start
// already in flight is fine; submitting one is not.
function refuseImplicitSshStart(box: Box, boxId: string): void {
  const state = reportedBoxState(box)
  if (state === BoxState.STARTED && box.desiredState === BoxDesiredState.STARTED) {
    return
  }
  if (!box.autoResume) {
    throw new ConflictException(`Box ${boxId} is not running and auto-resume is disabled; start it first`)
  }
  if (state !== BoxState.STARTED && !AUTO_RESUMABLE_STATES.includes(state)) {
    throw new ConflictException(`Box ${boxId} is not running (state: ${state})`)
  }
  const submitsStart =
    state === BoxState.STOPPED || state === BoxState.STOPPING || box.desiredState === BoxDesiredState.STOPPED
  if (submitsStart && (box.cmd?.length || box.entrypoint?.length)) {
    throw new ConflictException(`Box ${boxId} has an explicit cmd or entrypoint; start it before configuring SSH`)
  }
}

// SSH status never starts a box. The runner answers a stopped box's
// disabled status itself; a box between states has no answer to give yet.
function requireSshObservable(box: Box, boxId: string): void {
  if (box.state !== BoxState.STARTED && box.state !== BoxState.STOPPED) {
    throw new ConflictException(`Box ${boxId} is ${box.state}; SSH can be read once it is started or stopped`)
  }
}
/** A proxied call that is a business operation: a command started, or files uploaded. */
type ProxiedOperation = 'box.exec' | 'box.file_upload'

function requireSshRunning(box: Box, boxId: string): void {
  const state = reportedBoxState(box)
  if (state !== BoxState.STARTED || box.desiredState !== BoxDesiredState.STARTED) {
    throw new ConflictException(`Box ${boxId} is not running (state: ${state}); start it before changing SSH`)
  }
}

// Spec-first surface (openapi/box.openapi.yaml). Must stay out of the product
// spec: @All() expands to the SEARCH verb, which OpenAPI 3.0 cannot express.
@ApiExcludeController()
@ApiTags('BoxLite REST')
@Controller(['v1/boxes', 'v1/:prefix/boxes'])
@UseGuards(CombinedAuthGuard, OrganizationResourceActionGuard)
@ApiBearerAuth()
export class BoxliteProxyController {
  private readonly logger = new Logger(BoxliteProxyController.name)

  private agentProxy?: ReturnType<typeof createAgentProxy>

  private readonly proxyTimings = new WeakMap<
    Request,
    { connection: TimedOperation; upstream: TimedOperation; ttfb: TimedOperation }
  >()

  private readonly proxyCloseHandlers = new WeakMap<Request, () => void>()

  private readonly runnerProxy = this.createRunnerProxy(false)

  private readonly uploadCreateProxy = this.createRunnerProxy(true)

  private createRunnerProxy(selfHandleResponse: boolean) {
    return createProxyMiddleware<RunnerProxyRequest, Response>({
      secure: false,
      changeOrigin: true,
      autoRewrite: true,
      selfHandleResponse,
      router: (req, _res, options) => {
        // The middleware gives each request its own options copy before routing.
        const route = req[RUNNER_ROUTE]
        options.proxyTimeout = route.timeout
        options.agent = route.agent
        options.headers = {
          ...options.headers,
          authorization: `Bearer ${route.apiKey}`,
          ...route.uploadHeaders,
        }
        return route.target
      },
      pathRewrite: (_path, req) => req[RUNNER_ROUTE].path,
      on: {
        proxyReq: (outgoing, req, res, options) => {
          const target = req[RUNNER_ROUTE].target
          const protocol = target.toLowerCase().startsWith('https:') ? 'https' : 'http'
          const attributes = {
            component: BoxliteProxyController.name,
            method: 'proxyToRunner',
            box_id: req[RUNNER_ROUTE].boxId,
            'runner.protocol': protocol,
            ...(typeof req.params?.execId === 'string' ? { execution_id: req.params.execId } : {}),
          }
          const metricAttributes: Record<string, string> = {
            component: BoxliteProxyController.name,
            method: 'proxyToRunner',
            protocol,
            reused_socket: 'unknown',
            ...req[RUNNER_ROUTE].metricAttributes,
          }
          const parent = req[RUNNER_ROUTE].context
          const upstream = startTimedOperation('box.runner_proxy_upstream', attributes, metricAttributes, parent)
          this.proxyTimings.set(req, {
            connection: startRunnerConnectionInstrumentation(
              'box.runner_proxy_connect',
              outgoing,
              protocol,
              attributes,
              metricAttributes,
              upstream.ctx,
            ),
            upstream,
            ttfb: startTimedOperation('box.runner_proxy_ttfb', attributes, metricAttributes, parent),
          })
          const onClientClose = () => {
            if (res.writableFinished) return
            res.off('close', onClientClose)
            const error = new Error('client closed before upstream response')
            const timing = this.proxyTimings.get(req)
            timing?.connection.finish('error', error)
            timing?.ttfb.finish('error', error)
            timing?.upstream.finish('error', error)
          }
          this.proxyCloseHandlers.set(req, onClientClose)
          res.once('close', onClientClose)
          if (res.destroyed && !res.writableFinished) onClientClose()
          const recordSocket = () => {
            const reused = outgoing.reusedSocket === true
            metricAttributes.reused_socket = String(reused)
            const timing = this.proxyTimings.get(req)
            timing?.upstream.setAttributes({ 'runner.reused_socket': reused })
            timing?.ttfb.setAttributes({ 'runner.reused_socket': reused })
          }
          outgoing.once('socket', recordSocket)
          if (outgoing.socket) recordSocket()
          outgoing.setHeader('Authorization', `Bearer ${req[RUNNER_ROUTE].apiKey}`)
          if (!selfHandleResponse) {
            outgoing.prependOnceListener('response', (upstream: IncomingMessage) => {
              if ((upstream.statusCode ?? 502) < 400) return
              // Detach the pre-response close handler before self-handling the error body so
              // writing our own error response does not look like an early client/lease abort.
              res.off('close', onClientClose)
              this.proxyCloseHandlers.delete(req)
              const timing = this.proxyTimings.get(req)
              this.proxyTimings.delete(req)
              const responseAttributes = { 'http.status_code': upstream.statusCode ?? 502 }
              timing?.ttfb.finish('error', undefined, responseAttributes)
              upstream.once('end', () => timing?.upstream.finish('error', undefined, responseAttributes))
              upstream.once('error', (error) => timing?.upstream.finish('error', error))
              upstream.once('close', () => {
                if (!upstream.readableEnded) {
                  timing?.upstream.finish('error', new Error('upstream response closed early'))
                }
              })
              // httpxy uses these per-request options after emitting the response event.
              options.selfHandleResponse = true
              void respondToRunnerError(
                upstream,
                res,
                req[RUNNER_ROUTE].path.endsWith('/exec') && getRequestExecMode(req) === 'sync',
                !EXECUTION_RUNNER_PATH.test(req[RUNNER_ROUTE].path),
              )
            })
          }
          propagation.inject(upstream.ctx, {}, { set: (_carrier, key, value) => outgoing.setHeader(key, value) })
          outgoing.once('timeout', () => {
            const error = new Error('upstream request timed out')
            const timing = this.proxyTimings.get(req)
            timing?.connection.finish('timeout', error)
            timing?.ttfb.finish('timeout', error)
            timing?.upstream.finish('timeout', error)
            if (!res.headersSent && !res.destroyed) {
              res.status(504).json({ error: STATUS_CODES[504], message: 'Runner request timed out', code: 'timeout' })
            }
          })
          outgoing.once('error', (error) => {
            res.off('close', onClientClose)
            const timing = this.proxyTimings.get(req)
            timing?.connection.finish('error', error)
            timing?.ttfb.finish('error', error)
            timing?.upstream.finish('error', error)
          })
          if (req[RUNNER_ROUTE].upload !== 'chunk') fixRequestBody(outgoing, req)
        },
        proxyRes: (proxyRes, request, response) => {
          const timing = this.proxyTimings.get(request)
          this.proxyTimings.delete(request)
          const responseAttributes = { 'http.status_code': proxyRes.statusCode ?? 0 }
          const onClientClose = this.proxyCloseHandlers.get(request)
          this.proxyCloseHandlers.delete(request)
          if (onClientClose) response.off('close', onClientClose)
          trackReplayUpstream(proxyRes, request, response)
          timing?.ttfb.finish((proxyRes.statusCode ?? 500) >= 400 ? 'error' : 'success', undefined, responseAttributes)
          proxyRes.once('end', () => {
            timing?.upstream.finish(
              (proxyRes.statusCode ?? 500) >= 400 ? 'error' : 'success',
              undefined,
              responseAttributes,
            )
          })
          proxyRes.once('error', (error) => {
            timing?.ttfb.finish('error', error)
            timing?.upstream.finish('error', error)
          })
          proxyRes.once('close', () => {
            if (!proxyRes.readableEnded) {
              const error = new Error('upstream response closed early')
              timing?.ttfb.finish('error', error)
              timing?.upstream.finish('error', error)
            }
          })
          const uploadCreate = selfHandleResponse ? request[RUNNER_ROUTE]?.uploadCreate : undefined
          if (uploadCreate) {
            void respondToUploadCreation(proxyRes, response, uploadCreate.locationPath).catch((error: unknown) => {
              if (!response.destroyed && !response.headersSent) {
                uploadCreate.next(
                  error instanceof HttpException ? error : new BadGatewayException('Invalid Runner upload response'),
                )
              }
            })
          }
        },
        error: (error: Error & { code?: string }, req, res) => {
          const timing = this.proxyTimings.get(req)
          this.proxyTimings.delete(req)
          const { status, message, code } = runnerTransportError(error)
          const outcome = status === 504 ? 'timeout' : 'error'
          timing?.connection.finish(outcome, error)
          timing?.ttfb.finish(outcome, error)
          timing?.upstream.finish(outcome, error)
          if (res && 'status' in res && !res.headersSent && !res.destroyed) {
            res.status(status).json({ error: STATUS_CODES[status], message, code })
          }
        },
      },
    })
  }

  constructor(
    private readonly boxService: BoxService,
    private readonly runnerService: RunnerService,
    private readonly autoResume: BoxAutoResumeService,
    private readonly tunnelService: TunnelService,
    private readonly proxyAgents: RunnerProxyAgents,
    private readonly organizationService: OrganizationService,
    @Optional() private readonly agentIndex?: AgentIndex,
    @Optional() private readonly config?: TypedConfigService,
    @Optional() private readonly boxModels?: BoxModels,
  ) {}

  @AgentRoute(Post, '', AuditAction.CREATE_AGENT)
  @UseGuards(BillingAdmissionGuard)
  createAgent(@Req() req: Request, @Res() res: Response, @Next() next: NextFunction) {
    return this.proxyAgent(req, res, next, { policy: GUEST_WORK })
  }

  @AgentRoute(Get, '')
  listAgents(@Req() req: Request, @Res() res: Response, @Next() next: NextFunction) {
    return this.proxyAgent(req, res, next, { policy: OBSERVATION_ONLY, admit: requireRunning })
  }

  @AgentRoute(Get, '/:agentId/state')
  getAgentState(@Req() req: Request, @Res() res: Response, @Next() next: NextFunction) {
    return this.proxyAgent(req, res, next, { policy: OBSERVATION_ONLY, admit: requireRunning })
  }

  @AgentRoute(Get, '/:agentId/items')
  listAgentItems(@Req() req: Request, @Res() res: Response, @Next() next: NextFunction) {
    return this.proxyAgent(req, res, next, { policy: OBSERVATION_ONLY, admit: requireRunning })
  }

  @AgentRoute(Get, '/:agentId/models')
  listAgentModels(@Req() req: Request, @Res() res: Response, @Next() next: NextFunction) {
    return this.proxyAgent(req, res, next, { policy: OBSERVATION_ONLY, admit: requireRunning })
  }

  @AgentRoute(Get, '/:agentId')
  getAgent(@Req() req: Request, @Res() res: Response, @Next() next: NextFunction) {
    return this.proxyAgent(req, res, next)
  }

  @AgentRoute(Post, '/:agentId/close', AuditAction.CLOSE_AGENT)
  closeAgent(@Req() req: Request, @Res() res: Response, @Next() next: NextFunction) {
    return this.proxyAgent(req, res, next)
  }

  @AgentRoute(Post, '/:agentId/turns', AuditAction.SEND_AGENT_TURN)
  @UseGuards(BillingAdmissionGuard)
  sendAgentTurn(@Req() req: Request, @Res() res: Response, @Next() next: NextFunction) {
    return this.proxyAgent(req, res, next, { policy: GUEST_WORK })
  }

  @AgentRoute(Get, '/:agentId/turns/:turnId')
  getAgentTurn(@Req() req: Request, @Res() res: Response, @Next() next: NextFunction) {
    return this.proxyAgent(req, res, next)
  }

  @AgentRoute(Get, '/:agentId/events')
  getAgentEvents(@Req() req: Request, @Res() res: Response, @Next() next: NextFunction) {
    return this.proxyAgent(req, res, next, { transfer: true })
  }

  @AgentRoute(Post, '/:agentId/requests/:requestId/respond', AuditAction.RESPOND_AGENT_REQUEST)
  @UseGuards(BillingAdmissionGuard)
  respondAgentRequest(@Req() req: Request, @Res() res: Response, @Next() next: NextFunction) {
    return this.proxyAgent(req, res, next, { policy: GUEST_WORK })
  }

  @AgentRoute(Post, '/:agentId/turns/:turnId/steer', AuditAction.STEER_AGENT_TURN)
  @UseGuards(BillingAdmissionGuard)
  steerAgentTurn(@Req() req: Request, @Res() res: Response, @Next() next: NextFunction) {
    return this.proxyAgent(req, res, next, { policy: GUEST_WORK })
  }

  @AgentRoute(Post, '/:agentId/turns/:turnId/interrupt', AuditAction.INTERRUPT_AGENT_TURN)
  interruptAgentTurn(@Req() req: Request, @Res() res: Response, @Next() next: NextFunction) {
    return this.proxyAgent(req, res, next)
  }

  @AgentRoute(Patch, '/:agentId')
  renameAgent(@Req() req: Request, @Res() res: Response, @Next() next: NextFunction) {
    requireConsole()
    return this.proxyAgent(req, res, next, { policy: OBSERVATION_ONLY })
  }

  @AgentRoute(Post, '/:agentId/turns/:turnId/promote', AuditAction.STEER_AGENT_TURN)
  @UseGuards(BillingAdmissionGuard)
  promoteAgentTurn(@Req() req: Request, @Res() res: Response, @Next() next: NextFunction) {
    requireConsole()
    return this.proxyAgent(req, res, next, { policy: GUEST_WORK })
  }

  /** Takes back a message that still waits. It never stops a turn, so a restricted account can use it too. */
  @AgentRoute(Post, '/:agentId/turns/:turnId/remove', AuditAction.INTERRUPT_AGENT_TURN)
  removeQueuedAgentTurn(@Req() req: Request, @Res() res: Response, @Next() next: NextFunction) {
    requireConsole()
    return this.proxyAgent(req, res, next)
  }

  private proxyAgent(
    req: Request,
    res: Response,
    next: NextFunction,
    {
      policy = USER_OPERATION,
      transfer = false,
      admit = requireExecReady,
    }: { policy?: ProxyActivityPolicy; transfer?: boolean; admit?: ProxyAdmission } = {},
  ) {
    // Express supplies the registered template and decoded path parameters.
    const template: string = req.route.path
    const suffix = template.slice(template.lastIndexOf('/:boxId/agents') + '/:boxId'.length)
    const path = suffix.replace(/:(agentId|turnId|requestId)/g, (_, key) => encodeURIComponent(String(req.params[key])))
    const query = req.originalUrl.indexOf('?')
    return this.proxyToRunner(
      req.user as OrganizationAuthContext,
      String(req.params.boxId),
      (id) => `/v1/boxes/${id}${path}${query < 0 ? '' : req.originalUrl.slice(query)}`,
      req,
      res,
      next,
      policy,
      { agent: true, admit, transfer },
    )
  }

  @All(':boxId/exec')
  @UseGuards(BillingAdmissionGuard)
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @Audit({
    action: AuditAction.EXECUTE,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
    methods: ['POST'],
    completion: 'response',
  })
  async proxyExec(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    const isPost = req.method === 'POST'
    const execMode = isPost ? (getRequestExecMode(req) ?? captureRequestExecMode(req)) : undefined
    const modeAttributes = isPost ? { 'boxlite.exec.mode': execMode ?? 'unknown' } : undefined
    const proxy = () =>
      this.proxyToRunner(
        authContext,
        boxId,
        (runnerBoxId) => `/v1/boxes/${runnerBoxId}/exec`,
        req,
        res,
        next,
        GUEST_WORK,
        {
          operation: isPost ? 'box.exec' : undefined,
          admit: isPost ? requireExecReady : undefined,
          admitRunner: execMode === 'sync' ? requireSyncExecCapability : undefined,
          proxyTimeoutMs: EXEC_PROXY_TIMEOUT_MS,
          autoResumeEntry: isPost ? 'exec' : undefined,
          metricAttributes: modeAttributes,
        },
      )
    return isPost
      ? withResponseInstrumentation('box.exec.http', res, proxy, {
          component: BoxliteProxyController.name,
          method: 'proxyExec',
          ...modeAttributes,
        })
      : proxy()
  }

  @All(':boxId/executions/:execId/signal')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @Audit({
    action: AuditAction.SIGNAL_EXECUTION,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
    methods: ['POST'],
    completion: 'response',
    requestMetadata: { executionId: (req) => req.params.execId },
  })
  async proxyExecSignal(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Param('execId') execId: string,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    return this.proxyToRunner(
      authContext,
      boxId,
      (runnerBoxId) => `/v1/boxes/${runnerBoxId}/executions/${execId}/signal`,
      req,
      res,
      next,
      USER_OPERATION,
    )
  }

  @All(':boxId/executions/:execId/resize')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  async proxyExecResize(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Param('execId') execId: string,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    return this.proxyToRunner(
      authContext,
      boxId,
      (runnerBoxId) => `/v1/boxes/${runnerBoxId}/executions/${execId}/resize`,
      req,
      res,
      next,
      USER_OPERATION,
    )
  }

  @Get(':boxId/executions')
  async proxyExecList(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    return this.proxyToRunner(
      authContext,
      boxId,
      (runnerBoxId) => `/v1/boxes/${runnerBoxId}/executions`,
      req,
      res,
      next,
      OBSERVATION_ONLY,
    )
  }

  @Get(':boxId/executions/:execId')
  async proxyExecStatus(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Param('execId') execId: string,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    return this.proxyToRunner(
      authContext,
      boxId,
      (runnerBoxId) => `/v1/boxes/${runnerBoxId}/executions/${execId}`,
      req,
      res,
      next,
      USER_OPERATION,
    )
  }

  @Delete(':boxId/executions/:execId')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @Audit({
    action: AuditAction.TERMINATE_EXECUTION,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
    methods: ['DELETE'],
    completion: 'response',
    requestMetadata: { executionId: (req) => req.params.execId },
  })
  async proxyExecKill(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Param('execId') execId: string,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    return this.proxyToRunner(
      authContext,
      boxId,
      (runnerBoxId) => `/v1/boxes/${runnerBoxId}/executions/${execId}`,
      req,
      res,
      next,
      USER_OPERATION,
    )
  }

  // /executions/:execId/attach is a WebSocket-only route. Real WS upgrades
  // bypass Express entirely and are handled by BoxliteWsProxyService via the
  // `server.on('upgrade', ...)` hook registered in main.ts. Plain HTTP GETs
  // to this path (callers that forgot the Upgrade headers) fall through to
  // a NestJS 404, which is the correct answer.

  @All(':boxId/files')
  @UseGuards(BillingAdmissionGuard)
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @Audit({
    action: AuditAction.UPLOAD_FILES,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
    methods: ['PUT'],
    completion: 'response',
  })
  async proxyFiles(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    const query = req.url.includes('?') ? req.url.substring(req.url.indexOf('?')) : ''
    return this.proxyToRunner(
      authContext,
      boxId,
      (runnerBoxId) => `/v1/boxes/${runnerBoxId}/files${query}`,
      req,
      res,
      next,
      GUEST_WORK,
      { proxyTimeoutMs: 0, transfer: true, operation: req.method === 'PUT' ? 'box.file_upload' : undefined },
    )
  }

  @Post(':boxId/file-uploads')
  @UseGuards(BillingAdmissionGuard)
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @Audit({
    action: AuditAction.UPLOAD_FILES,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
    methods: ['POST'],
    completion: 'response',
  })
  createFileUpload(
    @AuthContext() auth: OrganizationAuthContext,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    if (this.config?.get('fileUploadChunksEnabled') !== true) throw unavailableFileUpload()
    return this.proxyFileUpload('create', auth, req, res, next)
  }

  @Patch(':boxId/file-uploads/:uploadId')
  @UseGuards(BillingAdmissionGuard)
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  appendFileUploadChunk(
    @AuthContext() auth: OrganizationAuthContext,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    validateFileUploadChunk(req)
    return this.proxyFileUpload('chunk', auth, req, res, next)
  }

  @Get(':boxId/file-uploads/:uploadId')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  getFileUpload(
    @AuthContext() auth: OrganizationAuthContext,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    return this.proxyFileUpload('session', auth, req, res, next)
  }

  @Post(':boxId/file-uploads/:uploadId/complete')
  @UseGuards(BillingAdmissionGuard)
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  completeFileUpload(
    @AuthContext() auth: OrganizationAuthContext,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    return this.proxyFileUpload('session', auth, req, res, next, '/complete')
  }

  @Delete(':boxId/file-uploads/:uploadId')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  cancelFileUpload(
    @AuthContext() auth: OrganizationAuthContext,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    return this.proxyFileUpload('session', auth, req, res, next)
  }

  private proxyFileUpload(
    upload: 'create' | 'chunk' | 'session',
    auth: OrganizationAuthContext,
    req: Request,
    res: Response,
    next: NextFunction,
    suffix = '',
  ) {
    const boxId = String(req.params.boxId)
    const uploadId = String(req.params.uploadId)
    if (upload !== 'create' && !UPLOAD_ID.test(uploadId)) throw new NotFoundException('Upload session not found')
    const session = upload === 'create' ? '' : `/${uploadId}${suffix}`
    const isGuestWrite = upload === 'create' || upload === 'chunk' || suffix === '/complete'
    if (isGuestWrite) {
      // Create skips auto-resume when box.autoResume is false, and chunk/complete always skip it.
      this.organizationService.assertOrganizationIsNotSuspended(auth.organization)
    }
    const policy: ProxyActivityPolicy =
      upload === 'create'
        ? GUEST_WORK
        : {
            activity: req.method !== 'GET' && req.method !== 'HEAD',
            autoResume: false,
            ...(isGuestWrite ? { guestWork: true } : {}),
          }
    return this.proxyToRunner(
      auth,
      boxId,
      (id) => `/v1/boxes/${encodeURIComponent(id)}/file-uploads${session}`,
      req,
      res,
      next,
      policy,
      {
        upload,
        transfer: upload === 'chunk',
        admit: upload === 'create' ? requireFileUploadReady : undefined,
      },
    )
  }

  @All(':boxId/metrics')
  async proxyMetrics(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    return this.proxyToRunner(
      authContext,
      boxId,
      (runnerBoxId) => `/v1/boxes/${runnerBoxId}/metrics`,
      req,
      res,
      next,
      OBSERVATION_ONLY,
    )
  }

  // The runner applies the configuration once; nothing on either hop retries
  // it, because every accepted call restarts the guest listener.
  @Post(':boxId/ssh')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @Audit({
    action: AuditAction.CONFIGURE_SSH,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
    methods: ['POST'],
    completion: 'response',
  })
  async configureSsh(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    return this.proxyToRunner(
      authContext,
      boxId,
      (runnerBoxId) => `/v1/boxes/${runnerBoxId}/ssh`,
      req,
      res,
      next,
      USER_OPERATION,
      { admit: refuseImplicitSshStart },
    )
  }

  @Get(':boxId/ssh')
  async getSshStatus(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    return this.proxyToRunner(
      authContext,
      boxId,
      (runnerBoxId) => `/v1/boxes/${runnerBoxId}/ssh`,
      req,
      res,
      next,
      OBSERVATION_ONLY,
      { admit: requireSshObservable },
    )
  }

  @Post(':boxId/ssh/enable')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @Audit({
    action: AuditAction.ENABLE_SSH,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
    methods: ['POST'],
    completion: 'response',
  })
  async enableSsh(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    return this.proxyToRunner(
      authContext,
      boxId,
      (runnerBoxId) => `/v1/boxes/${runnerBoxId}/ssh/enable`,
      req,
      res,
      next,
      OBSERVATION_ONLY,
      { admit: requireSshRunning },
    )
  }

  @Delete(':boxId/ssh')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @Audit({
    action: AuditAction.DISABLE_SSH,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
    methods: ['DELETE'],
    completion: 'response',
  })
  async disableSsh(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Req() req: Request,
    @Res() res: Response,
    @Next() next: NextFunction,
  ) {
    return this.proxyToRunner(
      authContext,
      boxId,
      (runnerBoxId) => `/v1/boxes/${runnerBoxId}/ssh`,
      req,
      res,
      next,
      OBSERVATION_ONLY,
      { admit: requireSshRunning },
    )
  }

  @Get(':boxId/network/tunnel')
  @Header('Cache-Control', 'no-store')
  async getTunnelUrl(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Query('port', ReplayParseIntPipe) port: number,
    @Req() request: Request,
  ) {
    const { organizationId } = authContext
    const box =
      delegatedSource(request) === 'mcp'
        ? await this.boxService.findNetworkBoxById(boxId, organizationId)
        : await this.boxService.findOneByIdOrName(boxId, organizationId, false, undefined, false)
    if (!(await this.tunnelService.hasPublicDeclaration(box.id, organizationId, port))) {
      throw new NotFoundException('Tunnel not found')
    }
    return { uri: await this.boxService.networkTunnelUrlFor(box, port) }
  }

  @Post(':boxId/network/tunnel')
  @Header('Cache-Control', 'no-store')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @HttpCode(HttpStatus.OK)
  @Audit({
    action: AuditAction.CREATE_TUNNEL,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
    requestMetadata: { port: (req) => req.query.port },
  })
  async proxyNetworkTunnel(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Query('port', ReplayParseIntPipe) port: number,
    @UserContext() ctx: Context,
    @Body(new ReplayValidationPipe({ whitelist: true, forbidNonWhitelisted: true })) options: PrepareTunnelDto = {},
    @Req() request?: Request,
  ) {
    const mcp = request && delegatedSource(request) === 'mcp'
    if (mcp && options.isPublic !== true) throw new BadRequestException('MCP requires explicit public access')
    const box = mcp
      ? await this.boxService.findNetworkBoxById(boxId, authContext.organizationId)
      : await this.boxService.findOneByIdOrName(boxId, authContext.organizationId)
    if (request) request[AUDIT_TARGET_ID] = box.id
    return recordOutcomes(
      { name: 'tunnel.create', correlationId: box.id, organizationId: box.organizationId, ctx },
      () => this.openTunnel(box, boxId, port, authContext.organizationId, options),
      (error) => (error instanceof ConflictException ? 'conflict' : 'internal'),
    )
  }

  private async openTunnel(box: Box, boxId: string, port: number, organizationId: string, options: PrepareTunnelDto) {
    if (!isBoxCommerciallyAdmitted(box)) {
      throw new ConflictException(`Box ${boxId} has not completed commercial admission`)
    }
    // Tunnel URLs expose the box to the public internet, so only a box with
    // inbound access enabled can use one. Any other box is reached through
    // the authenticated API.
    if (!box.inboundEnabled) {
      throw new ConflictException(
        `Box ${boxId} has inbound access disabled; enable inbound access before opening a tunnel`,
      )
    }

    // POL-326/POL-352: opening a tunnel is user activity, exactly like the
    // proxyToRunner routes. Persist it before the readiness gate so the
    // AutoStop sweeper cannot reap the box we are about to hand out; the
    // sweeper rechecks this Redis-buffered timestamp after taking its state
    // lock.
    if (!billingAdmission.isBlocked(organizationId))
      await this.boxService
        .updateLastActivityAt(box.id, new Date())
        .catch((err) => this.logger.warn(`updateLastActivityAt failed for ${box.id}: ${err}`))

    // Refuse at once a box the CONNECT could never wake. A box it can wake
    // gets its URI as it is: the proxy wakes it on the CONNECT, and waits for
    // the service to listen, so waking it here would only hold the caller.
    requireTunnelReadiness(box)
    const uri = await this.boxService.networkTunnelUrlFor(box, port)
    const access = await this.tunnelService.prepare(box.id, port, options.isPublic ?? true)
    return { uri, ...access }
  }

  // Revoking needs neither inbound access nor a running box: it only withdraws
  // the declaration, so a port stays revocable after either is turned off.
  @Delete(':boxId/network/tunnel')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
  @HttpCode(HttpStatus.NO_CONTENT)
  @Audit({
    action: AuditAction.REVOKE_TUNNEL,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
    requestMetadata: { port: (req) => req.query.port },
  })
  async revokeNetworkTunnel(
    @AuthContext() authContext: OrganizationAuthContext,
    @Param('boxId') boxId: string,
    @Query('port', ReplayParseIntPipe) port: number,
    @Req() request?: Request,
  ): Promise<void> {
    const mcp = request && delegatedSource(request) === 'mcp'
    const box = mcp
      ? await this.boxService.findNetworkBoxById(boxId, authContext.organizationId)
      : await this.boxService.findOneByIdOrName(boxId, authContext.organizationId)
    if (request) request[AUDIT_TARGET_ID] = box.id
    await this.tunnelService.revoke(box.id, port, mcp ? 'public' : 'all')
  }

  private async proxyToRunner(
    authContext: OrganizationAuthContext,
    boxId: string,
    targetPathForRunnerBox: (runnerBoxId: string) => string,
    req: Request,
    res: Response,
    next: NextFunction,
    policy: ProxyActivityPolicy,
    opts?: {
      ws?: boolean
      agent?: boolean
      proxyTimeoutMs?: number
      admit?: ProxyAdmission
      admitRunner?: (runner: Runner, boxId: string) => void
      operation?: ProxiedOperation
      transfer?: boolean
      autoResumeEntry?: AutoResumeEntry
      metricAttributes?: Record<string, string>
      upload?: 'create' | 'chunk' | 'session'
    },
  ) {
    if (res.destroyed || res.writableEnded) return
    const parentContext = context.active()
    const attributes = { component: BoxliteProxyController.name, method: 'proxyToRunner' }
    const setup = startTimedOperation('box.runner_proxy_setup', attributes, attributes, parentContext)
    let request: RunnerProxyRequest | undefined
    let setupError: unknown
    try {
      request = await context.with(setup.ctx, () =>
        this.prepareRunnerProxy(authContext, boxId, targetPathForRunnerBox, req, res, parentContext, policy, opts),
      )
      // Readiness may have started the Box, so this refusal is not retryable.
      if (policy.guestWork && billingAdmission.isBlocked(authContext.organizationId)) {
        throw new InsufficientBalanceError()
      }
    } catch (error) {
      setupError = error
      throw error
    } finally {
      const closedEarly = res.destroyed && !res.writableFinished
      setup.finish(setupError === undefined && !closedEarly ? 'success' : 'error', setupError)
    }
    if (!request || res.destroyed || res.writableEnded) return
    if (opts?.agent) {
      if (process.env.AGENTS_CONSOLE_ENABLED === 'true') {
        const route = request[RUNNER_ROUTE]
        if (request.method === 'PATCH') {
          if (!this.agentIndex) throw new NotFoundException()
          const agent = String(request.params.agentId)
          const renamed = await this.agentIndex.rename(
            authContext.organizationId,
            route.boxId,
            agent,
            request.body?.title,
            async (title) => {
              if (!/^ses_[a-zA-Z0-9_-]{1,100}$/.test(agent)) throw new NotFoundException()
              await axios.patch(
                route.target.replace(/\/$/, '') + route.path.split('?')[0],
                { title },
                {
                  headers: { Authorization: 'Bearer ' + route.apiKey },
                  httpAgent: route.agent,
                  httpsAgent: route.agent,
                  proxy: false,
                  maxRedirects: 0,
                  timeout: 16000,
                },
              )
            },
          )
          res.json(renamed)
          return
        }
        this.agentIndex?.observe(request, res, route.boxId)
      }
      if (await this.answerModels(request, res)) return
      this.agentProxy ??= createAgentProxy()
      return this.agentProxy(request, res, next, request[RUNNER_ROUTE])
    }
    if (opts?.upload === 'create') {
      const prefix = req.params?.prefix ? `/${encodeURIComponent(String(req.params.prefix))}` : ''
      request[RUNNER_ROUTE].uploadCreate = {
        locationPath: `/api/v1${prefix}/boxes/${encodeURIComponent(request[RUNNER_ROUTE].boxId)}/file-uploads`,
        next,
      }
    }
    const proxy = opts?.upload === 'create' ? this.uploadCreateProxy : this.runnerProxy
    return context.with(parentContext, () => proxy(request, res, next))
  }

  /** Applies what the Box's key allows. Returns whether that answered the request, so that nothing is left to forward. */
  private async answerModels(req: RawBodyRequest<RunnerProxyRequest>, res: Response): Promise<boolean> {
    const { boxId, target, path, apiKey, agent } = req[RUNNER_ROUTE]
    const agentId = String(req.params.agentId)
    const route: string = req.route.path
    if (req.method === 'POST' && route.endsWith('/turns')) {
      await this.boxModels?.check(boxId, agentId, req.rawBody && req.body)
      return false
    }
    if (!route.endsWith('/agents/:agentId/models')) return false
    const offered = await this.boxModels?.offered(boxId, agentId)
    if (!offered) return false
    const answer = await axios
      .get(target.replace(/\/$/, '') + path, {
        headers: { Authorization: 'Bearer ' + apiKey },
        httpAgent: agent,
        httpsAgent: agent,
        proxy: false,
        maxRedirects: 0,
        timeout: 65_000,
        validateStatus: () => true,
      })
      .catch(() => undefined)
    if (!answer) {
      runnerUnavailable(req, res)
      return true
    }
    const { status, data } = answer
    res.status(status).json(status === 200 ? { models: narrow(agentId, data.models, offered) } : data)
    return true
  }

  private async prepareRunnerProxy(
    authContext: OrganizationAuthContext,
    boxId: string,
    targetPathForRunnerBox: (runnerBoxId: string) => string,
    req: Request,
    res: Response,
    parentContext: TelemetryContext,
    policy: ProxyActivityPolicy,
    // admit throws to refuse the request after activity is recorded and before
    // any resume.
    opts?: {
      proxyTimeoutMs?: number
      admit?: ProxyAdmission
      admitRunner?: (runner: Runner, boxId: string) => void
      operation?: ProxiedOperation
      transfer?: boolean
      agent?: boolean
      autoResumeEntry?: AutoResumeEntry
      metricAttributes?: Record<string, string>
      upload?: 'create' | 'chunk' | 'session'
    },
  ) {
    let fromExecSnapshot = false
    const box = await (async (): Promise<Box> => {
      if (opts?.operation !== 'box.exec') return this.boxService.findOneByIdOrName(boxId, authContext.organizationId)
      // Admission hot path: a validated STARTED snapshot answers with one Redis
      // GET; a miss or an invalid snapshot falls back to the full lookup.
      const snapshot = await this.boxService.findStartedExecAdmissionById(boxId, authContext.organizationId)
      if (snapshot) {
        fromExecSnapshot = true
        return snapshot
      }
      return this.boxService.findOneByIdOrName(boxId, authContext.organizationId)
    })()
    if (!box) {
      throw new NotFoundException(`Box ${boxId} not found`)
    }
    // Before resume or dispatch: the refusal is no effect, so a keyed request
    // can retry once the Box is admitted.
    if (!isBoxCommerciallyAdmitted(box)) {
      throw noEffect(new ConflictException(`Box ${boxId} has not completed commercial admission`))
    }

    req[AUDIT_TARGET_ID] = box.id
    if (policy.guestWork) billingAdmission.assertAllowed(box.organizationId)
    if (policy.activity && billingAdmission.isBlocked(box.organizationId)) {
      try {
        opts?.admit?.(box, boxId)
      } catch (err) {
        if (err instanceof Error) throw noEffect(err)
        throw err
      }
      if (
        box.autoResume &&
        (box.desiredState === BoxDesiredState.STOPPED || [BoxState.STOPPED, BoxState.STOPPING].includes(box.state))
      ) {
        billingAdmission.assertAllowed(box.organizationId)
      }
      policy = OBSERVATION_ONLY
    }
    if (opts?.operation) {
      this.recordProxiedOperation(opts.operation, box, requestContext(req), res)
    }

    if (policy.activity) {
      // Persist activity before the readiness gate. The lifecycle sweeper rechecks
      // this Redis-buffered timestamp after taking its state lock, closing the
      // request-vs-AutoStop race without holding a lock through cold start.
      await this.boxService
        .updateLastActivityAt(box.id, new Date())
        .catch((err) => this.logger.warn(`updateLastActivityAt failed for ${box.id}: ${err}`))
    }

    if (opts?.agent && res.destroyed) return
    if (
      policy.activity &&
      typeof box.autoStop === 'number' &&
      box.autoStop > 0 &&
      !res.destroyed &&
      !res.closed &&
      !res.writableEnded &&
      !res.writableFinished
    ) {
      // A long-running operation (a file upload/download, a streaming exec) is
      // still activity for its whole lifetime, not just its first request.
      // Refresh the idle timer periodically so the AutoStop sweeper does not
      // reap the box mid-transfer; stop once the response completes or errors.
      const stopHeartbeat = this.startActivityHeartbeat(box.id, box.autoStop, box.organizationId)
      let stopped = false
      const stop = (): void => {
        if (stopped) return
        stopped = true
        res.off('close', stop)
        res.off('finish', stop)
        res.off('error', stop)
        stopHeartbeat()
      }
      res.once('close', stop)
      res.once('finish', stop)
      res.once('error', stop)
    }

    // Only this local admission check proves that neither auto-resume nor
    // runner dispatch has begun. An error after ensureReady may follow a start.
    try {
      opts?.admit?.(box, boxId)
    } catch (error) {
      if (error instanceof Error) throw noEffect(error)
      throw error
    }

    let resume = Promise.resolve()
    if (policy.autoResume && box.autoResume) {
      if (fromExecSnapshot) {
        // The snapshot is re-validated on read (org, runner, STARTED/STARTED,
        // not pending), so there is nothing to start and no state-change lock
        // to join. Only the suspended gate from ensureStartedForProxy still
        // applies; the admission check already ran above.
        this.organizationService.assertOrganizationIsNotSuspended(authContext.organization)
      } else {
        const timing = requestTiming(req)
        resume = opts?.autoResumeEntry
          ? this.autoResume.ensureReady(box, authContext.organization, opts.admit, timing, false, opts.autoResumeEntry)
          : this.autoResume.ensureReady(box, authContext.organization, opts?.admit, timing)
      }
    }

    // The runner lookup is created alongside the resume and never delays its
    // failure: a resume rejection settles the request immediately instead of
    // waiting on a lookup that may never answer. Its rejection is consumed up
    // front so one landing after that first throw cannot surface as unhandled;
    // when the resume succeeds, the lookup's own failure is still surfaced here.
    const runnerLookup = this.runnerService.findOne(box.runnerId)
    void runnerLookup.catch(() => undefined)
    await resume
    const runner = await runnerLookup
    if (opts?.agent && res.destroyed) return
    if (!runner) {
      throw new InternalServerErrorException(`Runner for box ${boxId} not found`)
    }

    opts?.admitRunner?.(runner, boxId)

    const targetUrl = runner.apiUrl || runner.proxyUrl
    if (!targetUrl) {
      throw new InternalServerErrorException(`Runner endpoint for box ${boxId} not found`)
    }

    if (req.headers) {
      // Node already handled 100-continue. Forwarding Expect would suppress httpxy's proxyReq hook.
      for (const key of Object.keys(req.headers)) {
        const lower = key.toLowerCase()
        if (lower === 'expect' || lower === 'x-boxlite-upload-organization' || lower === 'x-boxlite-upload-principal') {
          delete req.headers[key]
        }
      }
    }

    const request = Object.assign(req, {
      [RUNNER_ROUTE]: {
        target: targetUrl,
        // Transfers never share capacity with exec and termination requests.
        agent: opts?.transfer ? this.proxyAgents.forTransfer(targetUrl) : this.proxyAgents.forTarget(targetUrl),
        path: targetPathForRunnerBox(box.id),
        apiKey: runner.apiKey,
        timeout: opts?.proxyTimeoutMs ?? 5 * 60 * 1000,
        boxId: box.id,
        context: parentContext,
        metricAttributes: opts?.metricAttributes,
        upload: opts?.upload,
        uploadHeaders: opts?.upload
          ? {
              'x-boxlite-upload-organization': authContext.organizationId,
              'x-boxlite-upload-principal': authContext.userId,
            }
          : undefined,
      },
    })
    return request
  }

  /**
   * Records the operation as requested now and its outcome when the response
   * ends: the runner's (or a gateway error's) status decides success, and a
   * client that disconnects first leaves an exception.
   */
  private recordProxiedOperation(name: ProxiedOperation, box: Box, ctx: Context, res: Response): void {
    const event = {
      name,
      correlationId: box.id,
      organizationId: box.organizationId,
      ctx,
    }
    recordBusinessEvent({ ...event, outcome: 'requested' })
    let recorded = false
    const finish = (exceptionType?: string) => {
      if (recorded) return
      recorded = true
      res.off('finish', onFinish)
      res.off('close', onClose)
      if (exceptionType) recordBusinessEvent({ ...event, outcome: 'exception', exceptionType })
      else recordBusinessEvent({ ...event, outcome: 'success' })
    }
    const onFinish = () => finish(res.statusCode >= 400 ? `http_${res.statusCode}` : undefined)
    const onClose = () => finish('client_closed')
    res.once('finish', onFinish)
    res.once('close', onClose)
    // The asynchronous box lookup may have outlived the response's terminal event.
    if (res.writableFinished) onFinish()
    else if (res.destroyed || res.closed) onClose()
  }

  private startActivityHeartbeat(boxId: string, autoStopSeconds: number, organizationId: string): () => void {
    // Half the autoStop window (in ms) so the idle deadline can never lapse
    // between two beats, however the sweeper samples it. Redis writes are
    // throttled by the activity service's own per-box lock.
    const intervalMs = autoStopSeconds * 500
    const timer = setInterval(() => {
      if (billingAdmission.isBlocked(organizationId)) return
      void this.boxService
        .updateLastActivityAt(boxId, new Date())
        .catch((err) => this.logger.warn(`updateLastActivityAt heartbeat failed for ${boxId}: ${err}`))
    }, intervalMs)
    timer.unref?.()
    return () => clearInterval(timer)
  }
}
