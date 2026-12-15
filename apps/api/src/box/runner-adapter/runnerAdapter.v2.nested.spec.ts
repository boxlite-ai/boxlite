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
    const adapter = new RunnerAdapterV2({} as any, {} as any, jobs as any)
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
    await adapter.startBox('box', 'token', {})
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

  // The filestore check reads the same cached report, so a revoked capability
  // becomes visible to it only through the cache retirement path.
  it('serves assertFilestoreVolumeSupport from the cache and refuses a retired entry', async () => {
    const { adapter, repository } = fixture({ capabilities: ['filestore'] })
    const cache = new RunnerCapabilityCacheService()
    Object.assign(adapter, { capabilityCache: cache })
    const box = { id: 'box', volumes: [{ volumeId: 'v', filestore: { instance: 'i' } }] } as any

    await adapter.assertFilestoreVolumeSupport(box)
    await adapter.assertFilestoreVolumeSupport(box)
    expect(repository.findOne).toHaveBeenCalledTimes(1)

    cache.invalidate('runner')
    repository.findOne.mockResolvedValue({
      id: 'runner',
      state: RunnerState.READY,
      lastChecked: new Date(),
      capabilities: [],
    })
    await expect(adapter.assertFilestoreVolumeSupport(box)).rejects.toMatchObject({
      code: 'FILESTORE_CAPABILITY_MISSING',
    })
    expect(repository.findOne).toHaveBeenCalledTimes(2)
  })
})
