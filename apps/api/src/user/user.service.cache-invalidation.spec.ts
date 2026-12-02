import { UserService } from './user.service'
import { ApiKey } from '../api-key/api-key.entity'

describe('UserService authentication cache invalidation', () => {
  it('invalidates cached principals when a user role changes', async () => {
    const user = { id: 'user-1', name: 'User', role: 'user', email: 'old@example.com' }
    const userRepository = {
      findOne: jest.fn().mockResolvedValue(user),
      save: jest.fn().mockImplementation(async (value) => value),
    }
    const keys = [{ keyHash: 'hash-1' }, { keyHash: 'hash-2' }]
    const dataSource = {
      getRepository: jest.fn((entity) => {
        expect(entity).toBe(ApiKey)
        return { find: jest.fn().mockResolvedValue(keys) }
      }),
    }
    const redis = { del: jest.fn().mockResolvedValue(3) }
    const service = new UserService(userRepository as any, {} as any, dataSource as any, redis as any)

    await service.update('user-1', { role: 'admin' } as any)

    expect(redis.del).toHaveBeenCalledWith(
      'api-key:user:user-1',
      'api-key:validation:hash-1',
      'api-key:validation:hash-2',
    )
  })
})
