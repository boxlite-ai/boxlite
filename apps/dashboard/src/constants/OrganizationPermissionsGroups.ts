/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { OrganizationRolePermissionGroup } from '@/types/OrganizationRolePermissionGroup'
import { OrganizationRolePermissionsEnum, OrganizationRoleProxyPermissionsEnum } from '@boxlite-ai/api-client'

export const ORGANIZATION_ROLE_PERMISSIONS_GROUPS: OrganizationRolePermissionGroup[] = [
  {
    name: 'Secrets',
    permissions: [OrganizationRolePermissionsEnum.READ_SECRETS, OrganizationRolePermissionsEnum.WRITE_SECRETS],
  },
  {
    name: 'Boxes',
    permissions: [OrganizationRolePermissionsEnum.WRITE_BOXES, OrganizationRolePermissionsEnum.DELETE_BOXES],
  },
  {
    name: 'Apps',
    permissions: [
      OrganizationRolePermissionsEnum.READ_APPS,
      OrganizationRolePermissionsEnum.WRITE_APPS,
      OrganizationRolePermissionsEnum.DELETE_APPS,
    ],
  },
  {
    // Write creates and deletes aliases. An image enters the catalog by being used, so
    // creating a box records it without any of these.
    name: 'Images',
    permissions: [
      OrganizationRolePermissionsEnum.READ_IMAGES,
      OrganizationRolePermissionsEnum.WRITE_IMAGES,
      OrganizationRolePermissionsEnum.DELETE_IMAGES,
    ],
  },
  {
    name: 'Registries',
    permissions: [
      OrganizationRolePermissionsEnum.READ_REGISTRIES,
      OrganizationRolePermissionsEnum.WRITE_REGISTRIES,
      OrganizationRolePermissionsEnum.DELETE_REGISTRIES,
    ],
  },
  {
    name: 'Volumes',
    permissions: [
      OrganizationRolePermissionsEnum.READ_VOLUMES,
      OrganizationRolePermissionsEnum.WRITE_VOLUMES,
      OrganizationRolePermissionsEnum.DELETE_VOLUMES,
    ],
  },
  {
    name: 'Outbound proxies',
    permissions: [
      OrganizationRoleProxyPermissionsEnum.READ_PROXIES,
      OrganizationRoleProxyPermissionsEnum.WRITE_PROXIES,
      OrganizationRoleProxyPermissionsEnum.DELETE_PROXIES,
    ],
  },
]
