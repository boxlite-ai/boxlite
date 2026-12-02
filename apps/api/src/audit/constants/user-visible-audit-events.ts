/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { AuditAction } from '../enums/audit-action.enum'
import { AuditTarget } from '../enums/audit-target.enum'

/**
 * Events an organization's members see in the console Audit Logs. Other recorded actions are
 * high-volume (exec, file transfer) or platform administration (runners, regions).
 */
export const USER_VISIBLE_AUDIT_EVENTS: Readonly<Partial<Record<AuditTarget, readonly AuditAction[]>>> = {
  [AuditTarget.BOX]: [AuditAction.CREATE, AuditAction.START, AuditAction.STOP, AuditAction.DELETE],
  [AuditTarget.API_KEY]: [AuditAction.CREATE, AuditAction.DELETE],
  [AuditTarget.VOLUME]: [AuditAction.CREATE, AuditAction.DELETE],
  [AuditTarget.ORGANIZATION_INVITATION]: [AuditAction.CREATE, AuditAction.DELETE],
  [AuditTarget.ORGANIZATION_USER]: [AuditAction.DELETE, AuditAction.UPDATE_ACCESS],
}
