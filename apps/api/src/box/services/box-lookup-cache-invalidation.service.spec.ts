/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BoxLookupCacheInvalidationService } from './box-lookup-cache-invalidation.service'
import {
  boxLookupCacheKeyByAuthToken,
  boxLookupCacheKeyById,
  boxLookupCacheKeyByName,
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
})
