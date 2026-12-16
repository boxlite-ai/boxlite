/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { CanActivate, ExecutionContext, ForbiddenException, Injectable } from '@nestjs/common'
import { OrganizationAuthContext } from '../../common/interfaces/auth-context.interface'
import { OrganizationResourcePermission } from '../../organization/enums/organization-resource-permission.enum'
import { hasOrganizationResourcePermissions } from '../../organization/guards/organization-resource-action.guard'

const permissions = [OrganizationResourcePermission.READ_VOLUMES, OrganizationResourcePermission.WRITE_VOLUMES]

@Injectable()
export class BoxVolumeAttachmentGuard implements CanActivate {
  canActivate(context: ExecutionContext): boolean {
    const { body, user } = context
      .switchToHttp()
      .getRequest<{ body?: { volumes?: unknown; mounts?: unknown }; user: OrganizationAuthContext }>()
    const attachesVolume = [body?.volumes, body?.mounts].some((entries) => Array.isArray(entries) && entries.length > 0)
    if (attachesVolume && !hasOrganizationResourcePermissions(user, permissions)) {
      throw new ForbiddenException(`Attaching a volume requires: ${permissions.join(', ')}`)
    }
    return true
  }
}
