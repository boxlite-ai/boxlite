/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { UserService } from './user.service'
import { User } from './user.entity'
import { apiKeyValidationCacheKey } from '../common/utils/api-key'

describe('UserService authentication cache invalidation', () => {
  function makeService(redis?: { del: jest.Mock }) {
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
    )
    return { service, userRepository, apiKeyRepository }
  }

  it('drops the cached user after a profile update so a role change applies at once', async () => {
    const redis = { del: jest.fn().mockResolvedValue(1) }
    const { service } = makeService(redis)

    await service.update('user-1', { role: 'user' } as never)

    expect(redis.del).toHaveBeenCalledWith('api-key:user:user-1')
  })

  it('deletes the shared validation entries of the keys the user owns when the role changes', async () => {
    const redis = { del: jest.fn().mockResolvedValue(1) }
    const { service, apiKeyRepository } = makeService(redis)

    await service.update('user-1', { role: 'admin' } as never)

    expect(apiKeyRepository.find).toHaveBeenCalledWith({ where: { userId: 'user-1' }, select: ['keyHash'] })
    expect(redis.del).toHaveBeenCalledWith([
      apiKeyValidationCacheKey('hash-1'),
      apiKeyValidationCacheKey('hash-2'),
    ])
  })

  it('deletes the shared validation entries when the email changes, which the entry also caches', async () => {
    const redis = { del: jest.fn().mockResolvedValue(1) }
    const { service, apiKeyRepository } = makeService(redis)

    await service.update('user-1', { email: 'new@example.com' } as never)

    expect(apiKeyRepository.find).toHaveBeenCalled()
    expect(redis.del).toHaveBeenCalledWith([apiKeyValidationCacheKey('hash-1'), apiKeyValidationCacheKey('hash-2')])
  })

  it('leaves the shared validation entries alone when only the name changes', async () => {
    const redis = { del: jest.fn().mockResolvedValue(1) }
    const { service, apiKeyRepository } = makeService(redis)

    await service.update('user-1', { name: 'Renamed' } as never)

    expect(apiKeyRepository.find).not.toHaveBeenCalled()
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
