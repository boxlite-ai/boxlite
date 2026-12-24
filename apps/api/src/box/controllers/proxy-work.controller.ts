/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { Body, Controller, ForbiddenException, Header, Headers, HttpCode, Post, UseGuards } from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { RunnerAuthGuard } from '../../auth/runner-auth.guard'
import { RunnerContextDecorator } from '../../common/decorators/runner-context.decorator'
import { RunnerContext } from '../../common/interfaces/runner-context.interface'

import { ProxyWorkStore, Ticket } from '../outbound-proxy/proxy-work.store'
import { BoxStartAction } from '../managers/box-actions/box-start.action'
import { PROXY_CAPABILITY } from '../utils/proxy-runner'

type Exchange = { action: string; capability: string; ticket?: Ticket; proof?: unknown }

@ApiExcludeController()
@Controller('runners/proxy-work')
@UseGuards(RunnerAuthGuard)
export class ProxyWorkController {
  constructor(
    private readonly work: ProxyWorkStore,
    private readonly start: BoxStartAction,
  ) {}

  @Post()
  @HttpCode(200)
  @Header('Cache-Control', 'no-store')
  async exchange(
    @RunnerContextDecorator() context: RunnerContext,
    @Headers('authorization') authorization: string | undefined,
    @Body() request: Exchange,
  ) {
    const token = /^Bearer ([^\s]+)$/i.exec(authorization ?? '')?.[1]
    if (!token || request?.capability !== PROXY_CAPABILITY) throw new ForbiddenException()
    if (request.action === 'poll') return { ticket: await this.work.poll(context.runnerId, token) }
    const ticket = request.ticket
    if (
      !ticket ||
      ticket.runnerId !== context.runnerId ||
      ![ticket.organizationId, ticket.attempt, ticket.boxId].every(
        (v) => typeof v === 'string' && v.length > 0 && v.length <= 128,
      )
    )
      throw new ForbiddenException()
    switch (request.action) {
      case 'authorize': {
        const { payload, ...command } = await this.work.authorize(ticket, token, (...args) =>
          this.start.proxyPayload(...args),
        )
        return { command, payload }
      }
      case 'confirm':
        return { status: await this.work.confirm(ticket, token, request.proof) }
      case 'retired':
        await this.work.retired(ticket, token, request.proof)
        break
      case 'stopped':
        await this.work.stopped(ticket, token, request.proof)
        break
      default:
        throw new ForbiddenException()
    }
    return { status: 'confirmed' }
  }
}
