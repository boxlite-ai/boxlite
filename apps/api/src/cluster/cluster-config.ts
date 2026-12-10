/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import cluster from 'node:cluster'
import { instancePoolBudget } from '../config/pool-budget'
import { detectCpuQuota, detectMemoryLimitMiB } from './cgroup-limits.util'

/**
 * Lifecycle constants are code, not configuration: each one derives from a
 * platform constant — the liveness probe cadence, the SIGKILL window, the
 * startup window — so there is no per-environment range they could sensibly
 * vary over. Changing one means changing the default in a release.
 */

/** Workers report liveness over IPC on this cadence. */
export const HEARTBEAT_INTERVAL_MS = 5_000
/** Aligned with the platform's liveness budget of three 10 s probes. */
export const HEARTBEAT_TIMEOUT_MS = 30_000
/** How long a released worker may take to report ready. */
export const READY_TIMEOUT_MS = 120_000
/** How long the migration init child may run. */
export const INIT_TIMEOUT_MS = 120_000
/** Must stay below the platform's 10 s SIGKILL after SIGTERM. */
export const SHUTDOWN_GRACE_MS = 8_000
/** What each worker gets to drain: the grace minus the primary's share. */
export const WORKER_DRAIN_MS = SHUTDOWN_GRACE_MS - 2_000

/*
 * The memory arithmetic, in MiB. A worker may keep the instance only if the
 * instance's usable memory covers a minimal heap (512), the rest of V8 (192),
 * everything outside the heap (384, a conservative estimate) and rounding
 * slack (64). The heap cap hands each worker what remains of its share after
 * the primary's 128 and the same overheads, floored to a 64 MiB multiple.
 */
const MEMORY_SAFETY_FACTOR = 0.9
const PRIMARY_RESERVED_MIB = 128
const PER_WORKER_MINIMUM_MIB = 1152
const V8_OVERHEAD_MIB = 192
const NON_HEAP_MIB = 384
const HEAP_ROUNDING_SLACK_MIB = 64
const HEAP_ALIGN_MIB = 64

export type ClusterMode = 'single' | 'cluster'

export interface ClusterConfig {
  mode: ClusterMode
  /** Workers to fork; always 1 in single mode. */
  workers: number
  /** The CPU quota the derivation started from, when it was read. */
  cpus?: number
  cpuSource?: 'cgroup-v2' | 'cgroup-v1' | 'explicit'
  memMiB?: number
  /** Per-worker V8 heap cap passed via `--max-old-space-size`; absent means uncapped. */
  heapMb?: number
  /** Whether this deployment runs schema migrations once, in an init child. */
  migrate: boolean
  heartbeatIntervalMs: number
  heartbeatTimeoutMs: number
  readyTimeoutMs: number
  initTimeoutMs: number
  shutdownGraceMs: number
  workerDrainMs: number
  /** Conditions that changed the answer, reported once by the entry process. */
  warnings: string[]
}

/** True inside a process the primary forked; a stray `WORKER_INDEX` in a shell export does not make one. */
export const isClusterWorker = (): boolean => cluster.isWorker && process.env.WORKER_INDEX !== undefined

/**
 * Rounds down to a multiple of 64. Heap caps land on allocation-friendly
 * boundaries, and a fractional result would otherwise advertise precision the
 * formula does not have.
 */
export function floorTo64MiB(value: number): number {
  return Math.floor(value / HEAP_ALIGN_MIB) * HEAP_ALIGN_MIB
}

/** The per-worker heap cap for an instance of `memMiB` running `workers` workers. */
export function heapCapMiB(memMiB: number, workers: number): number | undefined {
  const share = (MEMORY_SAFETY_FACTOR * memMiB - PRIMARY_RESERVED_MIB) / workers
  const cap = floorTo64MiB(share - V8_OVERHEAD_MIB - NON_HEAP_MIB - HEAP_ROUNDING_SLACK_MIB)
  // The memory gate keeps every automatic deployment above a 512 MiB cap, but a
  // debug override over a tiny instance can compute a negative one. Node
  // refuses a negative `--max-old-space-size`, so the cap is withheld instead.
  return cap > 0 ? cap : undefined
}

/** How many workers the instance's memory alone can hold, at least one. */
export function memoryGateWorkers(memMiB: number): number {
  return Math.max(1, Math.floor((MEMORY_SAFETY_FACTOR * memMiB - PRIMARY_RESERVED_MIB) / PER_WORKER_MINIMUM_MIB))
}

