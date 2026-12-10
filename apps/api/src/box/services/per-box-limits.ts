/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BadRequestException } from '@nestjs/common'

import { assertCpuAllocation, MAX_CPU_PER_BOX } from '../utils/cpu-allocation'
export { MAX_CPU_PER_BOX } from '../utils/cpu-allocation'

/** A deterministic resource denial before any Box persistence. */
export class PerBoxResourceLimitExceededError extends BadRequestException {}

/** Per-box resource ceilings carried on the organization (the "security
 * option" numbers). A value <= 0 means "unset" and is not enforced. */
export interface PerBoxLimits {
  maxCpuPerBox: number
  maxMemoryPerBox: number
  maxDiskPerBox: number
}

/**
 * Reject a box create whose requested cpu / memory / disk exceeds the org's
 * per-box limits, instead of silently storing out-of-range values. Without
 * this, the API accepted absurd inputs (e.g. cpu=999, memory past 4 GiB) and
 * persisted them, which then poisoned every list_info round-trip for the
 * whole org. Memory and disk are compared in GB (the CreateBoxDto unit).
 */
export function assertWithinPerBoxLimits(cpu: number, memoryGb: number, diskGb: number, limits: PerBoxLimits): void {
  const violations: string[] = []
  if (cpu > MAX_CPU_PER_BOX) {
    violations.push(`cpu ${cpu} exceeds the guest kernel limit of ${MAX_CPU_PER_BOX}`)
  } else if (limits.maxCpuPerBox > 0 && cpu > limits.maxCpuPerBox) {
    violations.push(`cpu ${cpu} exceeds the per-box limit of ${limits.maxCpuPerBox}`)
  }
  if (limits.maxMemoryPerBox > 0 && memoryGb > limits.maxMemoryPerBox) {
    violations.push(`memory ${memoryGb}GB exceeds the per-box limit of ${limits.maxMemoryPerBox}GB`)
  }
  if (limits.maxDiskPerBox > 0 && diskGb > limits.maxDiskPerBox) {
    violations.push(`disk ${diskGb}GB exceeds the per-box limit of ${limits.maxDiskPerBox}GB`)
  }
  if (violations.length === 0) assertCpuAllocation(cpu)
  if (violations.length > 0) {
    throw new PerBoxResourceLimitExceededError(`Requested resources exceed per-box limits: ${violations.join('; ')}`)
  }
}

/**
 * The kernel share of the per-box ceilings. These hold without the org's
 * Commerce-resolved limits, so the speculative path can enforce them ahead of
 * persistence without waiting for that resolution — the org ceilings stay in
 * the admission finalization.
 *
 * These numbers are guardrails for the speculative path, not a platform
 * contract: the plain create path does not enforce them, and aligning the two
 * paths first needs the real platform ceilings confirmed (host memory, disk
 * provisioning limits). Until then a create that passes the speculative guard
 * can still land through the plain path with values these constants refuse.
 */
export const MAX_MEMORY_PER_BOX_GB = 64
export const MAX_DISK_PER_BOX_GB = 100

export function assertWithinKernelLimits(cpu: number, memoryGb: number, diskGb: number): void {
  const violations: string[] = []
  if (cpu > MAX_CPU_PER_BOX) {
    violations.push(`cpu ${cpu} exceeds the guest kernel limit of ${MAX_CPU_PER_BOX}`)
  }
  if (memoryGb > MAX_MEMORY_PER_BOX_GB) {
    violations.push(`memory ${memoryGb}GB exceeds the platform limit of ${MAX_MEMORY_PER_BOX_GB}GB`)
  }
  if (diskGb > MAX_DISK_PER_BOX_GB) {
    violations.push(`disk ${diskGb}GB exceeds the platform limit of ${MAX_DISK_PER_BOX_GB}GB`)
  }
  if (violations.length > 0) {
    throw new PerBoxResourceLimitExceededError(`Requested resources exceed per-box limits: ${violations.join('; ')}`)
  }
  assertCpuAllocation(cpu)
}
