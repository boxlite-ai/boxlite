/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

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
  NotFoundException,
  ConflictException,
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
import { createProxyMiddleware, errorResponsePlugin, fixRequestBody } from 'http-proxy-middleware'
import { Request, Response, NextFunction } from 'express'
import type { IncomingMessage } from 'node:http'
import { context, propagation, type Context as TelemetryContext } from '@opentelemetry/api'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { RequiredOrganizationResourcePermissions } from '../organization/decorators/required-organization-resource-permissions.decorator'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { AuthContext } from '../common/decorators/auth-context.decorator'
import { OrganizationAuthContext } from '../common/interfaces/auth-context.interface'
import { BoxService, ProxyAdmission } from '../box/services/box.service'
import { RunnerService } from '../box/services/runner.service'
import { AUTO_RESUMABLE_STATES, BoxAutoResumeService } from '../box/services/box-auto-resume.service'
import { BoxState } from '../box/enums/box-state.enum'
import { BoxDesiredState } from '../box/enums/box-desired-state.enum'
import { reportedBoxState } from '../box/utils/box-state.util'
import { Box } from '../box/entities/box.entity'
import { Runner } from '../box/entities/runner.entity'
import { OrganizationService } from '../organization/services/organization.service'
import { TunnelService } from '../box/services/tunnel.service'
import { PrepareTunnelDto } from '../box/dto/tunnel.dto'
import { RunnerProxyAgents } from './runner-proxy-agents'
import { requestTiming } from '../common/utils/request-timing.util'
import { startRunnerConnectionInstrumentation } from './runner-connection-telemetry'
import { requestContext, UserContext } from '../common/decorators/user-context.decorator'
import { Context } from '../common/context/context'
import { recordBusinessEvent, recordOutcomes } from '../common/utils/business-event.util'
import { noEffect } from '../common/replay-no-effect'
import { ReplayParseIntPipe, ReplayValidationPipe } from '../common/replay-validation.pipe'
import { trackReplayUpstream } from './request-replay-response'
import { startTimedOperation, TimedOperation, withResponseInstrumentation } from '../common/decorators/otel.decorator'
import { respondToUploadCreation, unavailableFileUpload, UPLOAD_ID, validateFileUploadChunk } from './file-upload-http'
import { TypedConfigService } from '../config/typed-config.service'

