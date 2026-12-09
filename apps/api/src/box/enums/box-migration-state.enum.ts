/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

export enum BoxMigrationState {
  PENDING_EXPORT = 'pending_export',
  PENDING_IMPORT = 'pending_import',
  PENDING_DISCARD_EXPORTED = 'pending_discard_exported',
  PENDING_ROLLBACK = 'pending_rollback',
  COMPLETED = 'completed',
}
