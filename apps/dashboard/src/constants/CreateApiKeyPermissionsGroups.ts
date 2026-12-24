/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { CreateApiKeyPermissionsEnum, CreateApiKeyProxyPermissionsEnum } from '@boxlite-ai/api-client'
import { ResourcePermission } from '@/lib/resource-permissions'

export const CREATE_API_KEY_PERMISSIONS_GROUPS: { name: string; permissions: ResourcePermission[] }[] = [
  {
    name: 'Webhooks',
    permissions: [CreateApiKeyPermissionsEnum.WRITE_WEBHOOKS],
  },
  {
    name: 'Secrets',
    permissions: [CreateApiKeyPermissionsEnum.READ_SECRETS, CreateApiKeyPermissionsEnum.WRITE_SECRETS],
  },
  {
    name: 'Members',
    permissions: [CreateApiKeyPermissionsEnum.READ_MEMBERS, CreateApiKeyPermissionsEnum.WRITE_MEMBERS],
  },
  {
    name: 'Boxes',
    permissions: [CreateApiKeyPermissionsEnum.WRITE_BOXES, CreateApiKeyPermissionsEnum.DELETE_BOXES],
  },
  {
    name: 'Apps',
    permissions: [
      CreateApiKeyPermissionsEnum.READ_APPS,
      CreateApiKeyPermissionsEnum.WRITE_APPS,
      CreateApiKeyPermissionsEnum.DELETE_APPS,
    ],
  },
  {
    // Write creates and deletes catalog aliases without silent replacement.
    // Using an image records it without any of these.
    name: 'Images',
    permissions: [
      CreateApiKeyPermissionsEnum.READ_IMAGES,
      CreateApiKeyPermissionsEnum.WRITE_IMAGES,
      CreateApiKeyPermissionsEnum.DELETE_IMAGES,
    ],
  },
  {
    // So a key can manage its organization's registry logins, which is how
    // the SDK adds one. None of them reads a password back.
    name: 'Registries',
    permissions: [
      CreateApiKeyPermissionsEnum.READ_REGISTRIES,
      CreateApiKeyPermissionsEnum.WRITE_REGISTRIES,
      CreateApiKeyPermissionsEnum.DELETE_REGISTRIES,
    ],
  },
  {
    name: 'Volumes',
    permissions: [
      CreateApiKeyPermissionsEnum.READ_VOLUMES,
      CreateApiKeyPermissionsEnum.WRITE_VOLUMES,
      CreateApiKeyPermissionsEnum.DELETE_VOLUMES,
    ],
  },
  {
    // The API still stores these permissions for the retired template subsystem.
    name: 'Templates (legacy)',
    permissions: [CreateApiKeyPermissionsEnum.WRITE_TEMPLATES, CreateApiKeyPermissionsEnum.DELETE_TEMPLATES],
  },
  {
    name: 'Audit logs',
    permissions: [CreateApiKeyPermissionsEnum.READ_AUDIT_LOGS],
  },
  {
    name: 'Outbound proxies',
    permissions: [
      CreateApiKeyProxyPermissionsEnum.READ_PROXIES,
      CreateApiKeyProxyPermissionsEnum.WRITE_PROXIES,
      CreateApiKeyProxyPermissionsEnum.DELETE_PROXIES,
    ],
  },
]
