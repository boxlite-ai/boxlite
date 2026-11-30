/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { BoxLookupCacheInvalidationService } from './box-lookup-cache-invalidation.service'
import { boxOrgIdCacheKeyById } from '../utils/box-lookup-cache.util'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'

describe('BoxLookupCacheInvalidationService organization cache', () => {
  function makeService() {
    const remove = jest.fn().mockResolvedValue(undefined)
    const redis = {
      get: jest.fn().mockResolvedValue(null),
      set: jest.fn().mockResolvedValue('OK'),
      del: jest.fn().mockResolvedValue(1),
    }
    const service = new BoxLookupCacheInvalidationService({ queryResultCache: { remove } } as any, redis as any)
    return { service, remove, redis }
  }

  it('coalesces loads, reuses positive results, and expires them after seven days', async () => {
    const { service } = makeService()
    const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
    const loader = jest.fn().mockResolvedValue('org-1')
    const key = boxOrgIdCacheKeyById({ id: 'box-1', organizationId: 'org-1' })
    try {
      await expect(Promise.all([service.getOrganizationId(key, loader), service.getOrganizationId(key, loader)])).resolves.toEqual([
        'org-1',
        'org-1',
      ])
      await expect(service.getOrganizationId(key, loader)).resolves.toBe('org-1')
      expect(loader).toHaveBeenCalledTimes(1)

      now.mockReturnValue(1_000 + 7 * 24 * 60 * 60_000)
      await expect(service.getOrganizationId(key, loader)).resolves.toBe('org-1')
      expect(loader).toHaveBeenCalledTimes(2)
    } finally {
      now.mockRestore()
    }
  })

  it('does not cache missing boxes', async () => {
    const { service } = makeService()
    const loader = jest.fn().mockResolvedValue(null)
    const key = boxOrgIdCacheKeyById({ id: 'missing' })

    await expect(service.getOrganizationId(key, loader)).resolves.toBeNull()
    await expect(service.getOrganizationId(key, loader)).resolves.toBeNull()
    expect(loader).toHaveBeenCalledTimes(2)
  })

  it('does not cache the warm-pool unassigned organization', async () => {
    const { service, redis } = makeService()
    const loader = jest.fn().mockResolvedValue(BOX_WARM_POOL_UNASSIGNED_ORGANIZATION)
    const key = boxOrgIdCacheKeyById({ id: 'warm-box' })

    await service.getOrganizationId(key, loader)
    await service.getOrganizationId(key, loader)

    expect(loader).toHaveBeenCalledTimes(2)
    expect(redis.set).not.toHaveBeenCalled()
  })

  it('invalidates local and shared ID and name variants', async () => {
    const { service, remove } = makeService()
    const key = boxOrgIdCacheKeyById({ id: 'box-1', organizationId: 'org-1' })
    await service.getOrganizationId(key, async () => 'org-1')

    service.invalidateOrgId({ id: 'box-1', organizationId: 'org-1', name: 'old-name' })
    const loader = jest.fn().mockResolvedValue('org-1')
    await service.getOrganizationId(key, loader)

    expect(loader).toHaveBeenCalledTimes(1)
    expect(remove).toHaveBeenCalledWith(expect.arrayContaining([key]))
  })
})
