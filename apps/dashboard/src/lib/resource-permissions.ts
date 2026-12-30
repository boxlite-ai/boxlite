/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  CreateApiKeyPermissionsEnum,
  CreateApiKeyProxyPermissionsEnum,
  OrganizationRolePermissionsEnum,
} from '@boxlite-ai/api-client'

export type ResourcePermission = CreateApiKeyPermissionsEnum | CreateApiKeyProxyPermissionsEnum

export type RolePermission = OrganizationRolePermissionsEnum | CreateApiKeyProxyPermissionsEnum

function isProxyPermission(permission: ResourcePermission): permission is CreateApiKeyProxyPermissionsEnum {
  return Object.values(CreateApiKeyProxyPermissionsEnum).some((value) => value === permission)
}

export function splitResourcePermissions<T extends ResourcePermission>(selection: T[]) {
  return {
    permissions: selection.filter(
      (permission): permission is T & CreateApiKeyPermissionsEnum => !isProxyPermission(permission),
    ),
    proxyPermissions: selection.filter((permission): permission is T & CreateApiKeyProxyPermissionsEnum =>
      isProxyPermission(permission),
    ),
  }
}
