/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { CanActivate, ExecutionContext, Injectable } from '@nestjs/common'
import type { OrganizationAuthContext } from '../../common/interfaces/auth-context.interface'
import { OrganizationResourcePermission } from '../../organization/enums/organization-resource-permission.enum'
import { isOwnerSession } from '../../organization/guards/owner-session'
import { OrganizationUserService } from '../../organization/services/organization-user.service'
import { SystemRole } from '../../user/enums/system-role.enum'

@Injectable()
export class WebhookManagementGuard implements CanActivate {
  constructor(private readonly organizationUsers: OrganizationUserService) {}

  async canActivate(context: ExecutionContext): Promise<boolean> {
    const auth: OrganizationAuthContext = context.switchToHttp().getRequest().user
    if (!auth.apiKey) return isOwnerSession(auth, this.organizationUsers)
    if (auth.role === SystemRole.ADMIN) return true
    return (
      auth.apiKey.organizationId === auth.organization.id &&
      auth.apiKey.permissions?.includes(OrganizationResourcePermission.WRITE_WEBHOOKS) === true
    )
  }
}
