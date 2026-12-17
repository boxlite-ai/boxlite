/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { HttpException, Module, OnModuleInit } from '@nestjs/common'
import { HttpAdapterHost } from '@nestjs/core'
import { Request, Response, NextFunction } from 'express'
import { STATUS_CODES } from 'node:http'
import { isAgentApiPath } from '../../boxlite-rest/agent-path'

const ADMIN_API_PATH = /^\/(?:api\/)?v1\/organizations(?:\/|$)/

/**
 * Normalize the client errors emitted by Express's JSON and form parsers. Each
 * carries its 4xx status, whether body-parser typed it or not: a body that is
 * not JSON is typed, one whose decompression fails is not.
 */
export function bodyParserException(error: unknown): HttpException | undefined {
  if (!(error instanceof Error)) return
  const status = 'status' in error ? error.status : undefined
  if (status !== 400 && status !== 413 && status !== 415) return
  const message =
    'type' in error && error.type === 'entity.parse.failed' ? 'Invalid JSON in request body' : error.message
  const code = status === 415 ? 'unsupported' : 'invalid_argument'
  return new HttpException({ statusCode: status, error: STATUS_CODES[status], message, code }, status)
}
@Module({})
export class BodyParserErrorModule implements OnModuleInit {
  constructor(private readonly httpAdapterHost: HttpAdapterHost) {}

  onModuleInit() {
    const app = this.httpAdapterHost.httpAdapter.getInstance()

    app.use((err: unknown, req: Request, res: Response, next: NextFunction) => {
      const errorType = err instanceof Error && 'type' in err ? err.type : undefined
      if (isAgentApiPath(req.path)) {
        if (errorType === 'entity.parse.failed' || errorType === 'entity.too.large') {
          const tooLarge = errorType === 'entity.too.large'
          return res.status(tooLarge ? 413 : 400).json({
            error: {
              type: tooLarge ? 'ResourceExhaustedError' : 'InvalidArgumentError',
              code: tooLarge ? 'resource_exhausted' : 'invalid_argument',
              message: tooLarge ? 'Request body too large' : 'Invalid JSON in request body',
              request_id: req.get('X-Request-Id'),
            },
          })
        }
        return next(err)
      }
      if (ADMIN_API_PATH.test(req.path)) {
        return next(err)
      }
      const exception = bodyParserException(err)
      if (exception) return res.status(exception.getStatus()).json(exception.getResponse())

      next(err)
    })
  }
}
