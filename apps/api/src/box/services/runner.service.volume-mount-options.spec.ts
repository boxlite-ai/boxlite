/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { RunnerService } from './runner.service'
import { VOLUME_MOUNT_OPTIONS_CAPABILITY } from '../utils/runner-volume-mount-options'
import { RunnerState } from '../enums/runner-state.enum'
import { TtlLruCache } from '../../common/utils/ttl-lru-cache.util'
import { Singleflight } from '../../common/utils/singleflight.util'

describe('RunnerService volume-mount-options scheduling', () => {
  function runner(id: string, capabilities?: string[]) {
    return {
      id,
      state: RunnerState.READY,
      unschedulable: false,
      draining: false,
      availabilityScore: 100,
      capabilities,
    } as any
  }

  function service(runners: any[]) {
    const configured = Object.create(RunnerService.prototype) as RunnerService
    Object.assign(configured, {
      runnerRepository: { find: jest.fn().mockResolvedValue(runners) },
      configService: { getOrThrow: () => 1 },
      logger: { warn: jest.fn() },
      // Object.create skips the constructor: supply the candidate cache and
      // singleflight the top-score fast path reads, plus the per-id caches the
      // selection write-through fills.
      topScoreRunnersCache: new TtlLruCache<string, any>(1_000, 2_000),
      runnerLookupCache: new TtlLruCache<string, any>(10_000, 5_000),
      runnerApiVersionCache: new TtlLruCache<string, string>(10_000, 3_600_000),
      lookupSingleflight: new Singleflight(),
      runnerSelectionGeneration: 0,
      runnerLookupGeneration: 0,
    })
    return configured
  }

  it('filters ordinary candidates to runners advertising mount options', async () => {
    const supported = runner('supported', ['volume-mount-options'])
    const configured = service([runner('legacy'), runner('filestore-only', ['filestore']), supported])

    await expect(
      configured.findAvailableRunners({ requiredCapability: VOLUME_MOUNT_OPTIONS_CAPABILITY }),
    ).resolves.toEqual([supported])
    expect((configured as any).logger.warn).not.toHaveBeenCalled()
  })

  it('returns no candidates and warns when every otherwise eligible runner lacks the capability', async () => {
    const configured = service([runner('legacy'), runner('filestore-only', ['filestore'])])

    await expect(
      configured.findAvailableRunners({ requiredCapability: VOLUME_MOUNT_OPTIONS_CAPABILITY }),
    ).resolves.toEqual([])
    expect((configured as any).logger.warn).toHaveBeenCalledWith(expect.stringContaining('volume-mount-options'))
  })

  it('does not apply the mount-options filter to ordinary placement', async () => {
    const configured = service([runner('legacy'), runner('supported', ['volume-mount-options'])])

    await expect(configured.findAvailableRunners({})).resolves.toHaveLength(2)
    expect((configured as any).logger.warn).not.toHaveBeenCalled()
  })
})
