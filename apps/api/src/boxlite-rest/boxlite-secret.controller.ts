/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import {
  Body,
  Controller,
  Delete,
  ForbiddenException,
  Get,
  Header,
  HttpCode,
  Param,
  ParseUUIDPipe,
  Post,
  Query,
  UseGuards,
  UsePipes,
} from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { Audit, TypedRequest } from '../audit/decorators/audit.decorator'
import { AuditAction } from '../audit/enums/audit-action.enum'
import { AuditTarget } from '../audit/enums/audit-target.enum'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { validateSecrets } from '../box/services/box.service'
import { OrgSecretRetirementService } from '../box/services/org-secret-retirement.service'
import { SecretServerClient } from '../box/services/secret-server-client'
import { AuthContext } from '../common/decorators/auth-context.decorator'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { OrganizationAuthContext } from '../common/interfaces/auth-context.interface'
import { ReplayValidationPipe } from '../common/replay-validation.pipe'
import { RequiredOrganizationResourcePermissions } from '../organization/decorators/required-organization-resource-permissions.decorator'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { OrganizationService } from '../organization/services/organization.service'
import { SecretPageQuery, adminNextPage } from './dto/admin-page-query.dto'
import { SecretSpecDto } from './dto/create-box.dto'

@Controller('v1/secrets')
@ApiExcludeController()
@UseGuards(CombinedAuthGuard, OrganizationResourceActionGuard, AuthenticatedRateLimitGuard)
@UsePipes(new ReplayValidationPipe({ transform: true, whitelist: true, forbidNonWhitelisted: true }))
export class BoxliteSecretController {
  constructor(
    private readonly store: SecretServerClient,
    private readonly retirements: OrgSecretRetirementService,
    private readonly organizations: OrganizationService,
  ) {}

  @Post()
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_SECRETS])
  @Audit({
    action: AuditAction.CREATE,
    targetType: AuditTarget.SECRET,
    targetIdFromResult: (result: { id: string }) => result.id,
    requestMetadata: { body: (req: TypedRequest<SecretSpecDto>) => ({ name: req.body?.name }) },
  })
  async create(@AuthContext() auth: OrganizationAuthContext, @Body() secret: SecretSpecDto) {
    const org = this.organizationId(auth)
    validateSecrets([secret])
    return this.store.createOrganizationSecret(org, auth.userId, secret)
  }

  @Get()
  @Header('Cache-Control', 'no-store')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.READ_SECRETS])
  async list(@AuthContext() auth: OrganizationAuthContext, @Query() page: SecretPageQuery) {
    const org = this.organizationId(auth)
    const rows = await this.store.listOrganizationSecrets(org, page.after(org, 'secrets'), page.pageSize + 1)
    return {
      secrets: rows.slice(0, page.pageSize),
      ...adminNextPage(rows, page.pageSize, org, 'secrets', (row) => row.id),
    }
  }

  @Delete(':secretId')
  @HttpCode(204)
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_SECRETS])
  @Audit({
    action: AuditAction.DELETE,
    targetType: AuditTarget.SECRET,
    targetIdFromRequest: (req) => req.params.secretId,
  })
  async remove(@AuthContext() auth: OrganizationAuthContext, @Param('secretId', ParseUUIDPipe) id: string) {
    await this.retirements.remove(this.organizationId(auth), id.toLowerCase())
  }

  private organizationId(auth: OrganizationAuthContext): string {
    if (!auth.organizationId || auth.organization?.id !== auth.organizationId)
      throw new ForbiddenException('Organization identity required')
    this.organizations.assertOrganizationIsNotSuspended(auth.organization)
    return auth.organizationId
  }
}
