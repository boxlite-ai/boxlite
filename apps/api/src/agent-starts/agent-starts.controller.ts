// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import {
  Body,
  Controller,
  ForbiddenException,
  Get,
  HttpCode,
  Param,
  ParseUUIDPipe,
  Post,
  UseGuards,
} from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { Type } from 'class-transformer'
import {
  ArrayMaxSize,
  ArrayUnique,
  IsArray,
  IsIn,
  IsObject,
  IsOptional,
  IsString,
  IsUUID,
  Matches,
  MaxLength,
  ValidateIf,
  ValidateNested,
} from 'class-validator'
import { type StartAccount } from '../agent-accounts/agent-keys.service'
import { PROVIDERS, type Provider } from '../agent-accounts/agent-accounts.service'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { requireConsole } from '../boxlite-rest/agent-console'
import { AuthContext } from '../common/decorators/auth-context.decorator'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import type { OrganizationAuthContext } from '../common/interfaces/auth-context.interface'
import { RequiredOrganizationResourcePermissions } from '../organization/decorators/required-organization-resource-permissions.decorator'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { type AgentKind, AGENTS } from './agent-settings'
import { AgentStartsService } from './agent-starts.service'
import { NATIVE_AGENTS, type NativeAgent } from './native-programs'
import { TERMINAL_AGENTS, type TerminalAgent } from './terminal-programs'

class RepositoryInput {
  @IsOptional()
  @IsString()
  // Neither part may be `.` or `..`, because the second one names a folder.
  @Matches(/^(?!\.{1,2}\/)[\w.-]{1,100}\/(?!\.{1,2}$)[\w.-]{1,100}$/, { message: 'Use owner/name for the repository.' })
  repository?: string
}

class FallbackInput {
  @IsIn(AGENTS)
  agent: AgentKind
  @IsIn(PROVIDERS)
  account: Provider
  @IsString()
  @Matches(/^[^\s\p{Cc}]+$/u)
  @MaxLength(200)
  model: string
  @IsOptional()
  @IsUUID()
  credential_id?: string
}

export class StartAgentInput extends RepositoryInput {
  @IsString()
  @MaxLength(20_000)
  @Matches(/\S/, { message: 'Describe the task first.' })
  task: string
  @IsIn([...AGENTS, ...NATIVE_AGENTS], { message: 'This agent is not available yet.' })
  agent: AgentKind | NativeAgent
  @IsIn([...PROVIDERS, 'claude-plan'], { message: 'This account is not available yet.' })
  account: StartAccount
  @IsString()
  @MaxLength(200)
  model: string
  @IsOptional()
  @IsUUID()
  credential_id?: string
  @IsOptional()
  @IsArray()
  @ArrayMaxSize(4)
  @ArrayUnique()
  @IsUUID('all', { each: true })
  fallback_ids?: string[]
  @IsOptional()
  @IsObject()
  @ValidateNested()
  @Type(() => FallbackInput)
  fallback_agent?: FallbackInput
}

export class OpenTerminalInput extends RepositoryInput {
  @IsIn(TERMINAL_AGENTS, { message: 'This agent is not available yet.' })
  agent: TerminalAgent
  @IsOptional()
  @IsString()
  @MaxLength(20_000)
  @Matches(/\S/)
  task?: string
  @ValidateIf((input: OpenTerminalInput) => input.account !== undefined || input.model !== undefined)
  @IsIn(['chatgpt'])
  account?: 'chatgpt'
  @ValidateIf((input: OpenTerminalInput) => input.account !== undefined || input.model !== undefined)
  @IsString()
  @Matches(/\S/)
  @MaxLength(200)
  model?: string
}

@ApiExcludeController()
@Controller('v1/:prefix/agent-starts')
@UseGuards(CombinedAuthGuard, AuthenticatedRateLimitGuard, OrganizationResourceActionGuard)
@RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
export class AgentStartsController {
  constructor(private readonly starts: AgentStartsService) {}

  @Post()
  @HttpCode(202)
  start(@AuthContext() who: OrganizationAuthContext, @Body() input: StartAgentInput) {
    requireConsole()
    // An API key may sit in a Box or a script. With it, nobody may spend a person's connected account.
    if (who.apiKey) throw new ForbiddenException('Sign in to the Dashboard to start an agent.')
    return this.starts.start(who, input)
  }

  @Post('terminal')
  @HttpCode(202)
  open(
    @AuthContext() who: OrganizationAuthContext,
    @Body() { agent, task, repository, account, model }: OpenTerminalInput,
  ) {
    requireConsole()
    if (who.apiKey) throw new ForbiddenException('Sign in to the Dashboard to open an agent.')
    return this.starts.open(who, agent, { task, repository, account, model })
  }

  @Get(':id')
  get(@AuthContext() who: OrganizationAuthContext, @Param('id', ParseUUIDPipe) id: string) {
    requireConsole()
    return this.starts.get(who, id)
  }
}
