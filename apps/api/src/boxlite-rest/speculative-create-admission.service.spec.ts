import { SpeculativeCreateAdmissionService } from './speculative-create-admission.service'
import { BoxCreationAdmission } from '../box/enums/box-creation-admission.enum'
import { BoxConflictError } from '../box/errors/box-conflict.error'
import { BoxCreationLimitExceededError } from '../box/errors/box-creation-limit.error'
import { BoxState } from '../box/enums/box-state.enum'
import { BoxEvents } from '../box/constants/box-events.constants'
import { hasNoEffect } from '../common/replay-no-effect'

function makeService() {
  const commerce = { resolveMaxCreatedBoxes: jest.fn().mockResolvedValue(3) }
  const limits = {
    resolve: jest.fn().mockResolvedValue({ maxCpuPerBox: 4, maxMemoryPerBox: 8, maxDiskPerBox: 10 }),
  }
  const quota = {
    enabled: true,
    reserveExisting: jest.fn().mockResolvedValue(undefined),
    releaseExisting: jest.fn().mockResolvedValue(undefined),
    trackCommitted: jest.fn().mockResolvedValue(undefined),
  }
  const admitted = {
    id: 'box-1',
    organizationId: 'org-1',
    state: BoxState.STARTED,
    creationAdmission: BoxCreationAdmission.ADMITTED,
  }
  const repository = {
    transitionCreationAdmission: jest.fn().mockResolvedValue(admitted),
    findOne: jest.fn().mockResolvedValue(admitted),
  }
  const compensation = { request: jest.fn().mockResolvedValue(undefined) }
  const eventEmitter = { emitAsync: jest.fn().mockResolvedValue([]) }
  const redis = { eval: jest.fn().mockResolvedValue([1, 1]), zrem: jest.fn().mockResolvedValue(1) }
  const config = {
    get: jest.fn((key: string) => (key === 'boxCreationSpeculativeCreate.inflightLimit' ? 2 : true)),
  }
  const service = new SpeculativeCreateAdmissionService(
    commerce as any,
    limits as any,
    quota as any,
    repository as any,
    compensation as any,
    config as any,
    eventEmitter as any,
    redis as any,
  )
  const work = {
    maxCreatedBoxes: Promise.resolve(3),
    resourceLimits: Promise.resolve(limits.resolve()),
    done: jest.fn().mockResolvedValue(undefined),
  }
  return { service, commerce, limits, quota, repository, compensation, eventEmitter, redis, work }
}

