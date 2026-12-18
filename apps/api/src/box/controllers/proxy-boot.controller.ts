/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { Body, Controller, ForbiddenException, Header, Headers, HttpCode, Post, Req, UseGuards } from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { RunnerAuthGuard } from '../../auth/runner-auth.guard'
import { RunnerContextDecorator } from '../../common/decorators/runner-context.decorator'
import { RunnerContext } from '../../common/interfaces/runner-context.interface'
import { createHmac } from 'node:crypto'
import type { Request } from 'express'
import type { ProxyClaim, ProxyWork } from '../outbound-proxy/proxy-exchange'
import { verifyMigration } from '../outbound-proxy/proxy-migration'
import { ProxyRouteService } from '../outbound-proxy/proxy-route.service'
import { authenticatedRunner, ProxyBootStore, validBootToken } from '../outbound-proxy/proxy-boot.store'

@ApiExcludeController()
@Controller('runners/protected-bootstrap')
@UseGuards(CombinedAuthGuard, RunnerAuthGuard)
export class ProxyBootController {
  constructor(
    private readonly store: ProxyBootStore,
    private readonly routes: ProxyRouteService,
  ) {}

  @Post('poll')
  @HttpCode(200)
  @Header('Cache-Control', 'no-store')
  async poll(
    @RunnerContextDecorator() context: RunnerContext,
    @Headers('authorization') authorization: string | undefined,
    @Body() request: { capabilities: string[] },
    @Req() req: Request,
  ) {
    const token = bearer(authorization)
    if (!Array.isArray(request?.capabilities) || !request.capabilities.includes('outbound-proxy-v1')) throw denied()
    const abort = new AbortController()
    const cancel = () => abort.abort()
    req.res?.once('close', cancel)
    try {
      const work = await this.store.exchange.poll(context.runnerId, token, abort.signal)
      if (work) await this.check(work, token, 'poll')
      return { work }
    } finally {
      req.res?.off('close', cancel)
    }
  }

  @Post('authorize')
  @HttpCode(200)
  @Header('Cache-Control', 'no-store')
  async authorize(
    @RunnerContextDecorator() context: RunnerContext,
    @Headers('authorization') authorization: string | undefined,
    @Body() claim: ProxyClaim,
  ) {
    const token = bearer(authorization)
    const pending = await this.store.exchange.match(context.runnerId, token, claim, 'grant')
    const grant = await this.check(pending.work, token, 'grant', claim.native_id)
    await this.store.exchange.issued(pending)
    return { ...grant, runner_id: context.runnerId, box_id: pending.work.box_id }
  }

  @Post('complete')
  @HttpCode(200)
  async complete(
    @RunnerContextDecorator() context: RunnerContext,
    @Headers('authorization') authorization: string | undefined,
    @Body() request: { claim: ProxyClaim; result: unknown },
  ) {
    const token = bearer(authorization)
    const pending = await this.store.exchange.match(context.runnerId, token, request?.claim, 'complete')
    await this.check(pending.work, token, 'complete')
    return this.store.exchange.complete(pending, token, request.result)
  }

  private async check(work: ProxyWork, token: string, stage: 'poll' | 'grant' | 'complete', nativeId?: string) {
    const { box_id, runner_id, operation, body } = work
    if (!validBootToken(box_id) || (nativeId && !validBootToken(nativeId))) throw denied()
    if (operation === 'probe') {
      await this.store.verifyProbe(runner_id, token)
      return {}
    }
    if (operation === 'migration') return verifyMigration(this.store.db, work, token, stage, nativeId)
    if (operation === 'capture') {
      if (stage === 'grant' && !nativeId) throw denied()
      return this.store.verifyCapture(box_id, runner_id, token, body, nativeId)
    }
    if (operation === 'managed-route') {
      if (stage === 'grant' && !nativeId) throw denied()
      const grant = await this.routes.verifyPoll(box_id, runner_id, body, stage, (tx) =>
        authenticatedRunner(tx, token, runner_id),
      )
      return { ...grant, native_id: nativeId }
    }
    const command = JSON.parse(body)
    return this.store.authorize(
      runner_id,
      token,
      {
        box_id,
        operation,
        key: command.key ?? command,
        fingerprint: createHmac('sha256', Buffer.from(work.nonce, 'base64url')).update(body).digest('hex'),
        epoch: command.epoch,
        generation: command.generation,
        native_id: nativeId,
      },
      stage,
    )
  }
}

const denied = () => new ForbiddenException('Proxy exchange denied')

function bearer(header?: string) {
  const token = /^Bearer ([^\s]+)$/i.exec(header ?? '')?.[1]
  if (!token) throw denied()
  return token
}
