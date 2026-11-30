/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  Controller,
  Get,
  Headers,
  HttpCode,
  NotFoundException,
  Post,
  UnauthorizedException,
  UseGuards,
} from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { AnonymousRateLimitGuard } from '../common/guards/anonymous-rate-limit.guard'
import { TypedConfigService } from '../config/typed-config.service'
import { AccountLinkService } from './account-link.service'
import type { AccountLinkPreparation, AccountLinkRegistrationProof } from './account-link-consent-jobs.service'

/**
 * Called by the Post-Login Action, never by a browser: the request carries no
 * user session, only the Action's signed token.
 */
@ApiExcludeController()
@Controller('auth/link')
export class AccountLinkController {
  constructor(
    private readonly configService: TypedConfigService,
    private readonly accountLink: AccountLinkService,
  ) {}

  /** Move a user's BoxLite data to the account it is about to be linked into. */
  @Post('adopt')
  @HttpCode(204)
  @UseGuards(AnonymousRateLimitGuard)
  async adopt(@Headers('authorization') authorization?: string): Promise<void> {
    await this.accountLink.adopt(this.requestToken(authorization))
  }

  @Post('prepare')
  @UseGuards(AnonymousRateLimitGuard)
  async prepare(@Headers('authorization') authorization?: string): Promise<AccountLinkPreparation> {
    return this.accountLink.prepare(this.requestToken(authorization))
  }

  @Post('result')
  @HttpCode(204)
  @UseGuards(AnonymousRateLimitGuard)
  async result(@Headers('authorization') authorization?: string): Promise<void> {
    await this.accountLink.result(this.requestToken(authorization))
  }

  /** Whether BoxLite already has the user the Action names. */
  @Get('status')
  @UseGuards(AnonymousRateLimitGuard)
  async status(@Headers('authorization') authorization?: string): Promise<{ known: boolean }> {
    return this.accountLink.status(this.requestToken(authorization))
  }

  @Get('registration-proof')
  @UseGuards(AnonymousRateLimitGuard)
  async registrationProof(@Headers('authorization') authorization?: string): Promise<AccountLinkRegistrationProof> {
    return this.accountLink.registrationProof(this.requestToken(authorization))
  }

  private requestToken(authorization: string | undefined): string {
    if (!this.configService.get('oidc.accountLink.enabled')) {
      throw new NotFoundException()
    }
    const token = /^Bearer (\S+)$/.exec(authorization ?? '')?.[1]
    if (!token) {
      throw new UnauthorizedException('A bearer token is required.')
    }
    return token
  }
}
