/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import type { OrganizationAuthContext } from '../../common/interfaces/auth-context.interface'
import { OrganizationMemberRole } from '../enums/organization-member-role.enum'
import type { OrganizationUserService } from '../services/organization-user.service'

export async function isOwnerSession(auth: OrganizationAuthContext, users: OrganizationUserService): Promise<boolean> {
  if (auth.apiKey || !auth.userId) return false
  // System administrators can pass organization access without a membership.
  const membership = auth.organizationUser ?? (await users.findOne(auth.organization.id, auth.userId))
  return membership?.role === OrganizationMemberRole.OWNER
}
