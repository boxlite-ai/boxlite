/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { ForbiddenException } from '@nestjs/common'
import { OrganizationAuthContext } from '../../common/interfaces/auth-context.interface'
import { OrganizationResourcePermission } from '../../organization/enums/organization-resource-permission.enum'
import { hasOrganizationResourcePermissions } from '../../organization/guards/organization-resource-action.guard'

export type DomainWritePermissions = Record<'app' | 'box', boolean>

export function domainWritePermissions(auth: OrganizationAuthContext): DomainWritePermissions {
  return {
    app: hasOrganizationResourcePermissions(auth, [OrganizationResourcePermission.WRITE_APPS]),
    box: hasOrganizationResourcePermissions(auth, [OrganizationResourcePermission.WRITE_BOXES]),
  }
}

export function requireDomainDeletePermission(
  write: DomainWritePermissions,
  binding?: { app_id: string | null; box_id: string | null },
) {
  const allowed = binding?.app_id ? write.app : binding?.box_id ? write.box : write.box || write.app
  if (!allowed) throw new ForbiddenException('You do not have permission to delete this domain')
}
