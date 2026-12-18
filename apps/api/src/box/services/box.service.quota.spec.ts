/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BadRequestException } from '@nestjs/common'
import { assertWithinKernelLimits, assertWithinPerBoxLimits } from './per-box-limits'

const limits = { maxCpuPerBox: 4, maxMemoryPerBox: 8, maxDiskPerBox: 20 }

describe('assertWithinPerBoxLimits', () => {
  it('allows a request within the per-box limits', () => {
    expect(() => assertWithinPerBoxLimits(4, 8, 20, limits)).not.toThrow()
    expect(() => assertWithinPerBoxLimits(1, 1, 10, limits)).not.toThrow()
  })

  it.each([
    [999, 8, 20, /cpu 999 .*limit of 16/],
    [8, 8, 20, /cpu 8 exceeds the per-box limit of 4/],
    [4, 8_192_000_000, 20, /memory .*limit of 8GB/],
    [4, 8, 9999, /disk .*limit of 20GiB/],
  ] as const)('identifies the exceeded limit for %s CPUs, %s GB memory, %s GiB disk', (cpu, memory, disk, reason) => {
    expect(() => assertWithinPerBoxLimits(cpu, memory, disk, limits)).toThrow(
      expect.objectContaining({ status: 400, message: expect.stringMatching(reason) }),
    )
  })

  it('reports every violated dimension in one message', () => {
    expect(() => assertWithinPerBoxLimits(999, 999, 999, limits)).toThrow(/cpu .*memory .*disk/s)
  })

  it('treats a non-positive limit as unset (not enforced)', () => {
    const unset = { maxCpuPerBox: 0, maxMemoryPerBox: 0, maxDiskPerBox: 0 }
    expect(() => assertWithinPerBoxLimits(16, 999, 999, unset)).not.toThrow()
  })

  it('rejects cpu above the guest kernel limit even when the org limit allows it', () => {
    const generous = { maxCpuPerBox: 64, maxMemoryPerBox: 0, maxDiskPerBox: 0 }
    const unset = { maxCpuPerBox: 0, maxMemoryPerBox: 0, maxDiskPerBox: 0 }
    expect(() => assertWithinPerBoxLimits(16, 1, 1, generous)).not.toThrow()
    expect(() => assertWithinPerBoxLimits(17, 1, 1, generous)).toThrow(/cpu 17 .*limit of 16/)
    expect(() => assertWithinPerBoxLimits(24, 1, 1, unset)).toThrow(BadRequestException)
  })
})

it('reports the platform disk limit in GiB', () => {
  expect(() => assertWithinKernelLimits(1, 1, 100)).not.toThrow()
  expect(() => assertWithinKernelLimits(1, 1, 101)).toThrow(/disk 101GiB exceeds the platform limit of 100GiB/)
})
