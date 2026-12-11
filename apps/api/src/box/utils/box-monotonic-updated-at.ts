/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

/**
 * Per-row strictly-increasing `updatedAt` for committed Box writes.
 *
 * Exec-admission snapshots order themselves by `updatedAt`, so every writer
 * must observe one clock: PostgreSQL. `clock_timestamp()` alone is not
 * monotonic across concurrent transactions, so the floor bumps the previous
 * row value by one millisecond — each later write to a Box carries a strictly
 * larger timestamp than the write before it, no matter which pod submitted it
 * or what its local clock says. Pair with `RETURNING "updatedAt"` and feed the
 * returned value into the exec-snapshot write-through; the snapshot guard then
 * rejects strictly older projections in every direction.
 */
export const BOX_MONOTONIC_UPDATED_AT_SQL =
  `GREATEST(clock_timestamp(), "updatedAt" + interval '1 millisecond')`

/**
 * The exec-admission projection columns (property names) to RETURN from
 * committed Box writes, so a write-through always carries the row as of its
 * own statement — including changes a concurrent optimistic update committed
 * between the pre-read and this write.
 *
 * `creationAdmission` rides along with the rest so the stored snapshot states
 * the commercial admission of the exact write that produced it: a pending or
 * rejected row that started through the legacy path can then never serve exec
 * from a stale admitted snapshot, and the read side can reject the snapshot
 * without re-reading the row.
 */
export const EXEC_SNAPSHOT_PROJECTION: string[] = [
  'id',
  'organizationId',
  'name',
  'runnerId',
  'state',
  'desiredState',
  'pending',
  'autoResume',
  'autoStop',
  'creationAdmission',
  'updatedAt',
]
