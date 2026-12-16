import { RunnerAdapterV2 } from './runnerAdapter.v2'
import { JobType } from '../enums/job-type.enum'
import { resolveNestedVirtualization } from './nested-virtualization-policy'
import { RunnerState } from '../enums/runner-state.enum'
import { RunnerCapabilityCacheService } from '../services/runner-capability-cache.service'
import { probeVolumeMountOptions, VOLUME_MOUNT_OPTIONS_CAPABILITY } from '../utils/runner-volume-mount-options'

describe('V2 optional nesting contract', () => {
  function fixture(report: Record<string, unknown> = {}) {
    const jobs = { createJob: jest.fn().mockResolvedValue(undefined) }
    const repository = {
      findOne: jest.fn().mockResolvedValue({
        id: 'runner',
        state: RunnerState.READY,
        lastChecked: new Date(),
        nestedVirtualizationEnabled: true,
        ...report,
      }),
    }
    // The repository is supplied by Nest in production.
    const boxes = { startWithJob: (_options: unknown, enqueue: (manager: object) => Promise<unknown>) => enqueue({}) }
    const adapter = new RunnerAdapterV2(boxes as never, {} as any, jobs as any)
    Object.assign(adapter, { config: { get: () => false } })
    Object.assign(adapter, { runnerRepository: repository })
    void adapter.init({ id: 'runner', apiVersion: '2' } as any)
    return { adapter, jobs, repository }
  }

  it.each([
    [{}, true],
    [{ nestedVirtualizationEnabled: undefined }, false],
    [{ nestedVirtualizationEnabled: false }, false],
    [{ nestedVirtualizationEnabled: 'true' }, false],
    [{ lastChecked: new Date(0) }, false],
    [{ state: RunnerState.UNRESPONSIVE }, false],
  ])('uses the fresh current report %p for create', async (report, expected) => {
    const { adapter, jobs, repository } = fixture(report as Record<string, unknown>)
    const allowed = await resolveNestedVirtualization(
      'org',
      {
        readNestedVirtualizationPolicy: jest.fn().mockResolvedValue(true),
      },
      adapter,
      50,
    )
    expect(allowed).toBe(expected)
    expect(repository.findOne).toHaveBeenCalledWith({ where: { id: 'runner' }, cache: false })
    await adapter.createBox({ id: 'box' } as any, 'base', {}, allowed)
    expect(jobs.createJob.mock.calls.map((call) => call[1])).toEqual([JobType.CREATE_BOX])
    for (const call of jobs.createJob.mock.calls) {
      if (expected) expect(call[5]).toHaveProperty('nestedVirtualization', true)
      else expect(call[5]).not.toHaveProperty('nestedVirtualization')
    }
  })

  it('leaves ordinary legacy requests unchanged without a capability lookup', async () => {
    const { adapter, jobs, repository } = fixture()
    await adapter.createBox({ id: 'box' } as any, 'base')
    await adapter.startBox(
      'box',
      'token',
      {},
      { box: { id: 'box' } as never, deadline: Date.now() + 1000, ownsLock: async () => true },
    )
    expect(jobs.createJob.mock.calls.map((call) => call[1])).toEqual([JobType.CREATE_BOX, JobType.START_BOX])
    expect(repository.findOne).not.toHaveBeenCalled()
    for (const call of jobs.createJob.mock.calls) expect(call[5]).not.toHaveProperty('nestedVirtualization')
  })

  // Production adapters come from ModuleRef.create with the capability cache
  // injected; a burst must then read the runner report once per replica, not
  // once per dispatch.
  it('serves a concurrent burst of capability reads from one report lookup', async () => {
    const { adapter, repository } = fixture()
    Object.assign(adapter, { capabilityCache: new RunnerCapabilityCacheService() })

    const reports = await Promise.all(Array.from({ length: 10 }, () => adapter.runnerInfo()))

    expect(reports.every((info) => info.nestedVirtualizationEnabled === true)).toBe(true)
    expect(repository.findOne).toHaveBeenCalledTimes(1)
  })

  it.each([
    { before: [], after: [VOLUME_MOUNT_OPTIONS_CAPABILITY], status: 'supported' },
    { before: [VOLUME_MOUNT_OPTIONS_CAPABILITY], after: [], status: 'unsupported' },
  ])('reads $status mount options after a heartbeat on another replica', async ({ before, after, status }) => {
    const { adapter: replicaA, repository } = fixture({ capabilities: before })
    const { adapter: replicaB } = fixture()
    const cacheB = new RunnerCapabilityCacheService()
    Object.assign(replicaA, { capabilityCache: new RunnerCapabilityCacheService() })
    Object.assign(replicaB, { capabilityCache: cacheB, runnerRepository: repository })
    await Promise.all([replicaA.runnerInfo(), replicaB.runnerInfo()])

    repository.findOne.mockResolvedValue({
      id: 'runner',
      state: RunnerState.READY,
      lastChecked: new Date(),
      capabilities: after,
    })
    cacheB.invalidate('runner')
    expect((await replicaB.runnerInfo()).capabilities).toEqual(after)
    expect((await replicaA.runnerInfo()).capabilities).toEqual(before)

    repository.findOne.mockClear()
    await expect(probeVolumeMountOptions(replicaA)).resolves.toEqual({ status })
    expect(repository.findOne).toHaveBeenCalledWith({ where: { id: 'runner' }, cache: false })
    await replicaA.runnerInfo()
    expect(repository.findOne).toHaveBeenCalledTimes(1)
  })

  it.each([true, false])('checks the database for filestore support when cached support is %s', async (cached) => {
    const { adapter, repository } = fixture({ capabilities: cached ? ['filestore'] : [] })
    Object.assign(adapter, { capabilityCache: new RunnerCapabilityCacheService() })
    const box = { id: 'box', volumes: [{ volumeId: 'v', filestore: { instance: 'i' } }] } as any
    await adapter.runnerInfo()
    repository.findOne.mockResolvedValue({
      id: 'runner',
      state: RunnerState.READY,
      lastChecked: new Date(),
      capabilities: cached ? [] : ['filestore'],
    })

    const check = adapter.assertFilestoreVolumeSupport(box)
    if (cached) await expect(check).rejects.toMatchObject({ code: 'FILESTORE_CAPABILITY_MISSING' })
    else await expect(check).resolves.toBeUndefined()
    expect(repository.findOne).toHaveBeenLastCalledWith({ where: { id: 'runner' }, cache: false })
    expect(repository.findOne).toHaveBeenCalledTimes(2)
  })
})