/**
 * `API_CLUSTER_WORKERS`: unset (or `auto`) derives the count from the
 * container; `0` and `1` both mean a single process; an integer ≥ 2 is a
 * debugging override that forks exactly that many workers; anything else is
 * reported as a warning and runs single.
 */
export function resolveClusterConfig(env: NodeJS.ProcessEnv): ClusterConfig {
  const base = {
    migrate: env.RUN_MIGRATIONS === 'true' || env.NODE_ENV !== 'production',
    heartbeatIntervalMs: HEARTBEAT_INTERVAL_MS,
    heartbeatTimeoutMs: HEARTBEAT_TIMEOUT_MS,
    readyTimeoutMs: READY_TIMEOUT_MS,
    initTimeoutMs: INIT_TIMEOUT_MS,
    shutdownGraceMs: SHUTDOWN_GRACE_MS,
    workerDrainMs: WORKER_DRAIN_MS,
  }
  // Residual worker env (a stale shell export) must not silently reshape a
  // single process — the pool would shrink to 1/N and migrations would look
  // skipped. Surface it once instead of trusting it.
  const residualWorkerEnv =
    !cluster.isWorker && (env.WORKER_INDEX !== undefined || env.WORKER_COUNT !== undefined)
  const single = (warnings: string[], extra: Partial<ClusterConfig> = {}): ClusterConfig => ({
    ...base,
    mode: 'single',
    workers: 1,
    warnings: residualWorkerEnv
      ? ['WORKER_INDEX/WORKER_COUNT are set but this process was not forked by the primary; ignoring them', ...warnings]
      : warnings,
    ...extra,
  })

  const raw = env.API_CLUSTER_WORKERS?.trim()
  if (raw !== undefined && raw !== '' && raw !== 'auto') {
    if (!/^\d+$/.test(raw)) {
      return single([`API_CLUSTER_WORKERS=${raw} is not a whole number; running a single process`])
    }
    const requested = Number(raw)
    if (requested <= 1) return single([])
    return clusterFrom({
      workers: requested,
      cpus: undefined,
      cpuSource: 'explicit',
      memMiB: detectMemoryLimitMiB(),
      base,
    })
  }

  const quota = detectCpuQuota()
  if (!quota) {
    return single(['no cgroup CPU quota readable; running a single process'])
  }
  const warnings: string[] = []
  let workers = quota.cpus
  const memMiB = detectMemoryLimitMiB()
  if (memMiB !== undefined) {
    const allowed = memoryGateWorkers(memMiB)
    if (allowed < workers) {
      warnings.push(`cpu=${workers} but memory ${memMiB}MiB allows ${allowed} worker(s); clamping`)
      workers = allowed
    }
  }
  const budget = instancePoolBudget(env)
  if (budget < workers) {
    warnings.push(`cpu=${workers} but the DB pool budget of ${budget} connections allows ${budget} worker(s); clamping`)
    workers = budget
  }
  if (workers <= 1) {
    return single(warnings, { cpus: quota.cpus, cpuSource: quota.source, memMiB })
  }
  const config = clusterFrom({ workers, cpus: quota.cpus, cpuSource: quota.source, memMiB, base })
  return { ...config, warnings: [...warnings, ...config.warnings] }
}

function clusterFrom({
  workers,
  cpus,
  cpuSource,
  memMiB,
  base,
}: {
  workers: number
  cpus: number | undefined
  cpuSource: ClusterConfig['cpuSource']
  memMiB: number | undefined
  base: Omit<ClusterConfig, 'mode' | 'workers' | 'cpus' | 'cpuSource' | 'memMiB' | 'heapMb' | 'warnings'>
}): ClusterConfig {
  const warnings: string[] = []
  let heapMb: number | undefined
  if (memMiB !== undefined) {
    heapMb = heapCapMiB(memMiB, workers)
    if (heapMb === undefined) {
      warnings.push(`memory ${memMiB}MiB is too small for ${workers} worker(s); starting without a heap cap`)
    }
  } else {
    warnings.push('no cgroup memory limit readable; workers start without a heap cap')
  }
  return { ...base, mode: 'cluster', workers, cpus, cpuSource, memMiB, heapMb, warnings }
}
