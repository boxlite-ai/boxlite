/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

/**
 * The per-instance PostgreSQL pool ceiling, before any cluster split.
 *
 * Two readers depend on this number agreeing: `databasePool()` in
 * `configuration.ts` divides it across the instance's workers, and the cluster
 * gate in `cluster-config.ts` clamps the worker count to it. One module for
 * both, so the unset default cannot drift between the split and the gate. A
 * malformed value reads as unset here — the primary must not refuse to boot
 * over a knob it does not own, and every process that does own it re-reads and
 * rejects the same value at configuration time.
 */
export function instancePoolBudget(env: NodeJS.ProcessEnv): number {
  const whole = (value: string | undefined, minimum: number): number | undefined => {
    const raw = value?.trim()
    if (!raw || !/^\d+$/.test(raw)) return undefined
    const parsed = Number(raw)
    return Number.isSafeInteger(parsed) && parsed >= minimum ? parsed : undefined
  }
  const max = whole(env.DB_POOL_MAX, 1)
  const min = whole(env.DB_POOL_MIN, 0) ?? 0
  return max ?? Math.max(10, min)
}
