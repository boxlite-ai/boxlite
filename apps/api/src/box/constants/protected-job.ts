/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { ManagedCommand, ManagedSnapshot } from '../runner-adapter/protected-outbound'
import type { ProtectedBootKey } from '../runner-adapter/protected-runner'

// The existing Job type column is varchar. Keep this internal protocol out of
// the public JobType enum and require a versioned Runner endpoint to consume it.
export const PROTECTED_JOB_TYPE = 'PROTECTED_OUTBOUND_V1' as const

export const PROTECTED_JOB_LIMIT = 10
export const STATE_CHANGE_JOB_OWNER = 'boxlite-state-change-owner'

type ManagedJobCommand =
  | Exclude<ManagedCommand, { operation: 'apply' }>
  | Pick<Extract<ManagedCommand, { operation: 'apply' }>, 'operation' | 'attempt_id'>

export type ProtectedJobCommand =
  | {
      operation: 'prepare' | 'start'
      key: ProtectedBootKey
      body: string
      nonce: string
      continuation?: { id: string; body: string; nonce: string }
    }
  | { operation: 'receipt' | 'retire'; key: ProtectedBootKey }
  | {
      operation: 'release-gate' | 'seal-gate'
      key: ProtectedBootKey
      epoch: string
      generation: string
      outbound?: ManagedSnapshot
    }
  | { operation: 'managed-route'; epoch: string; command: ManagedJobCommand; claim?: string }
  | { operation: 'readiness'; challenge: string }
