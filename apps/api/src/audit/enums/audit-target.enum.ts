/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

export enum AuditTarget {
  SECRET = 'secret',
  API_KEY = 'api_key',
  ORGANIZATION = 'organization',
  ORGANIZATION_INVITATION = 'organization_invitation',
  ORGANIZATION_ROLE = 'organization_role',
  ORGANIZATION_USER = 'organization_user',
  RUNNER = 'runner',
  BOX = 'box',
  USER = 'user',
  VOLUME = 'volume',
  REGION = 'region',
  IMAGE = 'image',
  DOMAIN = 'domain',
  REGISTRY_CREDENTIAL = 'registry_credential',
  AGENT_ACCOUNT = 'agent_account',
  OUTBOUND_PROXY = 'outbound_proxy',
}
