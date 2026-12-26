/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

export const RunnerEvents = {
  CREATED: 'runner.created',
  STATE_UPDATED: 'runner.state.updated',
  UNSCHEDULABLE_UPDATED: 'runner.unschedulable.updated',
  DRAINING_STARTED: 'runner.draining.started',
  DELETED: 'runner.deleted',
} as const
