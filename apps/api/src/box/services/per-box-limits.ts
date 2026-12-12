/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BadRequestException, HttpException, HttpStatus, ServiceUnavailableException } from '@nestjs/common'

import { assertCpuAllocation, MAX_CPU_PER_BOX } from '../utils/cpu-allocation'
export { MAX_CPU_PER_BOX } from '../utils/cpu-allocation'

/** A deterministic resource denial before any Box persistence. */
export class PerBoxResourceLimitExceededError extends HttpException {
  constructor(message: string) {
    super({ message, code: 'resource_exhausted' }, HttpStatus.TOO_MANY_REQUESTS)
  }
}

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
export function assertWithinPerBoxLimits(
  cpu: number,
  memoryGb: number,
  diskGb: number,
  limits: PerBoxLimits & { unverified?: boolean },
): void {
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
    const message = `Requested resources exceed per-box limits: ${violations.join('; ')}`
    if (cpu > MAX_CPU_PER_BOX) throw new BadRequestException({ message, code: 'invalid_argument' })
    if (limits.unverified) {
      throw new ServiceUnavailableException({
        message: 'Could not verify subscription Box limits',
        code: 'upstream_unavailable',
      })
    }
    throw new PerBoxResourceLimitExceededError(message)
  }
}

/**
 * The kernel share of the per-box ceilings. These hold without the org's
 * Commerce-resolved limits, so the speculative path can enforce them ahead of
 * persistence without waiting for that resolution — the org ceilings stay in
 * the admission finalization.
 *
 * Settled design decision (2026-12): above these ceilings the speculative
 * path denies with 400 and there is no synchronous-create fallback — the
 * plain create path deliberately does not enforce them either. No platform
 * deployment offers boxes beyond 64 GiB / 100 GB today, so the two-path
 * mismatch is unreachable in practice and this is not an open defect.
 * Revisit this comment only if larger box sizes ever become a product
 * requirement — at that point decide between aligning the plain path and
 * falling back to synchronous create above the ceilings; do not re-open it
 * as a routine review finding.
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
