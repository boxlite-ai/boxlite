// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import {
  BadRequestException,
  Body,
  Controller,
  Delete,
  Get,
  HttpCode,
  Param,
  ParseUUIDPipe,
  Post,
  UseGuards,
} from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { z } from 'zod'
import { Audit } from '../audit/decorators/audit.decorator'
import { AuditAction } from '../audit/enums/audit-action.enum'
import { AuditTarget } from '../audit/enums/audit-target.enum'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { requireConsole } from '../boxlite-rest/agent-console'
import { AuthContext } from '../common/decorators/auth-context.decorator'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import type { OrganizationAuthContext } from '../common/interfaces/auth-context.interface'
import { CurrentOrganizationPermissions } from '../organization/decorators/current-organization-permissions.decorator'
import { RequiredOrganizationResourcePermissions } from '../organization/decorators/required-organization-resource-permissions.decorator'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { AgentKeysService } from './agent-keys.service'

const input = z.strictObject({
  id: z.uuid().optional(),
  provider: z.string().min(1).max(64),
  label: z
    .string()
    .trim()
    .min(1)
    .max(80)
    .regex(/^[^\p{Cc}]+$/u),
  scope: z.enum(['personal', 'organization']),
  key: z
    .string()
    .max(5000)
    .regex(/^[\x21-\x7e]+$/),
  fields: z.record(z.string(), z.string()).optional(),
  is_default: z.boolean().optional(),
  allowed_models: z.array(z.string().min(1).max(200)).min(1).max(500).optional(),
})

@ApiExcludeController()
@Controller('v1/:prefix/agent-keys')
@UseGuards(CombinedAuthGuard, AuthenticatedRateLimitGuard, OrganizationResourceActionGuard)
@CurrentOrganizationPermissions()
@RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
export class AgentKeysController {
  constructor(private readonly keys: AgentKeysService) {}

  @Post()
  @Audit({
    action: AuditAction.CREATE,
    targetType: AuditTarget.AGENT_ACCOUNT,
    targetIdFromResult: (result) => result.id,
  })
  create(@AuthContext() who: OrganizationAuthContext, @Body() body: unknown) {
    requireConsole()
    const parsed = input.safeParse(body)
    if (!parsed.success) throw new BadRequestException('Enter a name, key and valid model choices.')
    return this.keys.create(who, parsed.data)
  }

  @Post(':id/test')
  @HttpCode(204)
  test(@AuthContext() who: OrganizationAuthContext, @Param('id', ParseUUIDPipe) id: string) {
    requireConsole()
    return this.keys.test(who, id)
  }

  @Delete(':id')
  @HttpCode(204)
  @Audit({
    action: AuditAction.DELETE,
    targetType: AuditTarget.AGENT_ACCOUNT,
    targetIdFromRequest: (req) => req.params.id,
  })
  remove(@AuthContext() who: OrganizationAuthContext, @Param('id', ParseUUIDPipe) id: string) {
    requireConsole()
    return this.keys.remove(who, id)
  }

  @Get('boxes/:boxId')
  get(@AuthContext() who: OrganizationAuthContext, @Param('boxId') boxId: string) {
    requireConsole()
    return this.keys.get(who, boxId)
  }

  @Post('boxes/:boxId/switch')
  @HttpCode(204)
  @Audit({
    action: AuditAction.UPDATE,
    targetType: AuditTarget.BOX,
    targetIdFromRequest: (req) => req.params.boxId,
  })
  switchPayer(@AuthContext() who: OrganizationAuthContext, @Param('boxId') boxId: string, @Body() body: unknown) {
    requireConsole()
    const parsed = z.strictObject({ revision: z.string().regex(/^[a-f0-9]{64}$/) }).safeParse(body)
    if (!parsed.success) throw new BadRequestException('Confirm the next paying account shown for this Box.')
    return this.keys.switchPayer(who, boxId, parsed.data.revision)
  }
}
