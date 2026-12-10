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
    const redis = { zadd: jest.fn().mockResolvedValue(1), pttl: jest.fn().mockResolvedValue(-2) }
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

  it('arms the local window with only the lease remaining life when the lease is not acquired', async () => {
    let now = 1_000
    jest.spyOn(Date, 'now').mockImplementation(() => now)
    const { service, redis, locks } = setup()
    locks.lock.mockResolvedValue(false)
    redis.pttl.mockResolvedValue(3_000)

    await service.updateLastActivityAt('box', new Date(1))
    // The holder's lease outlives the update by 3s: a heartbeat within that
    // remaining window is suppressed locally instead of racing the holder —
    // without opening a fresh full TTL window on top of it.
    now += 2_999
    await service.updateLastActivityAt('box', new Date(2))
    // Past the holder's expiry the throttle retries the remote path.
    now += 2
    await service.updateLastActivityAt('box', new Date(3))

    expect(redis.pttl).toHaveBeenCalledTimes(2)
    expect(locks.lock).toHaveBeenCalledTimes(2)
    expect(redis.zadd).not.toHaveBeenCalled()
  })

  it('arms nothing locally when the lease is not acquired and the lock key is gone', async () => {
    const { service, redis, locks } = setup()
    locks.lock.mockResolvedValue(false)
    redis.pttl.mockResolvedValue(-2)

    await service.updateLastActivityAt('box', new Date(1))
    await service.updateLastActivityAt('box', new Date(2))

    // A missing lease has no remaining window to stand in for: the local
    // throttle stays un-armed and every update stays retryable.
    expect(redis.pttl).toHaveBeenCalledTimes(2)
    expect(locks.lock).toHaveBeenCalledTimes(2)
    expect(redis.zadd).not.toHaveBeenCalled()
  })

  it('keeps a rejected PTTL read from failing the heartbeat or arming a window', async () => {
    const { service, redis, locks } = setup()
    locks.lock.mockResolvedValue(false)
    redis.pttl.mockRejectedValue(new Error('connection lost'))

    // A throttle miss is a successful update: a failed PTTL refinement must
    // not surface as a rejection, and it must not arm a local window.
    await service.updateLastActivityAt('box', new Date(1))

    // The window stayed un-armed, so the next heartbeat retries the remote
    // path instead of being suppressed by a window anchored to nothing.
    await service.updateLastActivityAt('box', new Date(2))

    expect(redis.pttl).toHaveBeenCalledTimes(2)
    expect(locks.lock).toHaveBeenCalledTimes(2)
    expect(redis.zadd).not.toHaveBeenCalled()
  })

  it('answers the heartbeat when the PTTL read hangs past its deadline', async () => {
    jest.useFakeTimers()
    try {
      const { service, redis, locks } = setup()
      locks.lock.mockResolvedValue(false)
      redis.pttl.mockReturnValue(new Promise(() => undefined))

      // A silent Redis never rejects its PTTL: the deadline converts the hung
      // read into the same "arm nothing" answer, and the singleflight entry
      // settles instead of wedging every later heartbeat for the box.
      const heartbeat = service.updateLastActivityAt('box', new Date(1))
      const assertion = expect(heartbeat).resolves.toBeUndefined()
      await jest.advanceTimersByTimeAsync(500)
      await assertion

      // The entry settled, so the next heartbeat starts a fresh attempt
      // instead of joining a permanently pending one.
      redis.pttl.mockResolvedValue(-2)
      await service.updateLastActivityAt('box', new Date(2))
      expect(locks.lock).toHaveBeenCalledTimes(2)
    } finally {
      jest.useRealTimers()
    }
  })

  it('arms the local window up to the lease deadline once the coalesced write lands', async () => {
    const { service, redis, locks } = setup()
    const pending = deferred<boolean>()
    locks.lock.mockReturnValueOnce(pending.promise)

    const first = service.updateLastActivityAt('box', new Date(1))
    const joiner = service.updateLastActivityAt('box', new Date(2))
    await Promise.resolve()
    expect(locks.lock).toHaveBeenCalledTimes(1)

    pending.resolve(true)
    await Promise.all([first, joiner])

    // The window is capped by the lease deadline the write stood in for, so
    // the next heartbeat within it is suppressed locally without another
    // throttle lease or write.
    await service.updateLastActivityAt('box', new Date(3))
    expect(locks.lock).toHaveBeenCalledTimes(1)
    expect(redis.zadd).toHaveBeenCalledTimes(1)
  })

  it('skips the local throttle and the throttle lease when the configured TTL is zero', async () => {
    const redis = { zadd: jest.fn().mockResolvedValue(1) }
    const locks = { lock: jest.fn().mockResolvedValue(true) }
    const config = { getOrThrow: jest.fn().mockReturnValue(0) }
    const service = new BoxActivityService(redis as never, {} as never, locks as never, config as never)

    await service.updateLastActivityAt('box', new Date(1))
    await service.updateLastActivityAt('box', new Date(2))

    // Every update proceeds to the remote path; a zero-second Redis lease is
    // invalid, so throttling is bypassed outright.
    expect(redis.zadd).toHaveBeenCalledTimes(2)
    expect(locks.lock).not.toHaveBeenCalled()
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

  it('does not arm the local window after the throttle lease has expired', async () => {
    let now = 1_000
    jest.spyOn(Date, 'now').mockImplementation(() => now)
    const { service, redis, locks } = setup()
    const pending = deferred<boolean>()
    locks.lock.mockReturnValueOnce(pending.promise)

    const slow = service.updateLastActivityAt('box', new Date(now))
    // Let the deferred loader start its lock attempt before advancing time.
    await Promise.resolve()
    // The lock and buffer write take longer than the 5s lease: by the time
    // the write lands, the lease it stood in for is already gone.
    now += 6_000
    pending.resolve(true)
    await slow

    // Arming here would suppress updates past the auto-stop margin, so the
    // window is skipped and the next heartbeat pays the remote path again.
    await service.updateLastActivityAt('box', new Date(now))
    expect(locks.lock).toHaveBeenCalledTimes(2)
    expect(redis.zadd).toHaveBeenCalledTimes(2)
  })
})
