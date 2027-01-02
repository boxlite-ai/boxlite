/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { join } from 'node:path'
import { STATUS_CODES } from 'node:http'
import { Request, Response } from 'express'
import {
  ExceptionFilter,
  Catch,
  ArgumentsHost,
  HttpException,
  Logger,
  NotFoundException,
  ServiceUnavailableException,
  UnauthorizedException,
  InternalServerErrorException,
} from '@nestjs/common'
import { ThrottlerException } from '@nestjs/throttler'
import { QueryFailedError } from 'typeorm'
import { FailedAuthTrackerService } from '../auth/failed-auth-tracker.service'
import { INSUFFICIENT_BALANCE_CODE } from '../box/errors/insufficient-balance.error'
import { isAgentApiPath } from '../boxlite-rest/agent-path'
import {
  errorCodeForStatus,
  reportedBy,
  reportedOutage,
  transientRetryAfterSeconds,
} from '../exceptions/dependency-outage.exception'

const API_ERRORS: Record<number, [string, string]> = {
  400: ['InvalidArgumentError', 'invalid_argument'],
  401: ['AuthError', 'unauthenticated'],
  403: ['AuthError', 'permission_denied'],
  404: ['NotFoundError', 'not_found'],
  409: ['InvalidStateError', 'invalid_state'],
  422: ['InvalidArgumentError', 'invalid_argument'],
  429: ['ResourceExhaustedError', 'resource_exhausted'],
  502: ['UpstreamUnavailableError', 'upstream_unavailable'],
  503: ['UpstreamUnavailableError', 'upstream_unavailable'],
}

const AGENT_ERROR_TYPES = new Map([
  [INSUFFICIENT_BALANCE_CODE, 'InsufficientBalanceError'],
  ['image_pull_failed', 'ImageError'],
  ['engine_unavailable', 'EngineError'],
  ['database_error', 'DatabaseError'],
  ['timeout', 'TimeoutError'],
])

@Catch()
export class AllExceptionsFilter implements ExceptionFilter {
  private readonly logger = new Logger(AllExceptionsFilter.name)

  constructor(private readonly failedAuthTracker: FailedAuthTrackerService) {}

  async catch(exception: unknown, host: ArgumentsHost): Promise<void> {
    const ctx = host.switchToHttp()
    const response = ctx.getResponse<Response>()
    const request = ctx.getRequest<Request>()
    const isAdminApi = /^\/(?:api\/)?v1\/organizations(?:\/|$)/.test(request.path)
    const isAgentApi = isAgentApiPath(request.path)

    // A NotFoundException outside the API serves the dashboard, which routes on
    // the client. `/.well-known/` documents are machine-read (RFC 9728 metadata,
    // for one), so a missing one stays a 404 rather than a 200 HTML page. So does a
    // page file under `/assets/`: a browser cannot run HTML as a script. Express
    // routes ignore case, so the check does too.
    const path = request.path.toLowerCase()
    const servesDashboard = !['/api/', '/.well-known/', '/assets/'].some((prefix) => path.startsWith(prefix))
    if (exception instanceof NotFoundException && servesDashboard && !isAdminApi && !isAgentApi) {
      response.sendFile(join(__dirname, '..', 'dashboard', 'index.html'))
      return
    }

    // Track failed authentication attempts
    if (exception instanceof UnauthorizedException) {
      try {
        await this.failedAuthTracker.incrementFailedAuth(request, response)
      } catch (trackingError) {
        if (trackingError instanceof ThrottlerException) {
          exception = trackingError
        } else {
          this.logger.error('Failed to track authentication failure:', trackingError)
        }
      }
    }

    // Whatever is not an HTTP answer is an outage some dependency reported or a
    // defect. Both are answered as an HTTP error from here on.
    let httpException: HttpException
    if (exception instanceof HttpException) {
      httpException = exception
    } else {
      if (exception instanceof QueryFailedError) {
        // Query parameters can contain the Runner's raw API key.
        const { code } = reportedBy(exception)
        this.logger.error({
          error: 'QueryFailedError',
          sqlState: /^[0-9A-Z]{5}$/.test(code) ? code : undefined,
          requestId: response.getHeader('X-Request-Id'),
        })
      } else {
        this.logger.error(exception)
      }
      const outage = reportedOutage(exception)
      httpException = outage
        ? new ServiceUnavailableException({ message: 'A dependency is temporarily unavailable.', code: outage })
        : new InternalServerErrorException({ message: 'An unexpected error occurred.', code: 'internal' })
    }

    const isNestedApi = isAdminApi || isAgentApi
    const statusCode = httpException.getStatus()
    if (!isNestedApi && statusCode === 401 && !response.hasHeader('WWW-Authenticate')) {
      response.setHeader('WWW-Authenticate', 'Bearer')
    }
    const body = httpException.getResponse()
    const {
      message: detail,
      code: reportedCode,
      boxId,
      recoverable,
      jobStatus,
      progress,
    } = typeof body === 'string' ? {} : (body as Record<string, unknown>)
    const message =
      typeof body === 'string' ? body : Array.isArray(detail) ? detail.join(', ') : detail || httpException.message
    const code = typeof reportedCode === 'string' && reportedCode ? reportedCode : errorCodeForStatus(statusCode)
    const retryAfter = transientRetryAfterSeconds(
      statusCode,
      isNestedApi ? undefined : code,
      'retryAfterSeconds' in httpException ? httpException.retryAfterSeconds : undefined,
    )
    if (retryAfter !== undefined) {
      response.setHeader('Retry-After', retryAfter.toString())
    }
    if (isNestedApi) {
      const agentType = isAgentApi && AGENT_ERROR_TYPES.get(code)
      const [type, apiCode] = agentType ? [agentType, code] : (API_ERRORS[statusCode] ?? ['InternalError', 'internal'])
      const requestId = response.getHeader('X-Request-Id') ?? (isAgentApi ? request.get('X-Request-Id') : undefined)
      response.status(statusCode).json({
        error: { message, type, code: apiCode, ...(typeof requestId === 'string' ? { request_id: requestId } : {}) },
      })
      return
    }

    response.status(statusCode).json({
      path: request.url,
      timestamp: new Date().toISOString(),
      statusCode,
      error: STATUS_CODES[statusCode],
      message,
      code,
      ...(typeof boxId === 'string' && boxId ? { boxId } : {}),
      ...(progress && typeof progress === 'object' && !Array.isArray(progress) ? { progress } : {}),
      ...(typeof recoverable === 'boolean' ? { recoverable } : {}),
      ...(typeof jobStatus === 'string' && jobStatus ? { jobStatus } : {}),
    })
  }
}
