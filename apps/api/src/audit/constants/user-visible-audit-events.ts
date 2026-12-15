/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { CONSOLE_AUDIT_EVENTS, type ConsoleAuditAction, type ConsoleAuditTarget } from '../../../../shared/audit-events'
import { AuditAction } from '../enums/audit-action.enum'
import { AuditTarget } from '../enums/audit-target.enum'

// Fails to compile when the shared list names a target or action the API does not record.
const sharedEventsAreRecorded: [ConsoleAuditTarget, ConsoleAuditAction] extends [`${AuditTarget}`, `${AuditAction}`]
  ? true
  : never = true
void sharedEventsAreRecorded

/**
 * Actions per target that `userVisible=true` returns. Other recorded actions are high-volume
 * (exec, file transfer) or platform administration (runners, regions).
 */
export const USER_VISIBLE_AUDIT_EVENTS = Object.fromEntries(
  Object.entries(CONSOLE_AUDIT_EVENTS).map(([target, { actions }]) => [target, Object.keys(actions)]),
) as Readonly<Partial<Record<AuditTarget, readonly AuditAction[]>>>
