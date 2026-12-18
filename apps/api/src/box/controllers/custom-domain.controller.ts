/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import {
  Body,
  CanActivate,
  Controller,
  Delete,
  ExecutionContext,
  ForbiddenException,
  Get,
  HttpCode,
  Injectable,
  Param,
  ParseUUIDPipe,
  Post,
  UseGuards,
} from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { AuthContext } from '../../common/decorators/auth-context.decorator'
import { OrganizationAuthContext } from '../../common/interfaces/auth-context.interface'
import { CurrentOrganizationPermissions } from '../../organization/decorators/current-organization-permissions.decorator'
import { OrganizationResourceActionGuard } from '../../organization/guards/organization-resource-action.guard'
import { CustomDomainService } from '../services/custom-domain.service'
import { domainWritePermissions } from '../services/domain-permissions'

@Injectable()
class DomainWriteGuard implements CanActivate {
  canActivate(context: ExecutionContext) {
    const { user } = context.switchToHttp().getRequest<{ user: OrganizationAuthContext }>()
    const write = domainWritePermissions(user)
    if (!write.app && !write.box)
      throw new ForbiddenException({ message: 'Forbidden resource', code: 'permission_denied' })
    return true
  }
}

/** Dashboard-only setup API; portable bind/unbind/list DTOs remain separate. */
@ApiExcludeController()
@Controller('organizations/:organizationId/custom-domains')
@UseGuards(CombinedAuthGuard, OrganizationResourceActionGuard, DomainWriteGuard, AuthenticatedRateLimitGuard)
@CurrentOrganizationPermissions()
export class CustomDomainController {
  constructor(private readonly domains: CustomDomainService) {}

  @Get()
  list(@Param('organizationId', ParseUUIDPipe) org: string) {
    return this.domains.list(org)
  }

  @Post()
  create(@Param('organizationId', ParseUUIDPipe) org: string, @Body() body: { hostname?: unknown }) {
    return this.domains.create(org, body?.hostname)
  }

  @Get(':id')
  get(@Param('organizationId', ParseUUIDPipe) org: string, @Param('id', ParseUUIDPipe) id: string) {
    return this.domains.get(org, id)
  }

  @Post(':id/verify')
  @HttpCode(202)
  verify(@Param('organizationId', ParseUUIDPipe) org: string, @Param('id', ParseUUIDPipe) id: string) {
    return this.domains.verify(org, id)
  }

  @Post(':id/prepare')
  @HttpCode(202)
  prepare(@Param('organizationId', ParseUUIDPipe) org: string, @Param('id', ParseUUIDPipe) id: string) {
    return this.domains.prepare(org, id)
  }

  @Post(':id/advance')
  @HttpCode(202)
  advance(@Param('organizationId', ParseUUIDPipe) org: string, @Param('id', ParseUUIDPipe) id: string) {
    return this.domains.advance(org, id)
  }

  @Delete(':id')
  @HttpCode(204)
  delete(
    @Param('organizationId', ParseUUIDPipe) org: string,
    @Param('id', ParseUUIDPipe) id: string,
    @AuthContext() auth: OrganizationAuthContext,
  ) {
    return this.domains.delete(org, id, domainWritePermissions(auth))
  }
}
