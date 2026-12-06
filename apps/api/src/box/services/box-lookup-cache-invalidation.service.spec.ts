/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Logger } from '@nestjs/common'
import { BoxLookupCacheInvalidationService } from './box-lookup-cache-invalidation.service'
import {
  boxLookupCacheKeyByAuthToken,
  boxLookupCacheKeyById,
  boxLookupCacheKeyByName,
  boxOrgIdCacheKeyById,
  boxOrgIdCacheKeyByName,
} from '../utils/box-lookup-cache.util'

describe('BoxLookupCacheInvalidationService', () => {
  function makeService() {
    const redis = { del: jest.fn().mockResolvedValue(1) }
    const service = new BoxLookupCacheInvalidationService({ queryResultCache: {} } as any, redis as any)
    return { service, redis }
  }

  it('deletes the exact auth-token key without a Redis key scan', async () => {
    const { service, redis } = makeService()

    service.invalidate({ authToken: 'token-1' })
    await Promise.resolve()

    expect(redis.del).toHaveBeenCalledWith(`typeorm:${boxLookupCacheKeyByAuthToken({ authToken: 'token-1' })}`)
  })

  it('invalidates current and previous ID/name variants in one DEL', async () => {
    const { service, redis } = makeService()

    service.invalidate({
      id: 'box-1',
      organizationId: 'org-new',
      previousOrganizationId: 'org-old',
      name: 'new-name',
      previousName: 'old-name',
    })
    await Promise.resolve()

    expect(redis.del).toHaveBeenCalledTimes(1)
    const keys = redis.del.mock.calls[0]
    expect(keys).toEqual(
      expect.arrayContaining([
        `typeorm:${boxLookupCacheKeyById({ organizationId: 'org-new', returnDestroyed: false, id: 'box-1' })}`,
        `typeorm:${boxLookupCacheKeyById({ organizationId: 'org-old', returnDestroyed: true, id: 'box-1' })}`,
        `typeorm:${boxLookupCacheKeyById({ returnDestroyed: false, id: 'box-1' })}`,
        `typeorm:${boxLookupCacheKeyByName({ returnDestroyed: true, boxName: 'old-name' })}`,
        `typeorm:${boxLookupCacheKeyByName({ organizationId: 'org-new', returnDestroyed: false, boxName: 'old-name' })}`,
      ]),
    )
  })

  it('does nothing when TypeORM caching is disabled', () => {
    const redis = { del: jest.fn() }
    const service = new BoxLookupCacheInvalidationService({ queryResultCache: undefined } as any, redis as any)

    service.invalidate({ authToken: 'token-1' })

    expect(redis.del).not.toHaveBeenCalled()
  })

  it('warns instead of rejecting when the Redis delete fails', async () => {
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    const debug = jest.spyOn(Logger.prototype, 'debug').mockImplementation(() => undefined)
    try {
      const { service, redis } = makeService()
      redis.del.mockRejectedValue(new Error('Redis unavailable'))

      expect(() => service.invalidate({ authToken: 'token-1' })).not.toThrow()
      await new Promise((resolve) => setImmediate(resolve))

      expect(debug).not.toHaveBeenCalled()
      expect(warn).toHaveBeenCalledWith(
        `Failed to invalidate box lookup cache for authToken token-1: Redis unavailable`,
      )
    } finally {
      jest.restoreAllMocks()
    }
  })
})

describe('BoxLookupCacheInvalidationService orgId cache', () => {
  function makeService() {
    const redis = { del: jest.fn().mockResolvedValue(1) }
    const service = new BoxLookupCacheInvalidationService({ queryResultCache: {} } as any, redis as any)
    return { service, redis }
  }

  it('deletes org-scoped and org-less id/name variants after an ownership change', async () => {
    const { service, redis } = makeService()

    service.invalidateOrgId({
      id: 'box-1',
      organizationId: 'org-new',
      previousOrganizationId: 'org-old',
      name: 'new-name',
      previousName: 'old-name',
    })
    await Promise.resolve()

    expect(redis.del).toHaveBeenCalledTimes(1)
    expect(redis.del.mock.calls[0]).toEqual([
      `typeorm:${boxOrgIdCacheKeyById({ organizationId: 'org-new', id: 'box-1' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ organizationId: 'org-new', boxName: 'new-name' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ organizationId: 'org-new', boxName: 'old-name' })}`,
      `typeorm:${boxOrgIdCacheKeyById({ organizationId: 'org-old', id: 'box-1' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ organizationId: 'org-old', boxName: 'new-name' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ organizationId: 'org-old', boxName: 'old-name' })}`,
      `typeorm:${boxOrgIdCacheKeyById({ id: 'box-1' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ boxName: 'new-name' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ boxName: 'old-name' })}`,
    ])
  })

  it('ignores a blank previous organization instead of deleting keys for it', async () => {
    const { service, redis } = makeService()

    service.invalidateOrgId({ id: 'box-1', organizationId: 'org-1', name: 'name-1', previousOrganizationId: '   ' })
    await Promise.resolve()

    expect(redis.del.mock.calls[0]).toEqual([
      `typeorm:${boxOrgIdCacheKeyById({ organizationId: 'org-1', id: 'box-1' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ organizationId: 'org-1', boxName: 'name-1' })}`,
      `typeorm:${boxOrgIdCacheKeyById({ id: 'box-1' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ boxName: 'name-1' })}`,
    ])
  })

  it('does nothing when TypeORM caching is disabled', () => {
    const redis = { del: jest.fn() }
    const service = new BoxLookupCacheInvalidationService({ queryResultCache: undefined } as any, redis as any)

    service.invalidateOrgId({ id: 'box-1', organizationId: 'org-1', name: 'name-1' })

    expect(redis.del).not.toHaveBeenCalled()
  })
})
