/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { RunnerService } from './runner.service'
import { TtlLruCache } from '../../common/utils/ttl-lru-cache.util'
import { Singleflight } from '../../common/utils/singleflight.util'
import type { Runner } from '../entities/runner.entity'

// The selection path reads full Runner rows from PG. Writing them through to
// the per-id lookup cache is what keeps BoxStartAction's re-read local — the
// candidates query must not leave the per-id cache cold, or the first findOne
// per runner per instance always pays a shared-cache read.
describe('RunnerService.findAvailableRunners lookup write-through', () => {
  const rows = [
    { id: 'runner-a', availabilityScore: 90, capabilities: null, apiVersion: 'v2' },
    { id: 'runner-b', availabilityScore: 80, capabilities: null, apiVersion: 'v2' },
  ] as unknown as Runner[]

  function serviceWithRunners(runners: Runner[]) {
    const service = Object.create(RunnerService.prototype) as RunnerService
    // `as any` on the literal: several assigned fields are private on the
    // service class, and a typed Object.assign would reduce the intersection
    // to never.
    return Object.assign(service, {
      configService: { getOrThrow: () => 1 },
      runnerRepository: { find: jest.fn().mockResolvedValue(runners) },
      topScoreRunnersCache: new TtlLruCache<string, Runner[]>(1_000, 2_000),
      runnerLookupCache: new TtlLruCache<string, Runner>(10_000, 5_000),
      runnerApiVersionCache: new TtlLruCache<string, string>(10_000, 3_600_000),
      lookupSingleflight: new Singleflight(),
      runnerSelectionGeneration: 0,
      runnerLookupGeneration: 0,
      logger: { warn: jest.fn() },
    } as any)
  }

  it('backfills the per-id lookup and apiVersion caches from the candidate read', async () => {
    const service = serviceWithRunners(rows)

    await service.findAvailableRunners({ availabilityScoreThreshold: 1 })

    expect((service as any).runnerLookupCache.get('runner-a')).toEqual(rows[0])
    expect((service as any).runnerLookupCache.get('runner-b')).toEqual(rows[1])
    expect((service as any).runnerApiVersionCache.get('runner-a')).toBe('v2')
  })

  it('serves the BoxStartAction re-read from the local cache without a repo read', async () => {
    const service = serviceWithRunners(rows)
    await service.findAvailableRunners({ availabilityScoreThreshold: 1 })
    service.runnerRepository.findOne = jest.fn()

    await expect(service.findOne('runner-a')).resolves.toEqual(rows[0])
    expect((service.runnerRepository as any).findOne).not.toHaveBeenCalled()
  })

  // A selection that raced an invalidation must not repopulate the per-id
  // caches: the generation captured before the read differs from the one after,
  // so the backfill is skipped entirely.
  it('skips the backfill when an invalidation raced the candidate read', async () => {
    const service = serviceWithRunners(rows)
    let resolveFind!: (rows: Runner[]) => void
    service.runnerRepository.find = jest
      .fn()
      .mockImplementation(() => new Promise((resolve) => (resolveFind = resolve)))

    const pending = service.findAvailableRunners({ availabilityScoreThreshold: 1 })
    await new Promise((resolve) => setImmediate(resolve))
    ;(service as any).runnerLookupGeneration = 1
    resolveFind(rows)
    await pending

    expect((service as any).runnerLookupCache.get('runner-a')).toBeUndefined()
    expect((service as any).runnerApiVersionCache.get('runner-a')).toBeUndefined()
  })

  // The TTLs are user-accepted tradeoffs (2026-12-13): the lookup cache's
  // freshness is event-driven (eligibility/runner-reported writes invalidate
  // immediately), the TTL is only the lost-invalidation backstop; the candidate
  // list TTL covers a whole computesdk burst in one list. Pin them so a cleanup
  // cannot silently shrink the windows back.
  it('keeps the agreed cache TTLs', () => {
    const configService = { getOrThrow: () => 1 }
    const service = new RunnerService(
      { find: jest.fn() } as any,
      {} as any,
      {} as any,
      {} as any,
      configService as any,
      {} as any,
      { emit: jest.fn() } as any,
      {} as any,
      {} as any,
    )

    expect((service as any).runnerLookupCache['ttlMs']).toBe(5_000)
    expect((service as any).topScoreRunnersCache['ttlMs']).toBe(2_000)
  })
})
