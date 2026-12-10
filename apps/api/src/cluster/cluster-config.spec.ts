/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { readFileSync } from 'node:fs'
import { floorTo64MiB, heapCapMiB, memoryGateWorkers, resolveClusterConfig } from './cluster-config'

jest.mock('node:fs', () => ({ readFileSync: jest.fn() }))

describe('cluster configuration', () => {
  const files: Record<string, string> = {}
  const envNames = ['API_CLUSTER_WORKERS', 'DB_POOL_MAX', 'DB_POOL_MIN', 'RUN_MIGRATIONS', 'NODE_ENV'] as const
  const originalEnv = Object.fromEntries(envNames.map((name) => [name, process.env[name]]))

  const readFileSyncMock = () => jest.mocked(readFileSync)

  beforeEach(() => {
    for (const key of Object.keys(files)) delete files[key]
    for (const name of envNames) delete process.env[name]
    readFileSyncMock().mockReset()
    readFileSyncMock().mockImplementation(((path: string) => {
      const content = files[path]
      if (content === undefined) throw new Error(`ENOENT: ${path}`)
      return content
    }) as typeof readFileSync)
  })

  afterEach(() => {
    for (const name of envNames) {
      if (originalEnv[name] === undefined) delete process.env[name]
      else process.env[name] = originalEnv[name]
    }
    jest.resetModules()
  })

  /** A production-like environment: migrations off, so `migrate` stays out of every assertion. */
  const config = (env: Record<string, string> = {}, files_: Record<string, string> = {}) => {
    Object.assign(files, files_)
    process.env.NODE_ENV = 'production'
    for (const [name, value] of Object.entries(env)) process.env[name] = value
    return resolveClusterConfig(process.env)
  }

  const cpu = (n: number): string => `${n * 100000} 100000`

  describe('worker count derivation', () => {
    it.each([
      [1, 1],
      [2, 2],
      [4, 4],
      [8, 8],
    ])('derives one worker per CPU: %d cores fork %d workers', (cores, expected) => {
      const config_ = config({ DB_POOL_MAX: '25' }, { '/sys/fs/cgroup/cpu.max': cpu(cores) })
      expect(config_.mode).toBe(expected === 1 ? 'single' : 'cluster')
      expect(config_.workers).toBe(expected)
      expect(config_.cpus).toBe(cores)
      expect(config_.cpuSource).toBe('cgroup-v2')
    })

    it('clamps fractional quotas down to their floor', () => {
      expect(config({}, { '/sys/fs/cgroup/cpu.max': '150000 100000' }).workers).toBe(1)
      expect(config({ DB_POOL_MAX: '25' }, { '/sys/fs/cgroup/cpu.max': '250000 100000' }).workers).toBe(2)
    })

    it('runs a single process with a warning when the CPU quota is unreadable', () => {
      const config_ = config()
      expect(config_.mode).toBe('single')
      expect(config_.workers).toBe(1)
      expect(config_.warnings).toEqual(['no cgroup CPU quota readable; running a single process'])
    })

    it('clamps to the memory gate exactly at its 2703 MiB boundary', () => {
      const below = config(
        { DB_POOL_MAX: '25' },
        { '/sys/fs/cgroup/cpu.max': cpu(2), '/sys/fs/cgroup/memory.max': '2833258496' },
      )
      expect(below.mode).toBe('single')
      expect(below.workers).toBe(1)
      expect(below.warnings).toEqual(['cpu=2 but memory 2702MiB allows 1 worker(s); clamping'])

      const above = config(
        { DB_POOL_MAX: '25' },
        { '/sys/fs/cgroup/cpu.max': cpu(2), '/sys/fs/cgroup/memory.max': '2834395136' },
      )
      expect(above.mode).toBe('cluster')
      expect(above.workers).toBe(2)
    })

    it('clamps to the pool budget and says so', () => {
      const config_ = config(
        { DB_POOL_MAX: '3' },
        { '/sys/fs/cgroup/cpu.max': cpu(4), '/sys/fs/cgroup/memory.max': String(16384 * 1048576) },
      )
      expect(config_.workers).toBe(3)
      expect(config_.warnings).toEqual(['cpu=4 but the DB pool budget of 3 connections allows 3 worker(s); clamping'])
    })

    it('splits the pool budget by the same default the pool itself uses', () => {
      // No DB_POOL_MAX: the budget is the pool's own unset default of 10, so
      // the unset default clamps cores the memory gate alone would allow.
      expect(
        config({}, { '/sys/fs/cgroup/cpu.max': cpu(4), '/sys/fs/cgroup/memory.max': String(16384 * 1048576) }).workers,
      ).toBe(4)
      // Sixteen cores outrun the unset default budget and clamp to it: ten.
      expect(
        config(
          {},
          { '/sys/fs/cgroup/cpu.max': cpu(16), '/sys/fs/cgroup/memory.max': String(16384 * 1048576) },
        ).workers,
      ).toBe(10)
      expect(
        config(
          { DB_POOL_MIN: '30' },
          { '/sys/fs/cgroup/cpu.max': cpu(4), '/sys/fs/cgroup/memory.max': String(16384 * 1048576) },
        ).workers,
      ).toBe(4)
    })
  })

  describe('API_CLUSTER_WORKERS', () => {
    it.each(['0', '1'])('keeps a single process for the explicit %s and never probes', (value) => {
      const config_ = config({ API_CLUSTER_WORKERS: value })
      expect(config_.mode).toBe('single')
      expect(config_.workers).toBe(1)
      expect(readFileSyncMock()).not.toHaveBeenCalled()
    })

    it('forks exactly the explicit count without probing or clamping', () => {
      const config_ = config({ API_CLUSTER_WORKERS: '3' })
      expect(config_.mode).toBe('cluster')
      expect(config_.workers).toBe(3)
      expect(config_.cpuSource).toBe('explicit')
      // The override never asks the CPU quota: it consults the memory limit
      // only, and falls back from v2 to v1.
      expect(readFileSyncMock().mock.calls.map(([path]) => path)).toEqual([
        '/sys/fs/cgroup/memory.max',
        '/sys/fs/cgroup/memory/memory.limit_in_bytes',
      ])
    })

    it('still hands the override a heap cap when memory is readable', () => {
      const config_ = config({ API_CLUSTER_WORKERS: '2' }, { '/sys/fs/cgroup/memory.max': String(4096 * 1048576) })
      expect(config_.heapMb).toBe(1088)
    })

    it('warns and runs single on a malformed value', () => {
      const config_ = config({ API_CLUSTER_WORKERS: '2.5' })
      expect(config_.mode).toBe('single')
      expect(config_.warnings).toEqual(['API_CLUSTER_WORKERS=2.5 is not a whole number; running a single process'])
    })

    it.each([undefined, '', ' ', 'auto'])('treats %p as the automatic derivation', (value) => {
      const env = value === undefined ? {} : { API_CLUSTER_WORKERS: value }
      expect(
        config(env, { '/sys/fs/cgroup/cpu.max': cpu(2), '/sys/fs/cgroup/memory.max': String(4096 * 1048576) }).workers,
      ).toBe(2)
    })
  })

  describe('heap cap formula', () => {
    it.each([
      [4096, 2, 1088],
      [8192, 4, 1152],
      [16384, 8, 1152],
      [2703, 2, 512],
    ])('caps the heap at %d MiB of memory for %d workers -> %d MiB', (memMiB, workers, expected) => {
      expect(heapCapMiB(memMiB, workers)).toBe(expected)
    })

    it('floors to whole 64 MiB multiples', () => {
      expect(floorTo64MiB(1139.2)).toBe(1088)
      expect(floorTo64MiB(1152)).toBe(1152)
    })

    it('withholds a nonsensical cap instead of passing a negative flag', () => {
      expect(heapCapMiB(1024, 8)).toBeUndefined()
    })

    it('warns instead of capping when memory is unreadable', () => {
      const config_ = config({ API_CLUSTER_WORKERS: '2' })
      expect(config_.mode).toBe('cluster')
      expect(config_.heapMb).toBeUndefined()
      expect(config_.warnings).toEqual(['no cgroup memory limit readable; workers start without a heap cap'])
    })

    it('never caps a single process', () => {
      expect(memoryGateWorkers(4096)).toBe(3)
      expect(heapCapMiB(4096, 1)).toBe(2880)
    })
  })

  describe('migrations', () => {
    it('migrates in the init child when production runs with RUN_MIGRATIONS', () => {
      process.env.NODE_ENV = 'production'
      process.env.RUN_MIGRATIONS = 'true'
      expect(resolveClusterConfig(process.env).migrate).toBe(true)
    })

    it.each([undefined, 'false'])('skips migrations in production without RUN_MIGRATIONS (%p)', (value) => {
      process.env.NODE_ENV = 'production'
      if (value !== undefined) process.env.RUN_MIGRATIONS = value
      expect(resolveClusterConfig(process.env).migrate).toBe(false)
    })

    it('always migrates outside production, with or without the flag', () => {
      process.env.RUN_MIGRATIONS = 'false'
      expect(resolveClusterConfig(process.env).migrate).toBe(true)
      delete process.env.NODE_ENV
      expect(resolveClusterConfig(process.env).migrate).toBe(true)
    })
  })

  describe('lifecycle constants', () => {
    it('keeps the drain deadline inside the grace', () => {
      const config_ = resolveClusterConfig({})
      expect(config_.heartbeatIntervalMs).toBe(5000)
      expect(config_.heartbeatTimeoutMs).toBe(30000)
      expect(config_.readyTimeoutMs).toBe(120000)
      expect(config_.initTimeoutMs).toBe(120000)
      expect(config_.shutdownGraceMs).toBe(8000)
      expect(config_.workerDrainMs).toBe(6000)
    })
  })
})
