/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

export const BOX_WARM_POOL_UNASSIGNED_ORGANIZATION = '00000000-0000-0000-0000-000000000000'

/**
 * The error reason the start-wait loop stamps on a box whose create exceeded
 * its timeout. Shared with the delayed-completion cold path so the stamp and
 * the rescue cannot drift apart.
 */
export const BOX_CREATE_TIMEOUT_ERROR_REASON = 'Timeout while creating box'

export const DEFAULT_STALE_TIMEOUT_MINUTES = 10
export const STALE_JOB_ERROR_REASON = `Job timed out - no update received for ${DEFAULT_STALE_TIMEOUT_MINUTES} minutes`
