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
  // One DEL per key through a pipeline: multi-key DEL cannot cross Redis
  // Cluster slots, so the assertions key on the pipeline's per-key DEL commands
  // and a single exec per invalidation.
  function makeService() {
    const del = jest.fn()
    const exec = jest.fn().mockResolvedValue([[null, 1]])
    const redis = { pipeline: jest.fn(() => ({ del, exec })) }
    const service = new BoxLookupCacheInvalidationService({ queryResultCache: {} } as any, redis as any)
    return { service, redis, del, exec }
  }

  it('deletes the exact auth-token key without a Redis key scan', async () => {
    const { service, del, exec } = makeService()

    service.invalidate({ authToken: 'token-1' })
    await Promise.resolve()

    expect(del).toHaveBeenCalledTimes(1)
    expect(del).toHaveBeenCalledWith(`typeorm:${boxLookupCacheKeyByAuthToken({ authToken: 'token-1' })}`)
    expect(exec).toHaveBeenCalledTimes(1)
  })

  // A full Box entity always carries its authToken, so this shape — what the
  // checkpoint transition callers pass — must delete the lookup keys AND the
  // token key, not bail out after the token alone.
  it('deletes lookup keys and the token key when a full box is passed', async () => {
    const { service, del, exec } = makeService()

    service.invalidate({
      id: 'box-1',
      organizationId: 'org-1',
      name: 'name-1',
      authToken: 'token-1',
    })
    await Promise.resolve()

    expect(exec).toHaveBeenCalledTimes(1)
    const keys = del.mock.calls.map(([key]) => key)
    expect(keys).toEqual(
      expect.arrayContaining([
        `typeorm:${boxLookupCacheKeyById({ organizationId: 'org-1', returnDestroyed: false, id: 'box-1' })}`,
        `typeorm:${boxLookupCacheKeyByName({ organizationId: 'org-1', returnDestroyed: false, boxName: 'name-1' })}`,
        `typeorm:${boxLookupCacheKeyByAuthToken({ authToken: 'token-1' })}`,
      ]),
    )
  })

  it('never logs the bearer token, on success or on failure', async () => {
    const debug = jest.spyOn(Logger.prototype, 'debug').mockImplementation(() => undefined)
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    try {
      const { service, exec } = makeService()

      service.invalidate({ id: 'box-1', organizationId: 'org-1', name: 'name-1', authToken: 'plaintext-token' })
      service.invalidate({ authToken: 'plaintext-token' })
      await Promise.resolve()

      exec.mockRejectedValue(new Error('Redis unavailable'))
      service.invalidate({ id: 'box-2', organizationId: 'org-1', name: 'name-2', authToken: 'plaintext-token' })
      service.invalidate({ authToken: 'plaintext-token' })
      await new Promise((resolve) => setImmediate(resolve))

      for (const log of [...debug.mock.calls, ...warn.mock.calls]) {
        expect(JSON.stringify(log)).not.toContain('plaintext-token')
      }
    } finally {
      jest.restoreAllMocks()
    }
  })

  it('invalidates current and previous ID/name variants in one pipeline', async () => {
    const { service, del, exec } = makeService()

    service.invalidate({
      id: 'box-1',
      organizationId: 'org-new',
      previousOrganizationId: 'org-old',
      name: 'new-name',
      previousName: 'old-name',
    })
    await Promise.resolve()

    expect(exec).toHaveBeenCalledTimes(1)
    const keys = del.mock.calls.map(([key]) => key)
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
    const redis = { pipeline: jest.fn() }
    const service = new BoxLookupCacheInvalidationService({ queryResultCache: undefined } as any, redis as any)

    service.invalidate({ authToken: 'token-1' })

    expect(redis.pipeline).not.toHaveBeenCalled()
  })

  it('warns instead of rejecting when the Redis delete fails', async () => {
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    const debug = jest.spyOn(Logger.prototype, 'debug').mockImplementation(() => undefined)
    try {
      const { service, exec } = makeService()
      exec.mockRejectedValue(new Error('Redis unavailable'))

      expect(() => service.invalidate({ authToken: 'token-1' })).not.toThrow()
      await new Promise((resolve) => setImmediate(resolve))

      expect(debug).not.toHaveBeenCalled()
      expect(warn).toHaveBeenCalledWith(`Failed to invalidate box lookup cache for an auth token: Redis unavailable`)
    } finally {
      jest.restoreAllMocks()
    }
  })
})

describe('BoxLookupCacheInvalidationService orgId cache', () => {
  function makeService() {
    const del = jest.fn()
    const exec = jest.fn().mockResolvedValue([[null, 1]])
    const redis = { pipeline: jest.fn(() => ({ del, exec })) }
    const service = new BoxLookupCacheInvalidationService({ queryResultCache: {} } as any, redis as any)
    return { service, redis, del, exec }
  }

  it('deletes org-scoped and org-less id/name variants after an ownership change', async () => {
    const { service, del, exec } = makeService()

    service.invalidateOrgId({
      id: 'box-1',
      organizationId: 'org-new',
      previousOrganizationId: 'org-old',
      name: 'new-name',
      previousName: 'old-name',
    })
    await Promise.resolve()

    expect(exec).toHaveBeenCalledTimes(1)
    expect(del).toHaveBeenCalledTimes(9)
    expect(del.mock.calls.map(([key]) => key)).toEqual([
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
    const { service, del } = makeService()

    service.invalidateOrgId({ id: 'box-1', organizationId: 'org-1', name: 'name-1', previousOrganizationId: '   ' })
    await Promise.resolve()

    expect(del.mock.calls.map(([key]) => key)).toEqual([
      `typeorm:${boxOrgIdCacheKeyById({ organizationId: 'org-1', id: 'box-1' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ organizationId: 'org-1', boxName: 'name-1' })}`,
      `typeorm:${boxOrgIdCacheKeyById({ id: 'box-1' })}`,
      `typeorm:${boxOrgIdCacheKeyByName({ boxName: 'name-1' })}`,
    ])
  })

  it('does nothing when TypeORM caching is disabled', () => {
    const redis = { pipeline: jest.fn() }
    const service = new BoxLookupCacheInvalidationService({ queryResultCache: undefined } as any, redis as any)

    service.invalidateOrgId({ id: 'box-1', organizationId: 'org-1', name: 'name-1' })

    expect(redis.pipeline).not.toHaveBeenCalled()
  })
})
