/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { readFileSync } from 'node:fs'

export interface CpuQuota {
  cpus: number
  source: 'cgroup-v2' | 'cgroup-v1'
}

const CGROUP_V2_CPU_MAX = '/sys/fs/cgroup/cpu.max'
const CGROUP_V2_MEMORY_MAX = '/sys/fs/cgroup/memory.max'
const CGROUP_V1_CPU_QUOTA_US = '/sys/fs/cgroup/cpu/cpu.cfs_quota_us'
const CGROUP_V1_CPU_PERIOD_US = '/sys/fs/cgroup/cpu/cpu.cfs_period_us'
const CGROUP_V1_MEMORY_LIMIT = '/sys/fs/cgroup/memory/memory.limit_in_bytes'

const MIB = 1024 * 1024
// A v1 limit written as the counter maximum, not a real byte count, is how the
// kernel says "unlimited".
const CGROUP_V1_UNLIMITED_BYTES = 2 ** 62

/** `cpu.max` is `<quota> <period>` or `max <period>`; unlimited or malformed input yields undefined. */
export function parseCgroupV2CpuMax(content: string): number | undefined {
  const [quota, period] = content.trim().split(/\s+/)
  if (!quota || quota === 'max') return undefined
  return cpusFromQuota(Number(quota), Number(period))
}

/** CFS `-1` means unlimited. */
export function parseCgroupV1CpuQuota(quotaUs: string, periodUs: string): number | undefined {
  return cpusFromQuota(Number(quotaUs.trim()), Number(periodUs.trim()))
}

function cpusFromQuota(quota: number, period: number): number | undefined {
  if (!Number.isFinite(quota) || !Number.isFinite(period) || quota <= 0 || period <= 0) return undefined
  return Math.max(1, Math.floor(quota / period))
}

/** `memory.max` is exactly one token, a byte count or `max`; anything else is unlimited. */
export function parseCgroupV2MemoryMax(content: string): number | undefined {
  const tokens = content.trim().split(/\s+/)
  if (tokens.length !== 1) return undefined
  return bytesFromRaw(tokens[0])
}

export function parseCgroupV1MemoryLimit(content: string): number | undefined {
  const bytes = bytesFromRaw(content.trim())
  if (bytes === undefined || bytes >= CGROUP_V1_UNLIMITED_BYTES) return undefined
  return bytes
}

function bytesFromRaw(raw: string): number | undefined {
  if (!/^\d+$/.test(raw)) return undefined
  const bytes = Number(raw)
  return Number.isSafeInteger(bytes) && bytes > 0 ? bytes : undefined
}

function readText(path: string): string | undefined {
  try {
    return readFileSync(path, 'utf8')
  } catch {
    return undefined
  }
}

/**
 * The CPU limit of this container's cgroup, which is what a platform like
 * Cloud Run sells as vCPU. `os.cpus()` and `os.availableParallelism()` both
 * report host-wide cores or affinity, never the cgroup quota, so they would
 * fork far more workers than the container may use. v1 paths are consulted
 * only when the v2 file is absent: on a v2 host they name nothing.
 */
export function detectCpuQuota(): CpuQuota | undefined {
  const cpuMax = readText(CGROUP_V2_CPU_MAX)
  if (cpuMax !== undefined) {
    const cpus = parseCgroupV2CpuMax(cpuMax)
    return cpus === undefined ? undefined : { cpus, source: 'cgroup-v2' }
  }
  const quotaUs = readText(CGROUP_V1_CPU_QUOTA_US)
  const periodUs = readText(CGROUP_V1_CPU_PERIOD_US)
  if (quotaUs === undefined || periodUs === undefined) return undefined
  const cpus = parseCgroupV1CpuQuota(quotaUs, periodUs)
  return cpus === undefined ? undefined : { cpus, source: 'cgroup-v1' }
}

/** The container's memory ceiling in whole MiB, or undefined when unreadable or unlimited. */
export function detectMemoryLimitMiB(): number | undefined {
  const v2 = readText(CGROUP_V2_MEMORY_MAX)
  if (v2 !== undefined) {
    const bytes = parseCgroupV2MemoryMax(v2)
    return bytes === undefined ? undefined : Math.floor(bytes / MIB)
  }
  const v1 = readText(CGROUP_V1_MEMORY_LIMIT)
  if (v1 === undefined) return undefined
  const bytes = parseCgroupV1MemoryLimit(v1)
  return bytes === undefined ? undefined : Math.floor(bytes / MIB)
}
