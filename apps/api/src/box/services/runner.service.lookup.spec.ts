/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { NotFoundException } from '@nestjs/common'
import { boxApiFailure } from '../../../test/http-failure'
import { RunnerController } from '../controllers/runner.controller'
import { Box } from '../entities/box.entity'
import type { BoxRepository } from '../repositories/box.repository'
import { RunnerService } from './runner.service'
import { RunnerState } from '../enums/runner-state.enum'
import { MIGRATION_CAPABILITY } from '../utils/runner-migration'

describe('RunnerService lookup caching', () => {
  function makeService(capabilityCache?: { invalidate: jest.Mock }) {
    const runner = { id: 'runner-1', apiVersion: '2', state: 'ready', availabilityScore: 50 }
    const runnerRepository = {
      findOne: jest.fn().mockResolvedValue(runner),
      findOneOrFail: jest.fn().mockResolvedValue(runner),
      find: jest.fn(),
      update: jest.fn().mockResolvedValue({ affected: 1 }),
    }
    const queryCache = { remove: jest.fn().mockResolvedValue(undefined) }
    const service = new RunnerService(
      runnerRepository as any,
      {} as any,
      {} as any,
      {} as any,
      { getOrThrow: jest.fn().mockReturnValue(1) } as any,
      {} as any,
      {} as any,
      { queryResultCache: queryCache } as any,
      {} as any,
    )
    if (capabilityCache) (service as any).capabilityCache = capabilityCache
    return { service, runner, runnerRepository, queryCache }
  }

  it('retires the capability cache alongside the runner snapshot', () => {
    const capabilityCache = { invalidate: jest.fn() }
    const { service } = makeService(capabilityCache)

    service.invalidateRunnerCache('runner-1')

    expect(capabilityCache.invalidate).toHaveBeenCalledWith('runner-1')
  })

  it('coalesces cold reads, reuses the local snapshot and returns independent entities', async () => {
    const { service, runner, runnerRepository } = makeService()
    let release!: (value: typeof runner) => void
    runnerRepository.findOne.mockReturnValue(new Promise((resolve) => (release = resolve)))

    const first = service.findOne('runner-1')
    const second = service.findOne('runner-1')
    await Promise.resolve()
    expect(runnerRepository.findOne).toHaveBeenCalledTimes(1)
    release(runner)
    const [left, right] = await Promise.all([first, second])
    const third = await service.findOne('runner-1')

    expect(runnerRepository.findOne).toHaveBeenCalledTimes(1)
    expect(left).toEqual(runner)
    expect(left).not.toBe(right)
    expect(third).not.toBe(left)
  })

  it('revalidates after the five-second local TTL', async () => {
    const { service, runnerRepository } = makeService()
    const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
    try {
      await service.findOne('runner-1')
      now.mockReturnValue(7_000)
      await service.findOne('runner-1')
      expect(runnerRepository.findOne).toHaveBeenCalledTimes(2)
    } finally {
      now.mockRestore()
    }
  })

  it('serves repeated apiVersion reads from the process-local layer without a repository query', async () => {
    const { service, runnerRepository } = makeService()

    await expect(service.getRunnerApiVersion('runner-1')).resolves.toBe('2')
    await expect(service.getRunnerApiVersion('runner-1')).resolves.toBe('2')

    // The one-hour process-local layer answers the hot path; the shared
    // query-result cache absorbs the cold read behind it.
    expect(runnerRepository.findOneOrFail).toHaveBeenCalledTimes(1)
  })

  it('does not let an invalidated in-flight apiVersion read repopulate the stale version', async () => {
    const { service, runner, runnerRepository } = makeService()
    const releases: Array<(value: typeof runner) => void> = []
    runnerRepository.findOneOrFail.mockImplementation(
      () => new Promise<typeof runner>((resolve) => releases.push(resolve)),
    )

    const staleRead = service.getRunnerApiVersion('runner-1')
    await Promise.resolve()
    expect(runnerRepository.findOneOrFail).toHaveBeenCalledTimes(1)

    // A version-changing writer invalidates while the first read is in
    // flight; a caller arriving after it must open its own query.
    service.invalidateRunnerCache('runner-1', true)
    const freshRead = service.getRunnerApiVersion('runner-1')
    await Promise.resolve()
    expect(runnerRepository.findOneOrFail).toHaveBeenCalledTimes(2)

    // The fresh lane completes first and fills the local entry; the stale
    // lane lands last and must not overwrite it with the old version.
    releases[1]({ ...runner, apiVersion: '3' })
    releases[0](runner)
    await Promise.all([staleRead, freshRead])

    await expect(service.getRunnerApiVersion('runner-1')).resolves.toBe('3')
    expect(runnerRepository.findOneOrFail).toHaveBeenCalledTimes(2)
  })

  it('still clears the shared apiVersion key only when the update carries a version', async () => {
    const { service, queryCache } = makeService()

    await (service as any).updateRunner('runner-1', { state: 'ready' })
    expect(queryCache.remove).toHaveBeenCalledWith(['runner:lookup:by-id:runner-1'])

    await (service as any).updateRunner('runner-1', { apiVersion: '3' })
    expect(queryCache.remove).toHaveBeenCalledWith(['runner:lookup:by-id:runner-1', 'runner:apiVersion:runner-1'])
  })

  it('does not let an invalidated in-flight lookup repopulate the stale snapshot', async () => {
    const { service, runner, runnerRepository } = makeService()
    const releases: Array<(value: typeof runner) => void> = []
    runnerRepository.findOne.mockImplementation(() => new Promise<typeof runner>((resolve) => releases.push(resolve)))

    const staleRead = service.findOne('runner-1')
    await Promise.resolve()
    expect(runnerRepository.findOne).toHaveBeenCalledTimes(1)

    // A writer invalidates while the first lookup is still in flight; a caller
    // arriving after it must open its own query, not join the stale lane.
    service.invalidateRunnerCache('runner-1')
    const freshRead = service.findOne('runner-1')
    await Promise.resolve()
    expect(runnerRepository.findOne).toHaveBeenCalledTimes(2)

    // The fresh lane completes first; the stale lane lands last and must not
    // overwrite the local entry with its pre-invalidation row.
    releases[1]({ ...runner, state: 'busy' })
    releases[0](runner)
    await Promise.all([staleRead, freshRead])

    const after = await service.findOne('runner-1')
    expect(runnerRepository.findOne).toHaveBeenCalledTimes(2)
    expect(after?.state).toBe('busy')
  })

  it('keeps the update alive and logs when the shared cache removal fails', async () => {
    const { service, queryCache } = makeService()
    queryCache.remove.mockRejectedValue(new Error('cache backend down'))
    const warn = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

    await expect((service as any).updateRunner('runner-1', { state: 'busy' })).resolves.toEqual({ affected: 1 })
    await Promise.resolve()

    expect(warn).toHaveBeenCalledWith(expect.stringContaining('Failed to invalidate runner lookup cache for runner-1'))
    warn.mockRestore()
  })

  it('invalidates the local caches even when TypeORM query caching is disabled', async () => {
    const runner = { id: 'runner-1', apiVersion: '2', state: 'ready' }
    const runnerRepository = {
      findOne: jest.fn(async () => ({ ...runner, state: 'busy' })),
      findOneOrFail: jest.fn(async () => ({ ...runner, state: 'busy' })),
      update: jest.fn().mockResolvedValue({ affected: 1 }),
    }
    const service = new RunnerService(
      runnerRepository as any,
      {} as any,
      {} as any,
      {} as any,
      { getOrThrow: jest.fn().mockReturnValue(1) } as any,
      {} as any,
      {} as any,
      {} as any, // no queryResultCache: TypeORM caching disabled
      {} as any,
    )

    await service.findOne('runner-1')
    await (service as any).updateRunner('runner-1', { state: 'busy' })

    const after = await service.findOne('runner-1')
    expect(runnerRepository.findOne).toHaveBeenCalledTimes(2)
    expect(after?.state).toBe('busy')
  })

  it('invalidates through the decommission guard with the same apiVersion rule', async () => {
    const { service, runnerRepository, queryCache } = makeService()
    await service.getRunnerApiVersion('runner-1')

    const changed = await (service as any).updateRunnerUnlessDecommissioned('runner-1', { apiVersion: '3' })

    expect(changed).toBe(true)
    expect(queryCache.remove).toHaveBeenCalledWith(['runner:lookup:by-id:runner-1', 'runner:apiVersion:runner-1'])
    await service.getRunnerApiVersion('runner-1')
    expect(runnerRepository.findOneOrFail).toHaveBeenCalledTimes(2)
  })

  it('invalidates local and shared apiVersion caches when the version changes', async () => {
    const { service, runnerRepository, queryCache } = makeService()
    await service.getRunnerApiVersion('runner-1')

    await (service as any).updateRunner('runner-1', { apiVersion: '3' })
    await service.getRunnerApiVersion('runner-1')

    expect(queryCache.remove).toHaveBeenCalledWith(['runner:lookup:by-id:runner-1', 'runner:apiVersion:runner-1'])
    expect(runnerRepository.findOneOrFail).toHaveBeenCalledTimes(2)
  })

  it('coalesces identical available-runner reads and caches non-empty results', async () => {
    const { service, runner, runnerRepository } = makeService()
    let release!: (value: (typeof runner)[]) => void
    runnerRepository.find.mockReturnValue(new Promise<(typeof runner)[]>((resolve) => (release = resolve)))

    const first = service.findAvailableRunners({})
    const second = service.findAvailableRunners({})
    await Promise.resolve()
    release([runner])
    const [left, right] = await Promise.all([first, second])
    const cached = await service.findAvailableRunners({})

    expect(runnerRepository.find).toHaveBeenCalledTimes(1)
    expect(left[0]).not.toBe(right[0])
    expect(cached[0]).not.toBe(left[0])
  })

  it('keeps ordinary placement at ten and lets migration probe every compatible target', async () => {
    const { service, runner, runnerRepository } = makeService()
    const eligible = { ...runner, capabilities: [MIGRATION_CAPABILITY] }
    const small = Array.from({ length: 10 }, (_, i) => ({ ...eligible, id: `small-${i}`, cpu: 2 }))
    const large = { ...eligible, id: 'large', cpu: 8, availabilityScore: 20 }
    runnerRepository.find.mockResolvedValue([...small, large])

    const [all, migrating, roomy] = await Promise.all([
      service.findAvailableRunners({ accepts: (candidate) => candidate.cpu >= 2 }),
      service.findAvailableRunners({ requiredCapability: MIGRATION_CAPABILITY, accepts: (r) => r.cpu >= 2 }),
      service.findAvailableRunners({ accepts: (candidate) => candidate.cpu >= 8 }),
    ])

    expect(all).toEqual(small)
    expect(migrating).toEqual([...small, large])
    expect(roomy).toEqual([large])
    expect(await service.findAvailableRunners({ accepts: (candidate) => candidate.cpu >= 16 })).toEqual([])
  })

  it('expires available-runner results after two seconds', async () => {
    const { service, runner, runnerRepository } = makeService()
    runnerRepository.find.mockResolvedValue([runner])
    const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
    try {
      await service.findAvailableRunners({})
      now.mockReturnValue(2_999)
      await service.findAvailableRunners({})
      expect(runnerRepository.find).toHaveBeenCalledTimes(1)

      now.mockReturnValue(3_000)
      await service.findAvailableRunners({})
      expect(runnerRepository.find).toHaveBeenCalledTimes(2)
    } finally {
      now.mockRestore()
    }
  })

  it('does not cache an empty available-runner result', async () => {
    const { service, runnerRepository } = makeService()
    runnerRepository.find.mockResolvedValue([])

    await service.findAvailableRunners({})
    await service.findAvailableRunners({})

    expect(runnerRepository.find).toHaveBeenCalledTimes(2)
  })

  it('invalidates candidates after eligibility writes but not score-only writes', async () => {
    const { service, runner, runnerRepository } = makeService()
    runnerRepository.find.mockResolvedValue([runner])

    await service.findAvailableRunners({})
    await (service as any).updateRunner(runner.id, { availabilityScore: 0 })
    await service.findAvailableRunners({})
    expect(runnerRepository.find).toHaveBeenCalledTimes(1)

    await (service as any).updateRunner(runner.id, { state: 'busy' })
    await service.findAvailableRunners({})
    expect(runnerRepository.find).toHaveBeenCalledTimes(2)
  })

  it('does not repopulate candidates from a pre-invalidation read', async () => {
    const { service, runner, runnerRepository } = makeService()
    const releases: Array<(value: (typeof runner)[]) => void> = []
    runnerRepository.find.mockImplementation(() => new Promise<(typeof runner)[]>((resolve) => releases.push(resolve)))

    const staleRead = service.findAvailableRunners({})
    await Promise.resolve()
    await (service as any).updateRunner(runner.id, { state: 'busy' })
    const freshRead = service.findAvailableRunners({})
    await Promise.resolve()
    expect(runnerRepository.find).toHaveBeenCalledTimes(2)

    releases[1]([{ ...runner, availabilityScore: 90 }])
    releases[0]([runner])
    await Promise.all([staleRead, freshRead])
    const cached = await service.findAvailableRunners({})

    expect(runnerRepository.find).toHaveBeenCalledTimes(2)
    expect(cached[0].availabilityScore).toBe(90)
  })
})

