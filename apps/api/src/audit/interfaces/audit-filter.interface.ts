/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

export interface AuditLogFilter {
  from?: Date
  to?: Date
  /** Only events listed in `USER_VISIBLE_AUDIT_EVENTS`. */
  userVisible?: boolean
  targetType?: string
  targetId?: string
  action?: string
}
