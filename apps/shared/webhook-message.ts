/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

/** Read-only summary for the Dashboard's active callback. */
export interface WebhookMessage {
  id: string
  eventType: string
  timestamp: string
  status: 'success' | 'pending' | 'sending' | 'failed' | 'canceled' | 'unknown'
  resourceId?: string
  oldState?: string
  newState?: string
}
