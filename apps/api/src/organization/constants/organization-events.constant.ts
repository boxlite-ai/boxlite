/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

export const OrganizationEvents = {
  INVITATION_CREATED: 'invitation.created',
  /** Sent first, inside the same transaction. A listener that throws keeps the person out. */
  MEMBER_JOINING: 'organization.member.joining',
  INVITATION_ACCEPTED: 'invitation.accepted',
  INVITATION_DECLINED: 'invitation.declined',
  INVITATION_CANCELLED: 'invitation.cancelled',
  CREATED: 'organization.created',
  /** Sent after the creator change commits and the cached creator is cleared. */
  CREATOR_CHANGED: 'organization.creator.changed',
  SUSPENDED_BOX_STOPPED: 'organization.suspended-box-stopped',
  PERMISSIONS_UNASSIGNED: 'permissions.unassigned',
  USER_REMOVED: 'organization.user.removed',
} as const
