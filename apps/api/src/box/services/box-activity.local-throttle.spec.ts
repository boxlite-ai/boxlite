import { BoxActivityService } from './box-activity.service'

function deferred<T>() {
  let resolve!: (value: T) => void
  const promise = new Promise<T>((done) => {
    resolve = done
  })
  return { promise, resolve }
}

describe('BoxActivityService local pre-throttle', () => {
  afterEach(() => jest.restoreAllMocks())

  function setup() {
    const redis = { zadd: jest.fn().mockResolvedValue(1) }
    const locks = { lock: jest.fn().mockResolvedValue(true) }
    const config = { getOrThrow: jest.fn().mockReturnValue(5) }
    const service = new BoxActivityService(redis as never, {} as never, locks as never, config as never)
    return { service, redis, locks }
  }

  it('suppresses duplicate Redis work for the same box', async () => {
    const { service, redis, locks } = setup()
    await service.updateLastActivityAt('box', new Date(1))
    await service.updateLastActivityAt('box', new Date(2))
    await service.updateLastActivityAt('other', new Date(3))

    expect(locks.lock).toHaveBeenCalledTimes(2)
    expect(redis.zadd).toHaveBeenCalledTimes(2)
  })

  it('coalesces concurrent ordinary activity updates', async () => {
    const { service, redis, locks } = setup()
    const pending = deferred<boolean>()
    locks.lock.mockReturnValue(pending.promise)

    const first = service.updateLastActivityAt('box', new Date(1))
    const second = service.updateLastActivityAt('box', new Date(2))
    await Promise.resolve()
    expect(locks.lock).toHaveBeenCalledTimes(1)

    pending.resolve(true)
    await Promise.all([first, second])
    expect(redis.zadd).toHaveBeenCalledTimes(1)
  })

  it('keeps a signaled caller independent of an ordinary in-flight update', async () => {
    const { service, locks } = setup()
    const pending = deferred<boolean>()
    locks.lock.mockReturnValueOnce(pending.promise).mockResolvedValueOnce(true)

    const ordinary = service.updateLastActivityAt('box', new Date(1))
    await Promise.resolve()
    await service.updateLastActivityAt('box', new Date(2), new AbortController().signal)
    expect(locks.lock).toHaveBeenCalledTimes(2)

    pending.resolve(true)
    await ordinary
  })

  it('does not cache a Redis failure', async () => {
    const { service, locks } = setup()
    locks.lock.mockRejectedValueOnce(new Error('Redis unavailable')).mockResolvedValueOnce(true)

    await expect(service.updateLastActivityAt('box', new Date(1))).rejects.toThrow('Redis unavailable')
    await service.updateLastActivityAt('box', new Date(2))

    expect(locks.lock).toHaveBeenCalledTimes(2)
  })

  it('retries the remote throttle after the local TTL', async () => {
    let now = 1_000
    jest.spyOn(Date, 'now').mockImplementation(() => now)
    const { service, locks } = setup()

    await service.updateLastActivityAt('box', new Date(1))
    now += 4_999
    await service.updateLastActivityAt('box', new Date(2))
    now += 1
    await service.updateLastActivityAt('box', new Date(3))

    expect(locks.lock).toHaveBeenCalledTimes(2)
  })
})
