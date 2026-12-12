/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Module, OnModuleInit, BadRequestException } from '@nestjs/common'
import { HttpAdapterHost } from '@nestjs/core'
import { Request, Response, NextFunction } from 'express'
import { isAgentApiPath } from '../../boxlite-rest/agent-path'
@Module({})
export class BodyParserErrorModule implements OnModuleInit {
  constructor(private readonly httpAdapterHost: HttpAdapterHost) {}

  onModuleInit() {
    const app = this.httpAdapterHost.httpAdapter.getInstance()

    app.use((err: Error & { body?: unknown; type?: string }, req: Request, res: Response, next: NextFunction) => {
      if (isAgentApiPath(req.path) && (err.type === 'entity.parse.failed' || err.type === 'entity.too.large')) {
        const tooLarge = err.type === 'entity.too.large'
        return res.status(tooLarge ? 413 : 400).json({
          error: {
            type: tooLarge ? 'ResourceExhaustedError' : 'InvalidArgumentError',
            code: tooLarge ? 'resource_exhausted' : 'invalid_argument',
            message: tooLarge ? 'Request body too large' : 'Invalid JSON in request body',
            request_id: req.get('X-Request-Id'),
          },
        })
      }
      if (err instanceof SyntaxError && 'body' in err) {
        const response = new BadRequestException('Invalid JSON in request body').getResponse()
        return res.status(400).json(response)
      }

      next(err)
    })
  }
}
