/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { getMetadataArgsStorage } from 'typeorm'
import { Runner } from '../entities/runner.entity'
import { RunnerCapabilityCacheService } from './runner-capability-cache.service'

function report(overrides: Partial<Runner> = {}): Runner {
  return {
    id: 'runner-1',
    nestedVirtualizationEnabled: true,
    capabilities: ['direct-create-v1'],
    lastChecked: new Date(),
    ...overrides,
  } as Runner
}

describe('RunnerCapabilityCacheService', () => {
  it('coalesces concurrent misses into one loader call', async () => {
    const cache = new RunnerCapabilityCacheService()
    let calls = 0
    const loader = jest.fn(async () => {
      calls += 1
      await new Promise((resolve) => setTimeout(resolve, 5))
      return report()
    })

    const results = await Promise.all(Array.from({ length: 50 }, () => cache.get('runner-1', loader)))

    expect(calls).toBe(1)
    for (const result of results) expect(result?.nestedVirtualizationEnabled).toBe(true)
  })

  it('serves hits without the loader and never leaks a mutated copy', async () => {
    const cache = new RunnerCapabilityCacheService()
    const loader = jest.fn(async () => report())
    await cache.get('runner-1', loader)

    const first = await cache.get('runner-1', loader)
    expect(first?.capabilities).toEqual(['direct-create-v1'])
    first?.capabilities?.push('mutated')

    const second = await cache.get('runner-1', loader)
    expect(second?.capabilities).toEqual(['direct-create-v1'])
    expect(loader).toHaveBeenCalledTimes(1)
  })

  it('keeps nested report references out of the caller’s hands', async () => {
    const cache = new RunnerCapabilityCacheService()
    const loader = jest.fn(async () =>
      report({
        serviceHealth: [{ serviceName: 'helper', healthy: true } as never],
        dataDiskRef: { provider: 'gcp', diskName: 'd1' } as never,
      }),
    )
    await cache.get('runner-1', loader)

    const first = await cache.get('runner-1', loader)
    const firstHealth = first?.serviceHealth?.[0]
    const firstDiskRef = first?.dataDiskRef
    expect(firstHealth).toBeDefined()
    expect(firstDiskRef).toBeDefined()
    if (firstHealth && firstDiskRef) {
      firstHealth.healthy = false
      firstDiskRef.diskName = 'mutated'
    }

    const second = await cache.get('runner-1', loader)
    expect(second?.serviceHealth).toEqual([{ serviceName: 'helper', healthy: true }])
    expect(second?.dataDiskRef).toMatchObject({ diskName: 'd1' })
    expect(loader).toHaveBeenCalledTimes(1)
  })

  it('reloads immediately after an invalidation', async () => {
    const cache = new RunnerCapabilityCacheService()
    let nestedVirtualizationEnabled: boolean | undefined = true
    const loader = jest.fn(async () => report({ nestedVirtualizationEnabled }))

    expect((await cache.get('runner-1', loader))?.nestedVirtualizationEnabled).toBe(true)

    cache.invalidate('runner-1')
    nestedVirtualizationEnabled = false
    expect((await cache.get('runner-1', loader))?.nestedVirtualizationEnabled).toBe(false)
    expect(loader).toHaveBeenCalledTimes(2)
  })

  it('coalesces and caches reads even when another runner reports a heartbeat', async () => {
    const cache = new RunnerCapabilityCacheService()
    const loader = jest.fn(async () => report())
    const first = cache.get('runner-1', loader)
    cache.invalidate('runner-2')
    await Promise.all([first, cache.get('runner-1', loader)])
    await cache.get('runner-1', loader)
    expect(loader).toHaveBeenCalledTimes(1)
  })

  it('keeps a result that raced an invalidation out of the cache', async () => {
    const cache = new RunnerCapabilityCacheService()
    let release!: () => void
    const stale = report({ nestedVirtualizationEnabled: true })
    const loader = jest.fn().mockImplementationOnce(async () => {
      await new Promise<void>((resolve) => (release = resolve))
      return stale
    })
    const fresh = report({ nestedVirtualizationEnabled: false })

    const inFlight = cache.get('runner-1', loader)
    // Let the loader start before the invalidation lands.
    await new Promise((resolve) => setImmediate(resolve))
    cache.invalidate('runner-1')
    release()
    // The racing caller still gets its answer, as a copy — what must not
    // happen is the stale value landing in the cache afterwards.
    await expect(inFlight).resolves.toMatchObject({ nestedVirtualizationEnabled: true })

    expect((await cache.get('runner-1', async () => fresh))?.nestedVirtualizationEnabled).toBe(false)
    // A later hit must serve the fresh report, never the stale one.
    expect((await cache.get('runner-1', jest.fn()))?.nestedVirtualizationEnabled).toBe(false)
  })

  it('caches a missing runner without re-reading', async () => {
    const cache = new RunnerCapabilityCacheService()
    const loader = jest.fn(async () => null)

    expect(await cache.get('runner-1', loader)).toBeNull()
    expect(await cache.get('runner-1', loader)).toBeNull()
    expect(loader).toHaveBeenCalledTimes(1)
  })

  it.each(['2.5', '9007199254740992', '', '   '])('falls back to a 3s cache for TTL %s', async (ttl) => {
    jest.useFakeTimers()
    const env = jest.replaceProperty(process, 'env', { ...process.env, RUNNER_CAPABILITY_CACHE_TTL_MS: ttl })
    try {
      const cache = new RunnerCapabilityCacheService()
      const loader = jest.fn(async () => report())
      await cache.get('runner-1', loader)
      jest.advanceTimersByTime(2999)
      await cache.get('runner-1', loader)
      expect(loader).toHaveBeenCalledTimes(1)
      jest.advanceTimersByTime(1)
      await cache.get('runner-1', loader)
      expect(loader).toHaveBeenCalledTimes(2)
    } finally {
      env.restore()
      jest.useRealTimers()
    }
  })

  it('bypasses the cache entirely when the TTL kill-switch is zero', async () => {
    process.env.RUNNER_CAPABILITY_CACHE_TTL_MS = '0'
    const cache = new RunnerCapabilityCacheService()
    const loader = jest.fn(async () => report())
    try {
      await cache.get('runner-1', loader)
      await cache.get('runner-1', loader)

      expect(loader).toHaveBeenCalledTimes(2)
    } finally {
      delete process.env.RUNNER_CAPABILITY_CACHE_TTL_MS
    }
  })

  it('does not cache a loader failure; concurrent waiters share the rejection and the next read retries', async () => {
    const cache = new RunnerCapabilityCacheService()
    const failure = new Error('runner lookup failed')
    const loader = jest
      .fn()
      .mockImplementationOnce(async () => {
        throw failure
      })
      .mockResolvedValueOnce(report({ nestedVirtualizationEnabled: false }))

    const waiters = Promise.all([cache.get('runner-1', loader), cache.get('runner-1', loader)])
    await expect(waiters).rejects.toBe(failure)
    expect(loader).toHaveBeenCalledTimes(1)

    // The failed read must leave no cache entry behind, so the next read
    // re-invokes the loader instead of failing forever.
    await expect(cache.get('runner-1', loader)).resolves.toMatchObject({ nestedVirtualizationEnabled: false })
    expect(loader).toHaveBeenCalledTimes(2)
  })

  it('covers every jsonb column of the Runner entity in the copy guard', async () => {
    const jsonColumns = getMetadataArgsStorage()
      .columns.filter(
        (column) => column.target === Runner && (column.options.type === 'json' || column.options.type === 'jsonb'),
      )
      .map((column) => column.propertyName)
      .sort()
    // copyReport deep-copies exactly these fields; a new jsonb column on the
    // entity must join the guard or callers can corrupt the cached entry.
    expect(jsonColumns).toEqual(['capabilities', 'dataDiskRef', 'serviceHealth'])
  })

  it('re-queries after the TTL window elapses', async () => {
    process.env.RUNNER_CAPABILITY_CACHE_TTL_MS = '40'
    const cache = new RunnerCapabilityCacheService()
    const loader = jest.fn(async () => report())
    try {
      await cache.get('runner-1', loader)
      await new Promise((resolve) => setTimeout(resolve, 60))
      await cache.get('runner-1', loader)

      expect(loader).toHaveBeenCalledTimes(2)
    } finally {
      delete process.env.RUNNER_CAPABILITY_CACHE_TTL_MS
    }
  })
})
