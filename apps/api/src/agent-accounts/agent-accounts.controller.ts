// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import {
  BadRequestException,
  Body,
  Controller,
  Delete,
  ForbiddenException,
  Get,
  HttpCode,
  Logger,
  NotFoundException,
  Param,
  ParseUUIDPipe,
  Post,
  Query,
  Req,
  Res,
  UseGuards,
} from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { IsObject, IsOptional, IsString, Matches, MaxLength } from 'class-validator'
import type { Request, Response } from 'express'
import { z } from 'zod'
import { RoutePath } from '../../../shared/console-routes'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { requireConsole } from '../boxlite-rest/agent-console'
import { AuthContext } from '../common/decorators/auth-context.decorator'
import { Audit } from '../audit/decorators/audit.decorator'
import { AuditAction } from '../audit/enums/audit-action.enum'
import { AuditTarget } from '../audit/enums/audit-target.enum'
import { AuditService } from '../audit/services/audit.service'
import { CustomHeaders } from '../common/constants/header.constants'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import type { OrganizationAuthContext } from '../common/interfaces/auth-context.interface'
import { TypedConfigService } from '../config/typed-config.service'
import { RequiredOrganizationResourcePermissions } from '../organization/decorators/required-organization-resource-permissions.decorator'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { AgentAccountsService, isProvider, type KeyAccount, type Provider } from './agent-accounts.service'
import { AgentKeysService } from './agent-keys.service'
import { ClaudeLogin } from './claude-login.service'
import { planAttempt, planBinding, planCompletion, planInput } from './claude-plan'

// Codes, states and keys are printable ASCII without spaces.
const TOKEN = /^[\x21-\x7e]+$/

export class ConnectKeyInput {
  @IsString({ message: 'Enter an API key.' })
  // A short-lived AWS key is much longer than the others.
  @MaxLength(5000)
  @Matches(TOKEN, { message: 'This does not look like an API key.' })
  key: string

  /** What this provider needs besides the key, such as a region. Checked against the provider's own rules. */
  @IsOptional()
  @IsObject()
  fields?: Record<string, string>
}
export class CompleteSignInInput {
  @IsString()
  @MaxLength(4096)
  @Matches(TOKEN)
  code: string
  @IsString()
  @MaxLength(200)
  @Matches(TOKEN)
  state: string
  @IsOptional()
  @IsString()
  @MaxLength(200)
  @Matches(/^[\w-]+$/)
  client_id?: string
}

function known(provider: string): Provider {
  requireConsole()
  if (!isProvider(provider)) throw new NotFoundException('Unknown account')
  return provider
}
function takesKey(provider: string): KeyAccount {
  const account = known(provider)
  if (account === 'chatgpt') throw new NotFoundException('This account needs a sign-in')
  return account
}

/** An API key may sit in a Box or a script. With it, nobody may point a person's agents at another account. */
function requireSignedIn(who: OrganizationAuthContext) {
  requireConsole()
  if (who.apiKey) throw new ForbiddenException('Sign in to the Dashboard to connect or remove an account.')
}

@ApiExcludeController()
@Controller('v1/:prefix/agent-accounts')
@UseGuards(CombinedAuthGuard, AuthenticatedRateLimitGuard, OrganizationResourceActionGuard)
@RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
export class AgentAccountsController {
  private readonly logger = new Logger(AgentAccountsController.name)

  constructor(
    private readonly accounts: AgentAccountsService,
    private readonly keys: AgentKeysService,
    private readonly audit: AuditService,
    private readonly claude: ClaudeLogin,
  ) {}

  /** The page asks again while the person enters a one-time code, so this is also where that sign-in ends. */
  @Get()
  async list(@AuthContext() who: OrganizationAuthContext, @Req() req: Request) {
    requireConsole()
    if (!who.apiKey && (await this.accounts.finishCode(who))) await this.recordSignIn(who, req)
    const shared = await this.accounts.shared(who)
    const items = await this.accounts.list(who, shared)
    if (who.apiKey) return { items }
    const named = await this.keys.list(who)
    return { ...named, items: [...items, ...named.items], shared }
  }

  /** Like the record of {@link complete}. Most listings connect nothing, so they leave none. */
  private async recordSignIn(who: OrganizationAuthContext, req: Request) {
    await this.audit
      .createLog({
        actorId: who.userId,
        actorEmail: who.email,
        organizationId: who.organizationId,
        action: AuditAction.CREATE,
        targetType: AuditTarget.AGENT_ACCOUNT,
        targetId: 'chatgpt',
        statusCode: 204,
        ipAddress: req.ip,
        userAgent: req.get('user-agent'),
        source: req.get(CustomHeaders.SOURCE.name),
      })
      .catch((error) => this.logger.error(`Could not record a ChatGPT sign-in of ${who.userId}: ${error}`))
  }

  /** Changes nothing yet, so the audit log only gets the end of the sign-in. */
  @Post('chatgpt/connect')
  @HttpCode(200)
  async startSignIn(@AuthContext() who: OrganizationAuthContext) {
    requireSignedIn(who)
    return this.accounts.usesCodes() ? this.accounts.startCode(who) : { url: await this.accounts.startSignIn(who) }
  }

  @Post('chatgpt/complete')
  @HttpCode(204)
  @Audit({ action: AuditAction.CREATE, targetType: AuditTarget.AGENT_ACCOUNT, targetIdFromRequest: () => 'chatgpt' })
  complete(@AuthContext() who: OrganizationAuthContext, @Body() { code, state, client_id }: CompleteSignInInput) {
    requireSignedIn(who)
    return this.accounts.completeSignIn(who, { code, state, clientId: client_id })
  }

