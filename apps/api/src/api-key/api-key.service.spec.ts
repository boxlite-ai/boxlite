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

// The telemetry write runs in the background: one macrotask drains every
// microtask the loader chain queued, so assertions observe its final state.
function flush() {
  return new Promise<void>((resolve) => setImmediate(resolve))
}

describe('ApiKeyService last-used pre-throttle', () => {
  function setup() {
    const repository = { update: jest.fn().mockResolvedValue(undefined) }
    const locks = { lock: jest.fn().mockResolvedValue(true) }
    const service = new ApiKeyService(repository as never, locks as never, {} as never, {} as never)
    const warn = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)
    return { service, repository, locks, warn }
  }

  it('suppresses duplicate Redis and PG writes for the same key', async () => {
    const { service, repository, locks } = setup()
    await service.updateLastUsedAt('org', 'user', 'key', new Date(1))
    await service.updateLastUsedAt('org', 'user', 'key', new Date(2))
    await service.updateLastUsedAt('org', 'user', 'other', new Date(3))
    await flush()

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
    await flush()
    await Promise.all([first, second])
    expect(repository.update).toHaveBeenCalledTimes(1)
  })

  it('resolves before the repository update completes', async () => {
    const { service, repository, locks } = setup()
    let updateSettled = false
    const pending = deferred<void>()
    void pending.promise.then(
      () => {
        updateSettled = true
      },
      () => {
        updateSettled = true
      },
    )
    repository.update.mockReturnValue(pending.promise)

    await service.updateLastUsedAt('org', 'user', 'key', new Date(1))
    await flush()

    // Authentication must not wait on the write: the caller's promise is
    // settled while the repository update is still pending.
    expect(locks.lock).toHaveBeenCalledTimes(1)
    expect(repository.update).toHaveBeenCalledTimes(1)
    expect(updateSettled).toBe(false)

    pending.resolve(undefined)
    await flush()
    expect(repository.update).toHaveBeenCalledWith(
      { organizationId: 'org', userId: 'user', name: 'key' },
      { lastUsedAt: new Date(1) },
    )
  })

  it('logs a failed write, leaves the throttle unset, and retries on the next request', async () => {
    const { service, repository, locks, warn } = setup()
    locks.lock.mockRejectedValueOnce(new Error('Redis unavailable')).mockResolvedValueOnce(true)

    await service.updateLastUsedAt('org', 'user', 'key', new Date(1))
    await flush()

    expect(warn).toHaveBeenCalledWith(expect.any(String), expect.any(Error))
    expect(repository.update).not.toHaveBeenCalled()

    await service.updateLastUsedAt('org', 'user', 'key', new Date(2))
    await flush()

    expect(locks.lock).toHaveBeenCalledTimes(2)
    expect(repository.update).toHaveBeenCalledTimes(1)
  })

  // Overlapping callers all hold the same pending promise: one failure is one
  // log line, and the detached reaction lives in the loader so the callers'
  // promise resolves instead of rejecting once per attached .catch.
  it('logs exactly one warn for one failure even with several concurrent callers', async () => {
    const { service, repository, locks, warn } = setup()
    locks.lock.mockRejectedValueOnce(new Error('Redis unavailable')).mockResolvedValueOnce(true)

    const first = service.updateLastUsedAt('org', 'user', 'key', new Date(1))
    const second = service.updateLastUsedAt('org', 'user', 'key', new Date(2))
    const third = service.updateLastUsedAt('org', 'user', 'key', new Date(3))
    await Promise.all([first, second, third])
    await flush()

    expect(warn).toHaveBeenCalledTimes(1)
    expect(warn).toHaveBeenCalledWith(expect.any(String), expect.any(Error))
    expect(repository.update).not.toHaveBeenCalled()

    // The throttle stayed unset, so the next request retries the write.
    await service.updateLastUsedAt('org', 'user', 'key', new Date(4))
    await flush()

    expect(locks.lock).toHaveBeenCalledTimes(2)
    expect(repository.update).toHaveBeenCalledTimes(1)
  })

  it('uses an existing remote cooldown without issuing a PG update', async () => {
    const { service, repository, locks } = setup()
    locks.lock.mockResolvedValue(false)

    await service.updateLastUsedAt('org', 'user', 'key', new Date(1))
    await service.updateLastUsedAt('org', 'user', 'key', new Date(2))
    await flush()

    expect(locks.lock).toHaveBeenCalledTimes(1)
    expect(repository.update).not.toHaveBeenCalled()
  })
})

describe('ApiKeyService revocation cache invalidation', () => {
  it('tombstones a deleted key before dropping its validation entry', async () => {
    const ops: string[] = []
    const apiKey = { id: 'key-1', keyHash: 'hash-1', organizationId: 'org-1', userId: 'user-1', name: 'key' }
    const manager = { remove: jest.fn().mockResolvedValue(undefined) }
    const repository = { findOne: jest.fn().mockResolvedValue(apiKey), manager }
    const redis = {
      set: jest.fn(async (key: string) => {
        ops.push(`set:${key}`)
        return 'OK'
      }),
      del: jest.fn(async (key: string) => {
        ops.push(`del:${key}`)
        return 1
      }),
    }
    const service = new ApiKeyService(repository as never, {} as never, redis as never, {} as never)

    await service.deleteApiKey('org-1', 'user-1', 'key')

    expect(manager.remove).toHaveBeenCalledWith(apiKey)
    expect(ops).toEqual(['set:api-key:revoked:hash-1', 'del:api-key:validation:hash-1'])
  })
})
