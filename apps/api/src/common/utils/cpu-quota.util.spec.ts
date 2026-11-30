/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-License: AGPL-3.0
 */

import { readFileSync } from 'node:fs'
import { detectCpuQuota, parseCgroupV1CpuQuota, parseCgroupV2CpuMax } from './cpu-quota.util'

jest.mock('node:fs', () => ({ readFileSync: jest.fn() }))

describe('cgroup CPU quota', () => {
  const files: Record<string, string> = {}

  beforeEach(() => {
    for (const key of Object.keys(files)) delete files[key]
    jest.mocked(readFileSync).mockReset()
    jest.mocked(readFileSync).mockImplementation(((path: string) => {
      const content = files[path]
      if (content === undefined) throw new Error(`ENOENT: ${path}`)
      return content
    }) as typeof readFileSync)
  })

  describe('parseCgroupV2CpuMax', () => {
    it('derives whole CPUs from quota and period', () => {
      expect(parseCgroupV2CpuMax('200000 100000\n')).toBe(2)
      expect(parseCgroupV2CpuMax('400000 100000')).toBe(4)
    })

    it('rounds fractional quotas and clamps below one to one', () => {
      expect(parseCgroupV2CpuMax('150000 100000')).toBe(2)
      expect(parseCgroupV2CpuMax('50000 100000')).toBe(1)
    })

    it('treats max, empty and malformed input as unlimited', () => {
      expect(parseCgroupV2CpuMax('max 100000')).toBeUndefined()
      expect(parseCgroupV2CpuMax('')).toBeUndefined()
      expect(parseCgroupV2CpuMax('200000')).toBeUndefined()
      expect(parseCgroupV2CpuMax('abc 100000')).toBeUndefined()
      expect(parseCgroupV2CpuMax('200000 0')).toBeUndefined()
    })
  })

  describe('parseCgroupV1CpuQuota', () => {
    it('derives whole CPUs from CFS quota and period', () => {
      expect(parseCgroupV1CpuQuota('200000', '100000')).toBe(2)
      expect(parseCgroupV1CpuQuota(' 300000 ', ' 100000 ')).toBe(3)
    })

    it('treats -1, zero, and malformed input as unlimited', () => {
      expect(parseCgroupV1CpuQuota('-1', '100000')).toBeUndefined()
      expect(parseCgroupV1CpuQuota('0', '100000')).toBeUndefined()
      expect(parseCgroupV1CpuQuota('abc', '100000')).toBeUndefined()
      expect(parseCgroupV1CpuQuota('200000', 'abc')).toBeUndefined()
      expect(parseCgroupV1CpuQuota('200000', '0')).toBeUndefined()
    })
  })

  describe('detectCpuQuota', () => {
    it('reads the cgroup v2 limit', () => {
      files['/sys/fs/cgroup/cpu.max'] = '400000 100000\n'
      expect(detectCpuQuota()).toEqual({ cpus: 4, source: 'cgroup-v2' })
      expect(readFileSync).toHaveBeenCalledTimes(1)
    })

    it('does not fall back to v1 when v2 is mounted but unlimited', () => {
      files['/sys/fs/cgroup/cpu.max'] = 'max 100000'
      files['/sys/fs/cgroup/cpu/cpu.cfs_quota_us'] = '200000'
      files['/sys/fs/cgroup/cpu/cpu.cfs_period_us'] = '100000'
      expect(detectCpuQuota()).toBeUndefined()
    })

    it('reads the cgroup v1 limit only when v2 is absent', () => {
      files['/sys/fs/cgroup/cpu/cpu.cfs_quota_us'] = '300000'
      files['/sys/fs/cgroup/cpu/cpu.cfs_period_us'] = '100000'
      expect(detectCpuQuota()).toEqual({ cpus: 3, source: 'cgroup-v1' })
    })

    it('returns undefined when no cgroup files exist', () => {
      expect(detectCpuQuota()).toBeUndefined()
    })
  })
})
