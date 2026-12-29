/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { assertWithinPerBoxLimits } from './per-box-limits'

const limits = { maxCpuPerBox: 4, maxMemoryPerBox: 8, maxDiskPerBox: 20 }

describe('assertWithinPerBoxLimits', () => {
  it('allows a request within the per-box limits', () => {
    expect(() => assertWithinPerBoxLimits(4, 8, 20, limits)).not.toThrow()
    expect(() => assertWithinPerBoxLimits(1, 1, 10, limits)).not.toThrow()
  })

  it.each([
    [8, 8, 20, /cpu 8 exceeds the per-box limit of 4/],
    [4, 8_192_000_000, 20, /memory .*limit of 8GB/],
    [4, 8, 9999, /disk .*limit of 20GB/],
  ] as const)('identifies the exceeded limit for %s CPUs, %s GB memory, %s GB disk', (cpu, memory, disk, reason) => {
    expect(() => assertWithinPerBoxLimits(cpu, memory, disk, limits)).toThrow(
      expect.objectContaining({ status: 400, message: expect.stringMatching(reason) }),
    )
  })

  it('reports every violated dimension in one message', () => {
    expect(() => assertWithinPerBoxLimits(999, 999, 999, limits)).toThrow(/cpu .*memory .*disk/s)
  })

  it('treats a non-positive limit as unset (not enforced)', () => {
    const unset = { maxCpuPerBox: 0, maxMemoryPerBox: 0, maxDiskPerBox: 0 }
    expect(() => assertWithinPerBoxLimits(32, 999, 999, unset)).not.toThrow()
  })

  it('reports an unverifiable subscription when growth needs a larger grant', () => {
    expect(() => assertWithinPerBoxLimits(32, 8, 20, { ...limits, unverified: true })).toThrow(
      expect.objectContaining({ status: 503 }),
    )
  })
})
