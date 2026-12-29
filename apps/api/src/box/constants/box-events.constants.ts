/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

export const BoxEvents = {
  ARCHIVED: 'box.archived',
  STATE_UPDATED: 'box.state.updated',
  DESIRED_STATE_UPDATED: 'box.desired-state.updated',
  CREATED: 'box.created',
  ADMITTED: 'box.admitted',
  STARTED: 'box.started',
  STOPPED: 'box.stopped',
  MIGRATION_OPENED: 'box.migration.opened',
  DESTROYED: 'box.destroyed',
  INBOUND_MODE_UPDATED: 'box.inbound-mode.updated',
  ORGANIZATION_UPDATED: 'box.organization.updated',
  RESOURCES_UPDATED: 'box.resources.updated',
} as const
