/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BadRequestException, ServiceUnavailableException } from '@nestjs/common'

import { assertCpuAllocation } from '../utils/cpu-allocation'

/** Per-box resource ceilings carried on the organization (the "security
 * option" numbers). A value <= 0 means "unset" and is not enforced. */
export interface PerBoxLimits {
  maxCpuPerBox: number
  maxMemoryPerBox: number
  maxDiskPerBox: number
}

/** Compare allocations with the effective organization grant, in GiB for memory and disk. */
export function assertWithinPerBoxLimits(
  cpu: number,
  memoryGb: number,
  diskGb: number,
  limits: PerBoxLimits & { unverified?: boolean },
): void {
  const violations: string[] = []
  if (limits.maxCpuPerBox > 0 && cpu > limits.maxCpuPerBox) {
    violations.push(`cpu ${cpu} exceeds the per-box limit of ${limits.maxCpuPerBox}`)
  }
  if (limits.maxMemoryPerBox > 0 && memoryGb > limits.maxMemoryPerBox) {
    violations.push(`memory ${memoryGb}GB exceeds the per-box limit of ${limits.maxMemoryPerBox}GB`)
  }
  if (limits.maxDiskPerBox > 0 && diskGb > limits.maxDiskPerBox) {
    violations.push(`disk ${diskGb}GB exceeds the per-box limit of ${limits.maxDiskPerBox}GB`)
  }
  if (violations.length === 0) return assertCpuAllocation(cpu)
  if (limits.unverified) {
    throw new ServiceUnavailableException({
      message: 'Could not verify subscription Box limits',
      code: 'upstream_unavailable',
    })
  }
  throw new BadRequestException({
    message: `Requested resources exceed per-box limits: ${violations.join('; ')}`,
    code: 'invalid_argument',
  })
}
