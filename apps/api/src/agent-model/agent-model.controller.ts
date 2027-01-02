// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { Controller, Get, HttpCode, HttpException, Logger, Post, Req, Res } from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import type { Request, Response } from 'express'
import { requireConsole } from '../boxlite-rest/agent-console'
import { AgentModelService, type RelayPath } from './agent-model.service'

/** The only model routes an agent in a Box can reach. Its key is the Box's, not a person's. */
@ApiExcludeController()
@Controller('agent-model/v1')
export class AgentModelController {
  private readonly logger = new Logger(AgentModelController.name)

  constructor(private readonly models: AgentModelService) {}

  @Post('fallback')
  @HttpCode(200)
  switchAgent(@Req() req: Request) {
    requireConsole()
    return this.models.switchAgent(req)
  }

  @Post('responses')
  responses(@Req() req: Request, @Res() res: Response) {
    return this.relay(req, res, '/responses')
  }

  @Post('messages')
  messages(@Req() req: Request, @Res() res: Response) {
    return this.relay(req, res, '/messages')
  }

  @Post('chat/completions')
  chat(@Req() req: Request, @Res() res: Response) {
    return this.relay(req, res, '/chat/completions')
  }

  @Get('models')
  list(@Req() req: Request, @Res() res: Response) {
    return this.relay(req, res, '/models')
  }

  private async relay(req: Request, res: Response, path: RelayPath) {
    requireConsole()
    try {
      await this.models.relay(req, res, path)
    } catch (error) {
      if (!(error instanceof HttpException)) this.logger.error(`A model request failed: ${error}`)
      if (res.headersSent) return void res.destroy()
      // Answered here, in the provider's shape. The API's own filter counts a 401 against the caller's
      // address, which many Boxes share.
      const status = error instanceof HttpException ? error.getStatus() : 502
      const message = error instanceof HttpException ? error.message : 'The model request failed. Try again.'
      res.status(status).json({ error: { message, type: 'boxlite_error', code: String(status) } })
    }
  }
}
