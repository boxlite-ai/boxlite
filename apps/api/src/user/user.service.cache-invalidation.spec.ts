/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { UserService } from './user.service'
import { User } from './user.entity'
import {
  apiKeyUserChangedCacheKey,
  apiKeyValidationCacheKey,
  apiKeyValidationCacheKeyLegacy,
} from '../common/utils/api-key'

describe('UserService authentication cache invalidation', () => {
  function makeService(redis?: { del: jest.Mock; set?: jest.Mock }, config?: { get: (key: string) => unknown }) {
    const user = Object.assign(new User(), { id: 'user-1', emailVerified: false })
    const userRepository = { findOne: jest.fn().mockResolvedValue(user), save: jest.fn().mockResolvedValue(user) }
    const apiKeyRepository = { find: jest.fn().mockResolvedValue([{ keyHash: 'hash-1' }, { keyHash: 'hash-2' }]) }
    const commerce = {}
    const service = new UserService(
      userRepository as never,
      { emitAsync: jest.fn().mockResolvedValue([]) } as never,
      { transaction: jest.fn(), getRepository: () => apiKeyRepository } as never,
      commerce as never,
      redis as never,
      config as never,
    )
    return { service, userRepository, apiKeyRepository }
  }

  it('drops the cached user after a profile update so a role change applies at once', async () => {
    const redis = { del: jest.fn().mockResolvedValue(1) }
    const { service } = makeService(redis)

    await service.update('user-1', { role: 'user' } as never)

    expect(redis.del).toHaveBeenCalledWith('api-key:user:user-1')
  })

  it('deletes both names of the shared validation entries of the keys the user owns when the role changes', async () => {
    const redis = { del: jest.fn().mockResolvedValue(1) }
    const { service, apiKeyRepository } = makeService(redis)

    await service.update('user-1', { role: 'admin' } as never)

    expect(apiKeyRepository.find).toHaveBeenCalledWith({ where: { userId: 'user-1' }, select: ['keyHash'] })
    // The wrapped name this release reads and the flat name the previous
    // release reads go in the same DEL.
    expect(redis.del).toHaveBeenCalledWith([
      apiKeyValidationCacheKey('hash-1'),
      apiKeyValidationCacheKeyLegacy('hash-1'),
      apiKeyValidationCacheKey('hash-2'),
      apiKeyValidationCacheKeyLegacy('hash-2'),
    ])
  })

  it('deletes the shared validation entries when the email changes, which the entry also caches', async () => {
    const redis = { del: jest.fn().mockResolvedValue(1) }
    const { service, apiKeyRepository } = makeService(redis)

    await service.update('user-1', { email: 'new@example.com' } as never)

    expect(apiKeyRepository.find).toHaveBeenCalled()
    expect(redis.del).toHaveBeenCalledWith([
      apiKeyValidationCacheKey('hash-1'),
      apiKeyValidationCacheKeyLegacy('hash-1'),
      apiKeyValidationCacheKey('hash-2'),
      apiKeyValidationCacheKeyLegacy('hash-2'),
    ])
  })

  it('tombstones a role change before every delete: user cache first, then both validation names', async () => {
    const redis = { set: jest.fn().mockResolvedValue('OK'), del: jest.fn().mockResolvedValue(1) }
    const { service } = makeService(redis)

    await service.update('user-1', { role: 'admin' } as never)

    // The tombstone rejects refills while the change propagates; issuing it
    // before the deletes on the same connection means no delete can be
    // undone by an in-flight fill — including the user-cache DEL the fill
    // fence guards.
    expect(redis.set).toHaveBeenCalledWith(apiKeyUserChangedCacheKey('user-1'), '1', 'PX', 60_000)
    const userCacheDel = redis.del.mock.calls.findIndex(([key]) => key === 'api-key:user:user-1')
    expect(userCacheDel).toBe(0)
    expect(redis.set.mock.invocationCallOrder[0]).toBeLessThan(redis.del.mock.invocationCallOrder[0])
    expect(redis.del.mock.invocationCallOrder[0]).toBeLessThan(redis.del.mock.invocationCallOrder[1])
    expect(redis.del).toHaveBeenLastCalledWith([
      apiKeyValidationCacheKey('hash-1'),
      apiKeyValidationCacheKeyLegacy('hash-1'),
      apiKeyValidationCacheKey('hash-2'),
      apiKeyValidationCacheKeyLegacy('hash-2'),
    ])
  })

  it('holds the tombstone at least as long as the user cache it fences', async () => {
    const redis = { set: jest.fn().mockResolvedValue('OK'), del: jest.fn().mockResolvedValue(1) }
    const { service: raised } = makeService(redis, {
      get: (key: string) => (key === 'apiKey.userCacheTtlSeconds' ? 120 : undefined),
    })

    await raised.update('user-1', { role: 'admin' } as never)
    expect(redis.set).toHaveBeenCalledWith(apiKeyUserChangedCacheKey('user-1'), '1', 'PX', 120_000)

    const floored = { set: jest.fn().mockResolvedValue('OK'), del: jest.fn().mockResolvedValue(1) }
    const { service: belowFloor } = makeService(floored, {
      get: (key: string) => (key === 'apiKey.userCacheTtlSeconds' ? 10 : undefined),
    })
    await belowFloor.update('user-1', { role: 'admin' } as never)
    expect(floored.set).toHaveBeenCalledWith(apiKeyUserChangedCacheKey('user-1'), '1', 'PX', 60_000)
  })

  it('writes the tombstone even when the user owns no keys', async () => {
    const redis = { set: jest.fn().mockResolvedValue('OK'), del: jest.fn().mockResolvedValue(1) }
    const { service, apiKeyRepository } = makeService(redis)
    apiKeyRepository.find.mockResolvedValue([])

    await service.update('user-1', { email: 'new@example.com' } as never)

    expect(redis.set).toHaveBeenCalledWith(apiKeyUserChangedCacheKey('user-1'), '1', 'PX', 60_000)
    expect(redis.del).toHaveBeenCalledTimes(1)
  })

  it('leaves the shared validation entries alone when only the name changes', async () => {
    const redis = { set: jest.fn().mockResolvedValue('OK'), del: jest.fn().mockResolvedValue(1) }
    const { service, apiKeyRepository } = makeService(redis)

    await service.update('user-1', { name: 'Renamed' } as never)

    expect(apiKeyRepository.find).not.toHaveBeenCalled()
    expect(redis.set).not.toHaveBeenCalled()
    expect(redis.del).toHaveBeenCalledTimes(1)
    expect(redis.del).toHaveBeenCalledWith('api-key:user:user-1')
  })

  it('drops the cached user after deletion', async () => {
    const redis = { del: jest.fn().mockResolvedValue(1) }
    const { service } = makeService(redis)
    ;(service as any).dataSource.transaction = jest.fn(async () => ({ runAfterCommitTasks: jest.fn() }))

    await service.remove('user-1')

    expect(redis.del).toHaveBeenCalledWith('api-key:user:user-1')
  })

  it('keeps working without Redis and when the eviction fails', async () => {
    const { service: withoutRedis } = makeService()
    await expect(withoutRedis.update('user-1', { name: 'Renamed' } as never)).resolves.toBeDefined()

    const redis = { del: jest.fn().mockRejectedValue(new Error('redis unavailable')) }
    const { service: failing, apiKeyRepository } = makeService(redis)
    await expect(failing.update('user-1', { role: 'admin' } as never)).resolves.toBeDefined()
    expect(apiKeyRepository.find).toHaveBeenCalled()
  })
})
