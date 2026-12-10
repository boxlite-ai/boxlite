/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { HttpException, Module, OnModuleInit } from '@nestjs/common'
import { HttpAdapterHost } from '@nestjs/core'
import { Request, Response, NextFunction } from 'express'
import { STATUS_CODES } from 'node:http'

/** Normalize the client errors emitted by Express's JSON and form parsers. */
export function bodyParserException(error: unknown): HttpException | undefined {
  if (!(error instanceof Error)) return
  const status = 'status' in error ? error.status : undefined
  const type = 'type' in error ? error.type : undefined
  switch (type) {
    case 'entity.parse.failed':
    case 'request.size.invalid':
    case 'request.aborted':
    case 'querystring.parse.rangeError':
    case 'entity.too.large':
    case 'parameters.too.many':
    case 'encoding.unsupported':
    case 'charset.unsupported': {
      if (status !== 400 && status !== 413 && status !== 415) return
      const message =
        type === 'entity.parse.failed' && error instanceof SyntaxError ? 'Invalid JSON in request body' : error.message
      const code = status === 415 ? 'unsupported' : 'invalid_argument'
      return new HttpException({ statusCode: status, error: STATUS_CODES[status], message, code }, status)
    }
  }
}

@Module({})
export class BodyParserErrorModule implements OnModuleInit {
  constructor(private readonly httpAdapterHost: HttpAdapterHost) {}

  onModuleInit() {
    const app = this.httpAdapterHost.httpAdapter.getInstance()

    app.use((err: unknown, _req: Request, res: Response, next: NextFunction) => {
      const exception = bodyParserException(err)
      if (exception) return res.status(exception.getStatus()).json(exception.getResponse())

      next(err)
    })
  }
}