describe('SpeculativeCreateAdmissionService', () => {
  it('passes the count-only mode only for Stage, without dropping token accounting', async () => {
    const env = jest.replaceProperty(process, 'env', { ...process.env, K_SERVICE: 'boxlite-app-stage-api' })
    try {
      const { service, redis } = makeService()
      redis.eval.mockResolvedValue([1, 2001])
      const work = await service.start({ id: 'org-1' } as any)
      const [, , key, , , mode, token] = redis.eval.mock.calls[0]
      expect(mode).toBe('count-only')
      await work.done()
      expect(redis.zrem).toHaveBeenCalledWith(key, token)
      env.replaceValue({ ...process.env, K_SERVICE: 'boxlite-app-prod-api' })
      redis.eval.mockResolvedValue([0, 2])
      await expect(service.start({ id: 'org-1' } as any)).rejects.toThrow('Too many speculative')
      expect(redis.eval.mock.calls[1][5]).toBe('2')
    } finally {
      env.restore()
    }
  })

  it('marks the in-flight Commerce reads handled before awaiting Redis admission', async () => {
    // A fast-failing Commerce read rejects while the Redis admission below is
    // still in flight. An unhandled rejection here would take the replica
    // down; the no-op catches in start() must cover that window.
    const { service, commerce, limits, redis } = makeService()
    commerce.resolveMaxCreatedBoxes.mockReturnValue(Promise.reject(new Error('commerce unavailable')))
    limits.resolve.mockReturnValue(Promise.reject(new Error('limits unavailable')))
    const gate = new Promise<void>((resolve) => setTimeout(resolve, 20))
    redis.eval.mockImplementation(async () => {
      await gate
      return [1, 1]
    })

    const started = service.start({ id: 'org-1' } as any)
    await gate
    await expect(started).resolves.toMatchObject({
      maxCreatedBoxes: expect.any(Promise),
      resourceLimits: expect.any(Promise),
    })
  })

  it('reserves quota after Runner dispatch and then marks the Box admitted', async () => {
    const { service, quota, repository, eventEmitter, work } = makeService()
    const order: string[] = []
    quota.reserveExisting.mockImplementation(async () => void order.push('reserve'))
    repository.transitionCreationAdmission.mockImplementation(async () => {
      order.push('admit')
      return { id: 'box-1', organizationId: 'org-1', state: BoxState.STARTED }
    })

    await service.finalize({ id: 'box-1', organizationId: 'org-1' }, work, { cpu: 1, mem: 1, disk: 1 })

    expect(order).toEqual(['reserve', 'admit'])
    expect(quota.trackCommitted).toHaveBeenCalledWith('org-1', 'box-1')
    expect(repository.findOne).not.toHaveBeenCalled()
    expect(eventEmitter.emitAsync).toHaveBeenCalledWith(BoxEvents.ADMITTED, expect.anything())
  })

  it('keeps counting after 1000 Boxes without reserving a plan slot for unlimited organizations', async () => {
    const { service, commerce, quota, repository } = makeService()
    const active = new Set(Array.from({ length: 1000 }, (_, i) => `box-${i + 1}`))
    commerce.resolveMaxCreatedBoxes.mockResolvedValue(undefined)
    quota.trackCommitted.mockImplementation(async (_org: string, id: string) => { active.add(id) })
    const box = { id: 'box-1001', organizationId: 'org-1' }
    repository.transitionCreationAdmission.mockResolvedValue({ ...box, creationAdmission: BoxCreationAdmission.ADMITTED })
    const work = await service.start({ id: box.organizationId } as any)
    await service.finalize(box, work, { cpu: 1, mem: 0.25, disk: 4 })
    await work.done()
    expect(quota.reserveExisting).not.toHaveBeenCalled()
    expect(quota.trackCommitted).toHaveBeenCalledTimes(1)
    expect(quota.trackCommitted).toHaveBeenCalledWith('org-1', 'box-1001')
    expect(active.size).toBe(1001)
  })

  it('rejects commercial per-box limits before reserving quota', async () => {
    const { service, quota, work } = makeService()

    await expect(
      service.finalize({ id: 'box-1', organizationId: 'org-1' }, work, { cpu: 8, mem: 1, disk: 1 }),
    ).rejects.toMatchObject({ status: 400, response: { code: 'invalid_argument' } })

    expect(quota.reserveExisting).not.toHaveBeenCalled()
  })

  it('does not release quota or destroy an already admitted Box after a later failure', async () => {
    const { service, quota, repository, compensation, work } = makeService()
    quota.trackCommitted.mockRejectedValue(new Error('Redis unavailable'))

    await expect(
      service.finalize({ id: 'box-1', organizationId: 'org-1' }, work, { cpu: 1, mem: 1, disk: 1 }),
    ).rejects.toThrow('Redis unavailable')
    repository.transitionCreationAdmission.mockRejectedValue(new BoxConflictError())
    await service.reject({ id: 'box-1', organizationId: 'org-1' }, new Error('later failure'))

    expect(quota.releaseExisting).not.toHaveBeenCalled()
    expect(compensation.request).not.toHaveBeenCalled()
  })

  it('retains quota when the admission UPDATE outcome is unknown', async () => {
    const { service, quota, repository, compensation, work } = makeService()
    repository.transitionCreationAdmission.mockRejectedValue(new Error('commit outcome unknown'))

    await expect(
      service.finalize({ id: 'box-1', organizationId: 'org-1' }, work, { cpu: 1, mem: 1, disk: 1 }),
    ).rejects.toThrow('commit outcome unknown')
    await service.reject({ id: 'box-1', organizationId: 'org-1' }, new Error('unknown outcome'))

    expect(quota.releaseExisting).not.toHaveBeenCalled()
    expect(compensation.request).not.toHaveBeenCalled()
  })

  /**
   * A transaction that hangs past the commit deadline leaves its outcome
   * unknown: the answer is the unavailable error (not a safe-to-replay
   * rejection), and the reservation stays for reconciliation because the
   * transition may still commit ADMITTED behind it.
   */
  it('answers with the unknown-commit error and keeps the reservation when the ADMITTED transaction hangs', async () => {
    jest.useFakeTimers()
    try {
      const { service, quota, repository, compensation, work } = makeService()
      // The decision transaction never answers; reject()'s own transition
      // races the same unknown commit and lands on the conflict path, whose
      // ADMITTED observation keeps the quota.
      repository.transitionCreationAdmission
        .mockReturnValueOnce(new Promise(() => undefined))
        .mockRejectedValueOnce(new BoxConflictError())

      const finalizing = service.finalize({ id: 'box-1', organizationId: 'org-1' }, work, { cpu: 1, mem: 1, disk: 1 })
      const assertion = expect(finalizing).rejects.toThrow('Box creation admission commit outcome is unknown')
      await jest.advanceTimersByTimeAsync(10_000)
      await assertion
      expect(quota.trackCommitted).not.toHaveBeenCalled()

      await service.reject({ id: 'box-1', organizationId: 'org-1' }, new Error('unknown outcome'))
      expect(quota.releaseExisting).not.toHaveBeenCalled()
      expect(compensation.request).not.toHaveBeenCalled()
    } finally {
      jest.useRealTimers()
    }
  })

  it('returns the admitted Box when the transition lands within the commit deadline', async () => {
    const { service, repository, work } = makeService()
    repository.transitionCreationAdmission.mockImplementation(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
      return { id: 'box-1', organizationId: 'org-1', creationAdmission: BoxCreationAdmission.ADMITTED }
    })

    await expect(
      service.finalize({ id: 'box-1', organizationId: 'org-1' }, work, { cpu: 1, mem: 1, disk: 1 }),
    ).resolves.toMatchObject({ creationAdmission: BoxCreationAdmission.ADMITTED })
  })

  it('aborts deferred admission after startup fails without reserving or committing', async () => {
    const { service, quota, repository } = makeService()
    const controller = new AbortController()
    let resolveLimits!: (value: any) => void
    const work = {
      maxCreatedBoxes: Promise.resolve(3),
      resourceLimits: new Promise<any>((resolve) => (resolveLimits = resolve)),
      done: jest.fn(),
    }
    const finalizing = service.finalize(
      { id: 'box-1', organizationId: 'org-1' },
      work,
      { cpu: 1, mem: 1, disk: 1 },
      controller.signal,
    )
    controller.abort(new Error('startup failed'))
    resolveLimits({ maxCpuPerBox: 4, maxMemoryPerBox: 8, maxDiskPerBox: 10 })

    await expect(finalizing).rejects.toThrow('startup failed')
    expect(quota.reserveExisting).not.toHaveBeenCalled()
    expect(repository.transitionCreationAdmission).not.toHaveBeenCalled()
  })

  it('rejects promptly on abort without waiting for slow Commerce reads', async () => {
    const { service, quota, repository } = makeService()
    const controller = new AbortController()
    // Neither read ever settles: a startup failure must not wait on Commerce.
    const work = {
      maxCreatedBoxes: new Promise<number | undefined>(() => undefined),
      resourceLimits: new Promise<any>(() => undefined),
      done: jest.fn(),
    }
    const finalizing = service.finalize(
      { id: 'box-1', organizationId: 'org-1' },
      work,
      { cpu: 1, mem: 1, disk: 1 },
      controller.signal,
    )
    controller.abort(new Error('startup failed'))

    await expect(
      Promise.race([
        finalizing.then(
          () => 'resolved',
          (error) => (error as Error).message,
        ),
        new Promise((resolve) => setTimeout(() => resolve('timed out waiting for Commerce'), 250)),
      ]),
    ).resolves.toBe('startup failed')
    expect(quota.reserveExisting).not.toHaveBeenCalled()
    expect(repository.transitionCreationAdmission).not.toHaveBeenCalled()
  })

  it('detaches the abort listener when the Commerce reads reject first', async () => {
    const { service, quota } = makeService()
    const controller = new AbortController()
    const removeEventListener = jest.spyOn(controller.signal, 'removeEventListener')
    const work = {
      maxCreatedBoxes: Promise.resolve(3),
      resourceLimits: Promise.reject(new Error('commerce unavailable')),
      done: jest.fn(),
    }

    await expect(
      service.finalize({ id: 'box-1', organizationId: 'org-1' }, work, { cpu: 1, mem: 1, disk: 1 }, controller.signal),
    ).rejects.toThrow('commerce unavailable')
    expect(removeEventListener).toHaveBeenCalledWith('abort', expect.any(Function))
    expect(quota.reserveExisting).not.toHaveBeenCalled()
  })

  it('removes the no-effect replay marker from a post-dispatch quota rejection', async () => {
    const { service, quota, work } = makeService()
    quota.reserveExisting.mockRejectedValue(new BoxCreationLimitExceededError(3, 3))

    const error = await service
      .finalize({ id: 'box-1', organizationId: 'org-1' }, work, { cpu: 1, mem: 1, disk: 1 })
      .catch((failure) => failure)

    expect(error.getStatus()).toBe(429)
    expect(hasNoEffect(error)).toBe(false)
  })

  it('persists rejection and schedules compensation', async () => {
    const { service, quota, repository, compensation } = makeService()

    await service.reject({ id: 'box-1', organizationId: 'org-1' }, new Error('quota'))

    expect(repository.transitionCreationAdmission).toHaveBeenCalledWith(
      'box-1',
      BoxCreationAdmission.PENDING,
      BoxCreationAdmission.REJECTED,
      'Error: quota',
    )
    expect(quota.releaseExisting).toHaveBeenCalledWith('org-1', 'box-1')
    expect(compensation.request).toHaveBeenCalledWith('box-1')
  })

  it('releases the in-flight token once and coalesces duplicate done calls', async () => {
    const { service, redis } = makeService()

    const work = await service.start({ id: 'org-1' } as any)
    await work.done()
    await work.done()

    expect(redis.eval).toHaveBeenCalledTimes(1)
    expect(redis.zrem).toHaveBeenCalledTimes(1)
  })

  it('rejects excess in-flight work before the caller creates a Box', async () => {
    const { service, redis } = makeService()
    redis.eval.mockResolvedValue([0, 2])

    await expect(service.start({ id: 'org-1' } as any)).rejects.toMatchObject({ status: 503 })
  })

  /**
   * The acquire EVAL has no client command deadline: a connected-but-silent
   * Redis never rejects it, and its outcome is unknown — the token may have
   * been admitted server-side. The deadline answers the unavailable error and
   * schedules the stale-token cleanup so an unknown admission cannot hold a
   * slot past the sorted set's staleness window.
   */
  it('schedules stale-token cleanup when a silent Redis stalls the acquire EVAL', async () => {
    jest.useFakeTimers()
    try {
      const { service, redis } = makeService()
      redis.eval.mockReturnValue(new Promise(() => undefined))

      const started = service.start({ id: 'org-1' } as any)
      const assertion = expect(started).rejects.toMatchObject({ status: 503 })
      await jest.advanceTimersByTimeAsync(1_000)

      await assertion
      expect(redis.zrem).toHaveBeenCalledWith('box:speculative-inflight:{org-1}', expect.any(String))
    } finally {
      jest.useRealTimers()
    }
  })

  /**
   * The controller awaits done() in its finally before answering the create,
   * so a release ZREM a silent Redis never resolves must not withhold the
   * response: the deadline answers the same logged release failure the error
   * path does, and the token still expires from the sorted set during later
   * admission.
   */
  it('resolves done() on the deadline when a silent Redis stalls the release ZREM', async () => {
    jest.useFakeTimers()
    try {
      const { service, redis } = makeService()
      const warn = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)
      redis.zrem.mockReturnValue(new Promise(() => undefined))

      const work = await service.start({ id: 'org-1' } as any)
      const released = work.done()
      await jest.advanceTimersByTimeAsync(1_000)

      await expect(released).resolves.toBeUndefined()
      expect(warn).toHaveBeenCalledWith(expect.stringContaining('Failed to release speculative in-flight reservation'))
    } finally {
      jest.useRealTimers()
    }
  })
})