  @Post('claude-plan/connect')
  @HttpCode(200)
  async connectClaude(@AuthContext() who: OrganizationAuthContext, @Body() body: unknown, @Res() res: Response) {
    requireSignedIn(who)
    const target = planInput(body)
    await this.keys.authorizeClaude(who, target)
    res.setHeader('Cache-Control', 'no-store')
    return this.claude.stream(who, planBinding(target), res)
  }

  @Post('claude-plan/attempt')
  @HttpCode(200)
  async claudeAttempt(@AuthContext() who: OrganizationAuthContext, @Body() body: unknown) {
    requireSignedIn(who)
    const input = planAttempt(body)
    await this.keys.authorizeClaude(who, input)
    return this.claude.attempt(who, planBinding(input), input.attempt_id, input.action)
  }

  @Post('claude-plan/complete')
  @HttpCode(200)
  @Audit({
    action: AuditAction.CREATE,
    targetType: AuditTarget.AGENT_ACCOUNT,
    targetIdFromResult: (result) => result.id,
  })
  async completeClaude(@AuthContext() who: OrganizationAuthContext, @Body() body: unknown) {
    requireSignedIn(who)
    const input = planCompletion(body)
    if ('token' in input) return this.keys.saveClaude(who, input, input.token)
    await this.keys.authorizeClaude(who, input)
    return this.claude.complete(who, planBinding(input), input.attempt_id, input.code, (session) =>
      this.keys.saveClaude(who, input, session),
    )
  }

  @Post('claude-plan/usage')
  @HttpCode(204)
  refreshClaudeUsage(@AuthContext() who: OrganizationAuthContext, @Body() body: unknown) {
    requireSignedIn(who)
    const parsed = z.strictObject({ id: z.uuid() }).safeParse(body)
    if (!parsed.success) throw new BadRequestException('Choose a Claude subscription.')
    return this.keys.refreshUsage(who, parsed.data.id)
  }

  @Delete('claude-plan/:id')
  @HttpCode(204)
  @Audit({
    action: AuditAction.DELETE,
    targetType: AuditTarget.AGENT_ACCOUNT,
    targetIdFromRequest: (req) => req.params.id,
  })
  removeClaude(@AuthContext() who: OrganizationAuthContext, @Param('id', ParseUUIDPipe) id: string) {
    requireSignedIn(who)
    return this.keys.remove(who, id, true)
  }

  @Post('claude-plan/policy')
  @HttpCode(204)
  @Audit({
    action: AuditAction.UPDATE,
    targetType: AuditTarget.AGENT_ACCOUNT,
    targetIdFromRequest: () => 'claude-plan',
  })
  setClaudePolicy(@AuthContext() who: OrganizationAuthContext, @Body() body: unknown) {
    requireSignedIn(who)
    const parsed = z
      .union([z.strictObject({ personal_only: z.boolean() }), z.strictObject({ automatic_fallback: z.boolean() })])
      .safeParse(body)
    if (!parsed.success) throw new BadRequestException('Choose one Claude subscription setting.')
    return this.keys.setClaudePolicy(who, parsed.data)
  }

  @Post('claude-plan/order')
  @HttpCode(204)
  @Audit({
    action: AuditAction.UPDATE,
    targetType: AuditTarget.AGENT_ACCOUNT,
    targetIdFromRequest: () => 'claude-plan',
  })
  orderClaude(@AuthContext() who: OrganizationAuthContext, @Body() body: unknown) {
    requireSignedIn(who)
    const parsed = z.strictObject({ ids: z.array(z.uuid()).min(1).max(100) }).safeParse(body)
    if (!parsed.success) throw new BadRequestException('Choose the Claude subscription order.')
    return this.keys.orderClaude(who, parsed.data.ids)
  }

  @Post(':provider/connect')
  @HttpCode(200)
  @Audit({
    action: AuditAction.CREATE,
    targetType: AuditTarget.AGENT_ACCOUNT,
    targetIdFromRequest: (req) => req.params.provider,
  })
  async connectKey(
    @AuthContext() who: OrganizationAuthContext,
    @Param('provider') provider: string,
    @Body() { key, fields }: ConnectKeyInput,
  ) {
    requireSignedIn(who)
    await this.accounts.connectKey(who, takesKey(provider), key, fields)
    return {}
  }

  @Post(':provider/test')
  @HttpCode(204)
  test(@AuthContext() who: OrganizationAuthContext, @Param('provider') provider: string) {
    return this.accounts.test(who, known(provider))
  }

  @Delete(':provider')
  @Audit({
    action: AuditAction.DELETE,
    targetType: AuditTarget.AGENT_ACCOUNT,
    targetIdFromRequest: (req) => req.params.provider,
  })
  async remove(@AuthContext() who: OrganizationAuthContext, @Param('provider') provider: string) {
    requireSignedIn(who)
    return { revoked: await this.accounts.remove(who, known(provider)) }
  }
}

/**
 * Where OpenAI sends the browser. It carries no session here, so this only passes the answer on to
 * the Dashboard, where the signed-in person completes their own attempt.
 */
@ApiExcludeController()
@Controller('agent-accounts/chatgpt/callback')
export class AgentAccountCallbackController {
  constructor(private readonly config: TypedConfigService) {}

  @Get()
  callback(@Query() query: Record<string, unknown>, @Res() res: Response) {
    requireConsole()
    const answer = new URLSearchParams()
    for (const name of ['code', 'state', 'client_id', 'error']) {
      const value = query[name]
      if (typeof value === 'string' && value.length <= 4096) answer.set(name, value)
    }
    res.setHeader('Cache-Control', 'no-store')
    res.setHeader('Referrer-Policy', 'no-referrer')
    res.redirect(302, `${this.config.getOrThrow('dashboardUrl')}${RoutePath.AGENT_ACCOUNTS}?${answer}`)
  }
}
