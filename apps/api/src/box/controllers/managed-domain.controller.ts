/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { Controller, Delete, HttpCode, Param, UseGuards } from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { Audit } from '../../audit/decorators/audit.decorator'
import { AuditAction } from '../../audit/enums/audit-action.enum'
import { AuditTarget } from '../../audit/enums/audit-target.enum'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { AuthContext } from '../../common/decorators/auth-context.decorator'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { OrganizationAuthContext } from '../../common/interfaces/auth-context.interface'
import { CurrentOrganizationPermissions } from '../../organization/decorators/current-organization-permissions.decorator'
import { OrganizationResourceActionGuard } from '../../organization/guards/organization-resource-action.guard'
import { domainWritePermissions } from '../services/domain-permissions'
import { DomainService } from '../services/domain.service'

@ApiExcludeController()
@Controller('organizations/:organizationId/managed-domains')
@UseGuards(CombinedAuthGuard, OrganizationResourceActionGuard, AuthenticatedRateLimitGuard)
@CurrentOrganizationPermissions()
export class ManagedDomainController {
  constructor(private readonly domains: DomainService) {}

  @Delete(':hostname')
  @HttpCode(204)
  @Audit({
    action: AuditAction.DELETE,
    targetType: AuditTarget.DOMAIN,
    targetIdFromRequest: (req) => req.params.hostname,
  })
  delete(@AuthContext() auth: OrganizationAuthContext, @Param('hostname') hostname: string) {
    return this.domains.deleteManaged(auth.organizationId, hostname, domainWritePermissions(auth))
  }
}
