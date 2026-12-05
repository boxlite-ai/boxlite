import { ApiKeyService } from './api-key.service'

function deferred<T>() {
  let resolve!: (value: T) => void
  let reject!: (error: Error) => void
  const promise = new Promise<T>((yes, no) => {
    resolve = yes
    reject = no
  })
  return { promise, resolve, reject }
}

describe('ApiKeyService last-used pre-throttle', () => {
  function setup() {
    const repository = { update: jest.fn().mockResolvedValue(undefined) }
    const locks = { lock: jest.fn().mockResolvedValue(true) }
    const service = new ApiKeyService(repository as never, locks as never, {} as never, {} as never)
    return { service, repository, locks }
  }

  it('suppresses duplicate Redis and PG writes for the same key', async () => {
    const { service, repository, locks } = setup()
    await service.updateLastUsedAt('org', 'user', 'key', new Date(1))
    await service.updateLastUsedAt('org', 'user', 'key', new Date(2))
    await service.updateLastUsedAt('org', 'user', 'other', new Date(3))

    expect(locks.lock).toHaveBeenCalledTimes(2)
    expect(repository.update).toHaveBeenCalledTimes(2)
  })

  it('coalesces concurrent first updates', async () => {
    const { service, repository, locks } = setup()
    const pending = deferred<boolean>()
    locks.lock.mockReturnValue(pending.promise)

    const first = service.updateLastUsedAt('org', 'user', 'key', new Date(1))
    const second = service.updateLastUsedAt('org', 'user', 'key', new Date(2))
    await Promise.resolve()
    expect(locks.lock).toHaveBeenCalledTimes(1)

    pending.resolve(true)
    await Promise.all([first, second])
    expect(repository.update).toHaveBeenCalledTimes(1)
  })

  it('does not cache a failed update', async () => {
    const { service, locks } = setup()
    locks.lock.mockRejectedValueOnce(new Error('Redis unavailable')).mockResolvedValueOnce(true)

    await expect(service.updateLastUsedAt('org', 'user', 'key', new Date(1))).rejects.toThrow('Redis unavailable')
    await service.updateLastUsedAt('org', 'user', 'key', new Date(2))

    expect(locks.lock).toHaveBeenCalledTimes(2)
  })

  it('uses an existing remote cooldown without issuing a PG update', async () => {
    const { service, repository, locks } = setup()
    locks.lock.mockResolvedValue(false)

    await service.updateLastUsedAt('org', 'user', 'key', new Date(1))
    await service.updateLastUsedAt('org', 'user', 'key', new Date(2))

    expect(locks.lock).toHaveBeenCalledTimes(1)
    expect(repository.update).not.toHaveBeenCalled()
  })
})
