import { RunnerAdapterV2 } from './runnerAdapter.v2'
import { Box } from '../entities/box.entity'
import { JobType } from '../enums/job-type.enum'
import { resolveNestedVirtualization } from './nested-virtualization-policy'
import { RunnerState } from '../enums/runner-state.enum'
import { RunnerCapabilityCacheService } from '../services/runner-capability-cache.service'
import { probeVolumeMountOptions, VOLUME_MOUNT_OPTIONS_CAPABILITY } from '../utils/runner-volume-mount-options'

describe('V2 optional creation policy', () => {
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
    const adapter = new RunnerAdapterV2({} as never, {} as any, jobs as any)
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
    const allowed = await resolveNestedVirtualization(adapter, 50)
    expect(allowed).toBe(expected)
    expect(repository.findOne).toHaveBeenCalledWith({ where: { id: 'runner' }, cache: false })
    await adapter.createBox({ id: 'box' } as any, 'base', {}, { nestedVirtualization: allowed, nativeVmm: true })
    expect(jobs.createJob.mock.calls.map((call) => call[1])).toEqual([JobType.CREATE_BOX])
    for (const call of jobs.createJob.mock.calls) {
      expect(call[5]).toHaveProperty('nativeVmm', true)
      if (expected) expect(call[5]).toHaveProperty('nestedVirtualization', true)
      else expect(call[5]).not.toHaveProperty('nestedVirtualization')
    }
  })

  it('only adds nativeVmm to opted-in create jobs without a capability lookup', async () => {
    const { adapter, jobs, repository } = fixture()
    const box = new Box('local', 'test')
    await adapter.createBox(box, 'base')
    await adapter.createBox(box, 'base', undefined, { nativeVmm: false })
    await adapter.createBox(box, 'base', undefined, { nativeVmm: true })
    await adapter.startBox('box', 'token', {}, box)
    const calls = jobs.createJob.mock.calls
    expect(calls.map((call) => call[1])).toEqual([
      JobType.CREATE_BOX,
      JobType.CREATE_BOX,
      JobType.CREATE_BOX,
      JobType.START_BOX,
    ])
    expect(repository.findOne).not.toHaveBeenCalled()
    const [ordinary, disabled, enabled, start] = calls.map((call) => call[5])
    expect(ordinary).not.toHaveProperty('nativeVmm')
    expect(disabled).toEqual(ordinary)
    expect(enabled).toEqual({ ...ordinary, nativeVmm: true })
    expect(start).not.toHaveProperty('nativeVmm')
    for (const payload of [ordinary, disabled, enabled, start])
      expect(payload).not.toHaveProperty('nestedVirtualization')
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
