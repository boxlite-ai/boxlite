// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

/**
 * Audit events shown in the console, keyed by target type and action. The API returns only
 * these for `userVisible=true`; the console labels targets and actions from the same entries.
 */
export const CONSOLE_AUDIT_EVENTS = {
  box: { label: 'Box', actions: { create: 'Created', start: 'Started', stop: 'Stopped', delete: 'Deleted' } },
  api_key: { label: 'API key', actions: { create: 'Created', delete: 'Deleted' } },
  volume: { label: 'Volume', actions: { create: 'Created', delete: 'Deleted' } },
  organization_invitation: { label: 'Invitation', actions: { create: 'Invited', delete: 'Revoked' } },
  organization_user: { label: 'Member', actions: { delete: 'Removed', update_access: 'Changed role' } },
} as const

export type ConsoleAuditTarget = keyof typeof CONSOLE_AUDIT_EVENTS
export type ConsoleAuditAction = {
  [Target in ConsoleAuditTarget]: keyof (typeof CONSOLE_AUDIT_EVENTS)[Target]['actions']
}[ConsoleAuditTarget]