describe('RunnerService scheduling status and the local lookup cache', () => {
  // The transactional findOne serves a fresh snapshot whose scheduling state is
  // the test's stand-in for database truth, so a stale local cache entry can
  // only be detected by reading through the transaction instead of the cache.
  function makeCachingService(boxCount = 0) {
    const dbState = { unschedulable: false, draining: false }
    const makeRunner = () => ({
      id: 'runner-1',
      apiVersion: '2',
      state: 'ready',
      unschedulable: dbState.unschedulable,
      draining: dbState.draining,
    })
    const runnerRepository = {
      findOne: jest.fn(async () => makeRunner()),
      findOneOrFail: jest.fn(async () => makeRunner()),
      save: jest.fn(async (runner: unknown) => runner),
      update: jest.fn().mockResolvedValue({ affected: 1 }),
    }
    const queryCache = { remove: jest.fn().mockResolvedValue(undefined) }
    const entityManager = {
      count: jest.fn(async (entity: unknown) => (entity === Box ? boxCount : 0)),
      delete: jest.fn().mockResolvedValue(undefined),
      findOne: jest.fn(async () => makeRunner()),
      save: jest.fn(async (_entity: unknown, runner: unknown) => runner),
    }
    const dataSource = {
      queryResultCache: queryCache,
      transaction: jest.fn(async (work: (em: typeof entityManager) => Promise<unknown>) => work(entityManager)),
    }
    const service = new RunnerService(
      runnerRepository as any,
      {} as any,
      { count: async () => boxCount } as BoxRepository,
      {} as any,
      { getOrThrow: jest.fn().mockReturnValue(1) } as any,
      {} as any,
      { emitAsync: jest.fn().mockResolvedValue(undefined) } as any,
      dataSource as any,
      {} as any,
    )
    return { service, dbState, runnerRepository, queryCache, entityManager, dataSource }
  }

  it('writes the fresh transactional row instead of saving a stale local snapshot', async () => {
    const { service, dbState, entityManager, runnerRepository } = makeCachingService()
    // The three-second L1 holds a pre-reassignment snapshot; only the database
    // knows the runner is draining again.
    ;(service as any).runnerLookupCache.set('runner-1', {
      id: 'runner-1',
      apiVersion: '2',
      state: 'ready',
      unschedulable: false,
      draining: false,
    })
    dbState.draining = true

    const updated = await service.updateSchedulingStatus('runner-1', true)

    expect(entityManager.findOne).toHaveBeenCalledWith(
      expect.anything(),
      expect.objectContaining({ where: { id: 'runner-1' }, lock: { mode: 'pessimistic_write' } }),
    )
    // The whole entity is saved, so the stale L1 fields would have been written
    // back over the newer draining flag if the snapshot had come from the cache.
    expect(entityManager.save).toHaveBeenCalledWith(
      expect.anything(),
      expect.objectContaining({
        unschedulable: true,
        draining: true,
      }),
    )
    expect(updated.unschedulable).toBe(true)
    expect(runnerRepository.findOne).not.toHaveBeenCalled()
    expect(runnerRepository.save).not.toHaveBeenCalled()
  })

  it('invalidates the local snapshot after the transactional update', async () => {
    const { service, dbState, runnerRepository } = makeCachingService()
    ;(service as any).runnerLookupCache.set('runner-1', {
      id: 'runner-1',
      apiVersion: '2',
      state: 'ready',
      unschedulable: false,
      draining: false,
    })
    dbState.unschedulable = true

    await service.updateSchedulingStatus('runner-1', true)

    const after = await service.findOne('runner-1')
    expect(runnerRepository.findOne).toHaveBeenCalledTimes(1)
    expect(after?.unschedulable).toBe(true)
  })

  it('does not reject remove() with the stale scheduling snapshot after marking the runner unschedulable', async () => {
    const { service, dbState } = makeCachingService()

    await service.findOne('runner-1')
    dbState.unschedulable = true
    await service.updateSchedulingStatus('runner-1', true)

    await expect(service.remove('runner-1')).resolves.toBeUndefined()
  })

  it.each(['enabled', 'assigned'])('rejects deletion if the locked Runner is newly %s', async (change) => {
    const { service, dbState, entityManager } = makeCachingService()
    dbState.unschedulable = true
    if (change === 'enabled') {
      const snapshot = await entityManager.findOne()
      entityManager.findOne.mockResolvedValueOnce({ ...snapshot, unschedulable: false })
    } else {
      entityManager.count.mockImplementation(async (entity) => (entity === Box ? 1 : 0))
    }
    await expect(service.remove('runner-1')).rejects.toMatchObject({ status: 428 })
    expect(entityManager.delete).not.toHaveBeenCalled()
  })

  it('reports attached Boxes as a Runner state conflict', async () => {
    const { service, dbState } = makeCachingService(1)
    dbState.unschedulable = true
    expect(await boxApiFailure(service.remove('runner-1'))).toMatchObject({
      status: 428,
      response: { code: 'invalid_state' },
    })
  })

  // The delete precondition must read the database, not the three-second L1:
  // another replica's unschedulable write within that window is invisible to
  // the cache, and deleting on the stale answer would break the safety rule.
  it('reads the delete precondition uncached so a stale entry cannot bypass the 428 guard', async () => {
    const { service, dbState, entityManager } = makeCachingService()
    ;(service as any).runnerLookupCache.set('runner-1', {
      id: 'runner-1',
      apiVersion: '2',
      state: 'ready',
      unschedulable: true,
      draining: false,
    })
    dbState.unschedulable = false

    expect(await boxApiFailure(service.remove('runner-1'))).toMatchObject({
      status: 428,
      response: { code: 'invalid_state' },
    })
    expect(entityManager.findOne).toHaveBeenCalledWith(expect.anything(), {
      where: { id: 'runner-1' },
      lock: { mode: 'pessimistic_write' },
    })
  })
})

