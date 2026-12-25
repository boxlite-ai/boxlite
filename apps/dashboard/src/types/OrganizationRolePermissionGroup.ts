/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { RolePermission } from '@/lib/resource-permissions'

export interface OrganizationRolePermissionGroup {
  name: string
  permissions: RolePermission[]
}
