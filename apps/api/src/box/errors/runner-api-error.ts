/*
 * Copyright Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

import { HttpException, HttpStatus } from '@nestjs/common'
import { errorCodeForStatus } from '../../exceptions/dependency-outage.exception'

export const RUNNER_NON_JSON_ERROR_CODE = 'runner_non_json_error'

const SERVER_ERROR_CODES: Record<string, true> = {
  internal: true,
  config_error: true,
  upstream_unavailable: true,
  engine_unavailable: true,
  database_error: true,
  timeout: true,
}

function normalizeStatusCode(statusCode?: number, code?: string): number {
  if (code === 'config_error' && statusCode === undefined) return HttpStatus.INTERNAL_SERVER_ERROR
  if (code === RUNNER_NON_JSON_ERROR_CODE) return HttpStatus.BAD_GATEWAY
  if (statusCode === HttpStatus.GATEWAY_TIMEOUT || statusCode === HttpStatus.NOT_IMPLEMENTED) return statusCode
  if (
    (statusCode === HttpStatus.INTERNAL_SERVER_ERROR || statusCode === HttpStatus.SERVICE_UNAVAILABLE) &&
    (code === undefined || Object.hasOwn(SERVER_ERROR_CODES, code))
  )
    return statusCode
  if (statusCode !== undefined && statusCode >= 400 && statusCode < 500 && ![401, 403, 404].includes(statusCode)) {
    return statusCode
  }
  return HttpStatus.BAD_GATEWAY
}

export class RunnerApiError extends HttpException {
  public readonly runnerStatusCode?: number
  public readonly statusCode?: number
  public readonly code: string
  public readonly retryAfterSeconds?: number

  get failureCode(): string | undefined {
    if (this.code === 'config_error' || this.runnerStatusCode === 401 || this.runnerStatusCode === 403)
      return 'internal'
    if (this.getStatus() >= 502) return 'engine_unavailable'
    if (this.getStatus() === HttpStatus.INTERNAL_SERVER_ERROR) return 'internal'
    if (
      (this.getStatus() === HttpStatus.BAD_REQUEST && this.code === 'invalid_argument') ||
      (this.getStatus() === HttpStatus.CONFLICT && this.code === 'invalid_state')
    ) {
      return this.code
    }
    return undefined
  }

  constructor(message: string, statusCode?: number, code?: string, retryAfterSeconds?: number) {
    const reported = code && /^[a-z][a-z0-9_]*$/.test(code) ? code : undefined
    const apiStatusCode = normalizeStatusCode(statusCode, reported)
    const apiCode =
      apiStatusCode === HttpStatus.BAD_GATEWAY || apiStatusCode === HttpStatus.GATEWAY_TIMEOUT
        ? errorCodeForStatus(apiStatusCode)
        : (reported ?? errorCodeForStatus(apiStatusCode))
    super(
      {
        statusCode: apiStatusCode,
        message,
        code: apiCode,
      },
      apiStatusCode,
    )
    this.name = 'RunnerApiError'
    this.runnerStatusCode = statusCode
    this.statusCode = statusCode
    this.code = apiCode
    if (
      apiStatusCode === HttpStatus.SERVICE_UNAVAILABLE &&
      retryAfterSeconds > 0 &&
      Number.isSafeInteger(retryAfterSeconds)
    ) {
      this.retryAfterSeconds = retryAfterSeconds
    }
  }
}
