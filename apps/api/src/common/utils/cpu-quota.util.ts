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
const CGROUP_V1_CFS_QUOTA_US = '/sys/fs/cgroup/cpu/cpu.cfs_quota_us'
const CGROUP_V1_CFS_PERIOD_US = '/sys/fs/cgroup/cpu/cpu.cfs_period_us'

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
  return Math.max(1, Math.round(quota / period))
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
 * fork far more workers than the container may use.
 */
export function detectCpuQuota(): CpuQuota | undefined {
  const cpuMax = readText(CGROUP_V2_CPU_MAX)
  if (cpuMax !== undefined) {
    const cpus = parseCgroupV2CpuMax(cpuMax)
    return cpus === undefined ? undefined : { cpus, source: 'cgroup-v2' }
  }
  const quotaUs = readText(CGROUP_V1_CFS_QUOTA_US)
  const periodUs = readText(CGROUP_V1_CFS_PERIOD_US)
  if (quotaUs === undefined || periodUs === undefined) return undefined
  const cpus = parseCgroupV1CpuQuota(quotaUs, periodUs)
  return cpus === undefined ? undefined : { cpus, source: 'cgroup-v1' }
}
