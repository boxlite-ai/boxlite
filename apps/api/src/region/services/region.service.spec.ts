/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { RegionService } from './region.service'
import { generateApiKeyHash } from '../../common/utils/api-key'

describe('RegionService query cache', () => {
  function makeService(enabled: boolean) {
    const regionRepository = {
      findOne: jest.fn().mockResolvedValue({ id: 'region-1' }),
      save: jest.fn().mockResolvedValue(undefined),
    }
    const configService = {
      get: jest.fn((key: string) => (key === 'apiModuleCache.enabled' ? enabled : undefined)),
      getOrThrow: jest.fn().mockReturnValue('blsvc'),
    }
    const service = new RegionService(regionRepository as any, {} as any, {} as any, {} as any, configService as any)
    return { service, regionRepository }
  }

  function makeWriteSource(service: RegionService) {
    const dataSource = {
      queryResultCache: { remove: jest.fn().mockResolvedValue(undefined) },
      transaction: jest.fn(),
    }
    ;(service as any).dataSource = dataSource
    return dataSource
  }

  it('uses a 60-second query cache when the API module cache is enabled', async () => {
    const { service, regionRepository } = makeService(true)

    await service.findOne('region-1')

    expect(regionRepository.findOne).toHaveBeenCalledWith({
      where: { id: 'region-1' },
      cache: { id: 'region:60s:region-1', milliseconds: 60_000 },
    })
  })

  it('preserves an explicit cache choice when the global switch is off', async () => {
    const { service, regionRepository } = makeService(false)

    await service.findOne('region-1', true)

    expect(regionRepository.findOne).toHaveBeenCalledWith({
      where: { id: 'region-1' },
      cache: { id: 'region:30s:region-1', milliseconds: 30_000 },
    })
  })

  it('coalesces concurrent lookups within one cache policy', async () => {
    const { service, regionRepository } = makeService(true)
    let release!: (value: { id: string }) => void
    regionRepository.findOne.mockReturnValue(new Promise<{ id: string }>((resolve) => (release = resolve)))

    const first = service.findOne('region-1')
    const second = service.findOne('region-1')
    await Promise.resolve()
    release({ id: 'region-1' })

    const [left, right] = await Promise.all([first, second])
    expect(regionRepository.findOne).toHaveBeenCalledTimes(1)
    expect(left).toEqual(right)
    expect(left).not.toBe(right)
  })

  it('serves repeated enabled lookups from the local result cache', async () => {
    const { service, regionRepository } = makeService(true)

    const first = await service.findOne('region-1')
    const second = await service.findOne('region-1')

    expect(regionRepository.findOne).toHaveBeenCalledTimes(1)
    expect(second).toEqual(first)
    expect(second).not.toBe(first)
  })

  it('drops the local entry for a region after an update', async () => {
    const { service, regionRepository } = makeService(true)
    regionRepository.findOne.mockResolvedValue({ id: 'region-1', proxyUrl: 'old' })
    const dataSource = {
      queryResultCache: { remove: jest.fn().mockResolvedValue(undefined) },
      transaction: jest.fn(async (cb: (em: { save: (region: unknown) => Promise<unknown> }) => Promise<void>) =>
        cb({ save: jest.fn().mockResolvedValue(undefined) }),
      ),
    }
    ;(service as any).dataSource = dataSource

    await service.findOne('region-1')
    // The write path reads cache-off (the second repository call), then the
    // post-update lookup must not be answered by the local layer either.
    await service.update('region-1', { proxyUrl: 'new' } as any)
    await service.findOne('region-1')

    expect(regionRepository.findOne).toHaveBeenCalledTimes(3)
    expect(dataSource.queryResultCache.remove).toHaveBeenCalledWith(['region:30s:region-1', 'region:60s:region-1'])
  })

  // A replica may have rotated proxyApiKeyHash within the 60s shared-cache
  // window; saving a stale cached copy back over the row would resurrect the
  // retired hash, so write paths must read cache-off.
  it('saves the freshly read row on update so a stale proxyApiKeyHash is not written back', async () => {
    const { service, regionRepository } = makeService(true)
    const stale = { id: 'region-1', proxyUrl: 'old', proxyApiKeyHash: 'stale-hash' }
    const fresh = { id: 'region-1', proxyUrl: 'old', proxyApiKeyHash: 'fresh-hash' }
    regionRepository.findOne.mockResolvedValueOnce(stale).mockResolvedValueOnce(fresh)
    const save = jest.fn().mockResolvedValue(undefined)
    const dataSource = makeWriteSource(service)
    dataSource.transaction = jest.fn(
      async (cb: (em: { save: (region: unknown) => Promise<unknown> }) => Promise<void>) => cb({ save }),
    )

    await service.findOne('region-1')
    await service.update('region-1', { proxyUrl: 'new' } as any)

    expect(regionRepository.findOne).toHaveBeenCalledTimes(2)
    expect(save).toHaveBeenCalledTimes(1)
    expect(save.mock.calls[0][0]).toBe(fresh)
    expect(save.mock.calls[0][0]).not.toHaveProperty('proxyApiKeyHash', 'stale-hash')
    expect(dataSource.queryResultCache.remove).toHaveBeenCalledWith(['region:30s:region-1', 'region:60s:region-1'])
  })

  it('saves the freshly read row on a proxy key rotation instead of the cached copy', async () => {
    const { service, regionRepository } = makeService(true)
    regionRepository.findOne
      .mockResolvedValueOnce({ id: 'region-1', proxyUrl: 'old', proxyApiKeyHash: 'stale-hash' })
      .mockResolvedValueOnce({ id: 'region-1', proxyUrl: 'old', proxyApiKeyHash: 'fresh-hash' })
    const dataSource = makeWriteSource(service)

    await service.findOne('region-1')
    const newApiKey = await service.regenerateProxyApiKey('region-1')

    expect(regionRepository.findOne).toHaveBeenCalledTimes(2)
    expect(regionRepository.save.mock.calls[0][0]).toMatchObject({
      id: 'region-1',
      proxyApiKeyHash: generateApiKeyHash(newApiKey),
    })
    expect(regionRepository.save.mock.calls[0][0]).not.toHaveProperty('proxyApiKeyHash', 'stale-hash')
    expect(dataSource.queryResultCache.remove).toHaveBeenCalledWith(['region:30s:region-1', 'region:60s:region-1'])
  })

  it('retires the shared query cache on create so the first read sees the new region', async () => {
    const { service, regionRepository } = makeService(true)
    regionRepository.findOne.mockResolvedValue(null)
    const dataSource = makeWriteSource(service)
    dataSource.transaction = jest.fn(
      async (cb: (em: { save: (region: unknown) => Promise<unknown> }) => Promise<void>) =>
        cb({ save: jest.fn(async (region: unknown) => region) }),
    )
    ;(service as any).eventEmitter = { emitAsync: jest.fn().mockResolvedValue(undefined) }

    await service.create({ name: 'us-east-1', id: 'region-created' } as any, 'org-1')

    expect(dataSource.queryResultCache.remove).toHaveBeenCalledWith([
      'region:30s:region-created',
      'region:60s:region-created',
    ])
    await service.findOne('region-created')
    expect(regionRepository.findOne).toHaveBeenLastCalledWith({
      where: { id: 'region-created' },
      cache: { id: 'region:60s:region-created', milliseconds: 60_000 },
    })
  })
})