// Every healthy heartbeat writes `state: READY` over the same value; treating
// the field's presence as a change would clear the 1s candidate cache (and
// bump its generation) once per heartbeat per instance, which is the cache the
// selection exists to use.
describe('RunnerService heartbeat candidate-cache invalidation', () => {
  function makeHeartbeatService(overrides: Record<string, unknown> = {}) {
    const runner = {
      id: 'runner-1',
      state: RunnerState.READY,
      supportsPrivileged: false,
      nestedVirtualizationEnabled: false,
      capabilities: null,
      ...overrides,
    }
    const runnerRepository = {
      findOne: jest.fn().mockResolvedValue(runner),
      findOneOrFail: jest.fn().mockResolvedValue(runner),
      update: jest.fn().mockResolvedValue({ affected: 1 }),
      find: jest.fn().mockResolvedValue([{ ...runner }]),
    }
    const service = new RunnerService(
      runnerRepository as any,
      {} as any,
      {} as any,
      {} as any,
      { getOrThrow: jest.fn().mockReturnValue(1) } as any,
      {} as any,
      { emit: jest.fn() } as any,
      { queryResultCache: undefined } as any,
      {} as any,
    )
    return { service, runnerRepository }
  }

  it('keeps the candidate cache across consecutive identical healthy heartbeats', async () => {
    const { service, runnerRepository } = makeHeartbeatService()

    await service.findAvailableRunners({})
    await service.updateRunnerHealth('runner-1')
    await service.updateRunnerHealth('runner-1')
    await service.findAvailableRunners({})

    expect(runnerRepository.find).toHaveBeenCalledTimes(1)
    // Identical healthy heartbeats leave the selection snapshot alone: the
    // candidate query runs once for the whole flow. The first heartbeat reads
    // the write-through-warm lookup layer locally; its own write invalidates
    // that layer, so the second heartbeat re-reads exactly once and the layer
    // ends invalidated (the next read must see the post-write row).
    expect(runnerRepository.findOne).toHaveBeenCalledTimes(1)
  })

  it('clears the candidates when a heartbeat changes a selection field', async () => {
    const { service, runnerRepository } = makeHeartbeatService()

    await service.findAvailableRunners({})
    await service.updateRunnerHealth('runner-1', undefined, undefined, undefined, [
      { serviceName: 'redis', healthy: false },
    ])
    await service.findAvailableRunners({})

    expect(runnerRepository.find).toHaveBeenCalledTimes(2)
  })

  it('clears the candidates when a heartbeat changes cpuFingerprint', async () => {
    const { service, runnerRepository } = makeHeartbeatService()

    await service.findAvailableRunners({ requiredCpuFingerprint: 'fp-1' })
    await service.updateRunnerHealth('runner-1', undefined, undefined, undefined, undefined, undefined, 'dev', false, {
      cpuModel: 'Intel Xeon',
      cpuFingerprint: 'fp-1',
    })
    await service.findAvailableRunners({ requiredCpuFingerprint: 'fp-1' })

    expect(runnerRepository.find).toHaveBeenCalledTimes(2)
  })

  it('clears the candidates when a heartbeat changes only cpuFingerprint', async () => {
    const { service, runnerRepository } = makeHeartbeatService({
      cpuModel: 'Intel Xeon',
      cpuFingerprint: 'fp-1',
    })

    await service.findAvailableRunners({ requiredCpuFingerprint: 'fp-1' })
    await service.updateRunnerHealth('runner-1', undefined, undefined, undefined, undefined, undefined, 'dev', false, {
      cpuModel: 'Intel Xeon',
      cpuFingerprint: 'fp-2',
    })
    await service.findAvailableRunners({ requiredCpuFingerprint: 'fp-1' })

    expect(runnerRepository.find).toHaveBeenCalledTimes(2)
  })
})