const RUNNER_ROUTE = Symbol('runnerRoute')
type RunnerProxyRequest = Request & {
  [RUNNER_ROUTE]: {
    target: string
    agent: Agent
    path: string
    apiKey: string
    timeout: number
    boxId: string
    context: TelemetryContext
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

function isSyncExecRequest(body: unknown): boolean {
  return typeof body === 'object' && body !== null && (body as { sync?: unknown }).sync === true
}

function requireSyncExecCapability(runner: Runner, boxId: string): void {
  if (!runner.capabilities?.includes(SYNC_EXEC_CAPABILITY)) {
    throw new BadRequestException({
      message: `Runner for box ${boxId} does not support synchronous exec`,
      code: 'unsupported',
    })
  }
}

// The runner can implicitly boot a stopped box on exec, so disabled cloud
// auto-resume must be enforced before forwarding the request.
function requireExecReady(box: Box, boxId: string): void {
  if (!box.autoResume && (reportedBoxState(box) !== BoxState.STARTED || box.desiredState !== BoxDesiredState.STARTED)) {
    throw new ConflictException(`Box ${boxId} is not running and auto-resume is disabled; start it first`)
  }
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

  private readonly proxyTimings = new WeakMap<
    Request,
    { connection: TimedOperation; upstream: TimedOperation; ttfb: TimedOperation }
  >()

  private readonly proxyCloseHandlers = new WeakMap<Request, () => void>()

  private readonly runnerProxy = this.createRunnerProxy(false)

  private readonly uploadCreateProxy = this.createRunnerProxy(true)

  private createRunnerProxy(selfHandleResponse: boolean) {
    return createProxyMiddleware<RunnerProxyRequest, Response>({
      plugins: [errorResponsePlugin],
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
        proxyReq: (outgoing, req, res) => {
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
          propagation.inject(upstream.ctx, {}, { set: (_carrier, key, value) => outgoing.setHeader(key, value) })
          outgoing.once('timeout', () => {
            const error = new Error('upstream request timed out')
            const timing = this.proxyTimings.get(req)
            timing?.connection.finish('timeout', error)
            timing?.ttfb.finish('timeout', error)
            timing?.upstream.finish('timeout', error)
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
        error: (error: Error & { code?: string }, req) => {
          const timing = this.proxyTimings.get(req)
          this.proxyTimings.delete(req)
          const status = error.code === 'ETIMEDOUT' ? 'timeout' : 'error'
          timing?.connection.finish(status, error)
          timing?.ttfb.finish(status, error)
          timing?.upstream.finish(status, error)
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
    @Optional() private readonly config?: TypedConfigService,
  ) {}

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
          operation: req.method === 'POST' ? 'box.exec' : undefined,
          admit: req.method === 'POST' ? requireExecReady : undefined,
          admitRunner: req.method === 'POST' && isSyncExecRequest(req.body) ? requireSyncExecCapability : undefined,
          proxyTimeoutMs: EXEC_PROXY_TIMEOUT_MS,
        },
      )
    return req.method === 'POST'
      ? withResponseInstrumentation('box.exec.http', res, proxy, {
          component: BoxliteProxyController.name,
          method: 'proxyExec',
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
    const policy =
      upload === 'create'
        ? USER_OPERATION
        : { activity: req.method !== 'GET' && req.method !== 'HEAD', autoResume: false }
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
    // findOneByIdOrName already 404s for a missing/destroyed box.
    const box = await this.boxService.findOneByIdOrName(boxId, authContext.organizationId)
    if (request) request[AUDIT_TARGET_ID] = box.id
    return recordOutcomes(
      { name: 'tunnel.create', correlationId: box.id, organizationId: box.organizationId, ctx },
      () => this.openTunnel(box, boxId, port, authContext.organizationId, options),
      (error) => (error instanceof ConflictException ? 'conflict' : 'internal'),
    )
  }

  private async openTunnel(box: Box, boxId: string, port: number, organizationId: string, options: PrepareTunnelDto) {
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
    if (box.state !== BoxState.STARTED && (!box.autoResume || !AUTO_RESUMABLE_STATES.includes(box.state))) {
      throw new ConflictException(`Box ${boxId} is not running (state: ${box.state})`)
    }

    const uri = await this.boxService.getNetworkTunnelUrl(boxId, organizationId, port)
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
    const box = await this.boxService.findOneByIdOrName(boxId, authContext.organizationId)
    if (request) request[AUDIT_TARGET_ID] = box.id
    await this.tunnelService.revoke(box.id, port)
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
      proxyTimeoutMs?: number
      admit?: ProxyAdmission
      admitRunner?: (runner: Runner, boxId: string) => void
      operation?: ProxiedOperation
      transfer?: boolean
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
      upload?: 'create' | 'chunk' | 'session'
    },
  ) {
    let fromExecSnapshot = false
    const box = await (async (): Promise<Box | null> => {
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

    if (policy.autoResume && box.autoResume) {
      if (fromExecSnapshot) {
        // The snapshot is re-validated on read (org, runner, STARTED/STARTED,
        // not pending), so there is nothing to start and no state-change lock
        // to join. Only the suspended gate from ensureStartedForProxy still
        // applies; the admission check already ran above.
        this.organizationService.assertOrganizationIsNotSuspended(authContext.organization)
      } else {
        await this.autoResume.ensureReady(box, authContext.organization, opts?.admit, requestTiming(req))
      }
    }

    const runner = await this.runnerService.findOne(box.runnerId)
    if (!runner) {
      throw new NotFoundException(`Runner for box ${boxId} not found`)
    }

    opts?.admitRunner?.(runner, boxId)

    const targetUrl = runner.apiUrl || runner.proxyUrl
    if (!targetUrl) {
      throw new NotFoundException(`Runner endpoint for box ${boxId} not found`)
    }

    if (req.headers) {
      if (req.readableEnded) delete req.headers.expect
      for (const key of Object.keys(req.headers)) {
        const lower = key.toLowerCase()
        if (lower === 'x-boxlite-upload-organization' || lower === 'x-boxlite-upload-principal') {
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
