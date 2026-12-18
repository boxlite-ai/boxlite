/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

export interface OrganizationTag {
  organizationId: string
  tag: string
  tagInfo: Record<string, unknown>
  visibleToUser: true
}
