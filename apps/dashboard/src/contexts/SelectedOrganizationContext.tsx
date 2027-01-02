/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Organization, OrganizationRolePermissionsEnum, OrganizationUser } from '@boxlite-ai/api-client'

import { createContext } from 'react'

export interface ISelectedOrganizationContext {
  selectedOrganization: Organization | null
  organizationMembersStatus?: 'loading' | 'ready' | 'error'
  organizationMembers: OrganizationUser[]
  refreshOrganizationMembers: () => Promise<OrganizationUser[]>
  refreshOrganizationPermissions: (organizationId: string) => Promise<void>
  authenticatedUserOrganizationMember: OrganizationUser | null
  authenticatedUserHasPermission: (permission: OrganizationRolePermissionsEnum) => boolean
  onSelectOrganization: (organizationId: string, isActive?: () => boolean) => Promise<boolean>
}

export const SelectedOrganizationContext = createContext<ISelectedOrganizationContext | undefined>(undefined)