// The admin full read is uncached on purpose: the lookup cache's window would
// otherwise answer 200 for a runner another instance just deleted.
describe('RunnerController admin full read', () => {
  const row = {
    id: 'runner-1',
    name: 'runner-1',
    domain: 'runner-1.example.com',
    apiUrl: 'https://runner-1.example.com',
    state: RunnerState.READY,
    apiVersion: '2',
    cpu: 8,
    memoryGiB: 16,
    diskGiB: 100,
    region: 'reg-1',
    class: 'small',
    createdAt: new Date('2026-01-01T00:00:00Z'),
    updatedAt: new Date('2026-01-01T00:00:00Z'),
  }

  function makeControllerHarness() {
    const runnerRepository = {
      findOne: jest.fn().mockResolvedValue(row),
      findOneOrFail: jest.fn().mockResolvedValue(row),
      find: jest.fn(),
      update: jest.fn().mockResolvedValue({ affected: 1 }),
    }
    const service = new RunnerService(
      runnerRepository as any,
      {} as any,
      {} as any,
      {} as any,
      { getOrThrow: jest.fn().mockReturnValue(1) } as any,
      {} as any,
      {} as any,
      { queryResultCache: { remove: jest.fn().mockResolvedValue(undefined) } } as any,
      {} as any,
    )
    return { controller: new RunnerController(service as any), runnerRepository }
  }

  it('reports 404 as soon as another instance deletes the runner', async () => {
    const { controller, runnerRepository } = makeControllerHarness()

    // Any path through the cached lookup warms the local layer this endpoint
    // used to read through; the read itself still answers.
    await controller.getRunnerByIdFull('runner-1' as never)

    // Another instance deletes the row; this instance's caches still hold the
    // snapshot, and the endpoint must not serve it.
    runnerRepository.findOne.mockResolvedValue(null)

    await expect(controller.getRunnerByIdFull('runner-1' as never)).rejects.toThrow(NotFoundException)
  })
})
