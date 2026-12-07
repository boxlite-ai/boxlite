import { Controller, ForbiddenException, Get, Post, Req, Res, UseGuards } from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { isUUID } from 'class-validator'
import type { Request, Response } from 'express'
import { AnonymousRateLimitGuard } from '../common/guards/anonymous-rate-limit.guard'
import { TypedConfigService } from '../config/typed-config.service'
import { cloudAppRequest, sendCloudAppResponse } from './cloud-app-http'
import { CloudAppService } from './cloud-app.service'
import { verifyState } from './engine/enduser/state'

@Controller('apps/auth')
@ApiExcludeController()
@UseGuards(AnonymousRateLimitGuard)
export class CloudAppAuthController {
  constructor(
    private readonly apps: CloudAppService,
    private readonly config: TypedConfigService,
  ) {}

  @Get('start')
  start(@Req() request: Request, @Res() response: Response) {
    return this.dispatch(request, response, request.query.organization)
  }

  @Get('callback/:provider')
  callback(@Req() request: Request, @Res() response: Response) {
    return this.dispatch(request, response, this.signedOrganization(request.query.state))
  }

  @Post('callback/:provider')
  formCallback(@Req() request: Request, @Res() response: Response) {
    // Express has already consumed Apple's URL-encoded authorization response.
    const form = new URLSearchParams()
    for (const [name, value] of Object.entries(request.body ?? {})) {
      if (typeof value === 'string') form.set(name, value)
    }
    return this.dispatch(request, response, this.signedOrganization(form.get('state')), form)
  }

  private signedOrganization(state: unknown) {
    const secret = this.config.get('cloudApps.sessionSecret')
    if (secret && typeof state === 'string') return verifyState(secret, state)?.organization
  }

  private async dispatch(request: Request, response: Response, organization: unknown, form?: URLSearchParams) {
    if (typeof organization !== 'string' || !isUUID(organization))
      throw new ForbiddenException('Invalid App sign-in state')
    const incoming = cloudAppRequest(request, `http://platform.local${request.originalUrl}`, form)
    await sendCloudAppResponse(await this.apps.internal(incoming, organization), response)
  }
}
