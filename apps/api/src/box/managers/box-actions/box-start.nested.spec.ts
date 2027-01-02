import { BoxStartAction } from './box-start.action'
import { RunnerAdapterV2 } from '../../runner-adapter/runnerAdapter.v2'
import { Box } from '../../entities/box.entity'
import { BoxState } from '../../enums/box-state.enum'
import { BoxDesiredState } from '../../enums/box-desired-state.enum'
import { RunnerState } from '../../enums/runner-state.enum'
import { LockCode } from '../../common/redis-lock.provider'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../../constants/box.constants'

describe('Cloud Box creation policy', () => {
  function fixture(allowlisted: boolean, supported: unknown, nativeVmm = false, capabilities: string[] = []) {
    const box = Object.assign(new Box('region', 'saved'), {
      id: 'box',
      organizationId: 'org',
      runnerId: 'runner',
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STARTED,
      pending: true,
    })
    const lock = new LockCode('lock')
    const startBox = jest.fn().mockResolvedValue(undefined)
    const createBox = jest.fn().mockResolvedValue(undefined)
    const runnerInfo = jest.fn().mockResolvedValue({ nestedVirtualizationEnabled: supported })
    const update = jest.fn(async (_id, { updateData }) => Object.assign(box, updateData))
    const policy = jest
      .fn()
      .mockResolvedValue({ nestedVirtualizationEnabled: allowlisted, nativeVmmEnabled: nativeVmm })
    const getCode = jest.fn().mockResolvedValue(lock)
    const action = new BoxStartAction(
      { findOneOrFail: jest.fn().mockResolvedValue({ id: 'runner', state: RunnerState.READY, capabilities }) } as any,
      {
        create: jest.fn().mockResolvedValue({
          startBox,
          createBox,
          runnerInfo,
          assertFilestoreVolumeSupport: jest.fn(async () => undefined),
        }),
      } as any,
      { update } as any,
      { findOne: jest.fn().mockResolvedValue({ boxMetadata: {} }), readBoxCreationPolicy: policy } as any,
      { getOrThrow: () => 0.01 } as any,
      { getCode } as any,
      {} as any,
      { refFor: jest.fn().mockResolvedValue('alpine') } as any,
      {} as any,
    )
    return { action, box, lock, startBox, createBox, runnerInfo, update, policy, getCode }
  }

  it.each([true, false, undefined])('selects nesting only at actual create dispatch (%p)', async (supported) => {
    const f = fixture(true, supported)
    f.box.state = BoxState.UNKNOWN
    f.box.image = 'alpine'
    await f.action.run(f.box, { lockCode: f.lock })
    expect(f.createBox).toHaveBeenCalledWith(
      f.box,
      'alpine',
      {},
      { nestedVirtualization: supported === true, nativeVmm: false, fenceCommittedSnapshot: false },
    )
    expect(f.box.state).toBe(BoxState.CREATING)
    expect(f.box).not.toHaveProperty('nestedVirtualization')
  })

  it.each([false, true])('dispatches Native independently of nesting=%s', async (nested) => {
    const f = fixture(nested, true, true)
    f.box.state = BoxState.UNKNOWN
    f.box.image = 'alpine'
    await f.action.run(f.box, { lockCode: f.lock })
    expect(f.policy).toHaveBeenCalledWith('org', 'dispatch')
    expect(f.runnerInfo).toHaveBeenCalledTimes(nested ? 1 : 0)
    expect(f.createBox).toHaveBeenCalledWith(
      f.box,
      'alpine',
      {},
      {
        nativeVmm: true,
        nestedVirtualization: nested,
        fenceCommittedSnapshot: false,
      },
    )
    expect(f.box).not.toHaveProperty('nativeVmm')

    f.policy.mockResolvedValue({ nativeVmmEnabled: false, nestedVirtualizationEnabled: false })
    f.box.state = BoxState.UNKNOWN
    await f.action.run(f.box, { lockCode: f.lock })
    expect(f.createBox).toHaveBeenLastCalledWith(
      f.box,
      'alpine',
      {},
      {
        nativeVmm: false,
        nestedVirtualization: false,
        fenceCommittedSnapshot: false,
      },
    )
  })

  it('refreshes boot limits on restart without changing the allocation', async () => {
    const f = fixture(false, false, true, ['box-resize'])
    const resolve = jest
      .fn()
      .mockResolvedValueOnce({ maxCpuPerBox: 8, maxMemoryPerBox: 32 })
      .mockResolvedValueOnce({ maxCpuPerBox: 32, maxMemoryPerBox: 96 })
    Object.assign(f.action, { organizationBoxLimits: { resolve } })
    Object.assign(f.box, { state: BoxState.UNKNOWN, image: 'alpine', cpu: 1, memoryMib: 512 })
    await f.action.run(f.box, { lockCode: f.lock })
    expect(f.createBox.mock.calls[0][3].bootLimits).toEqual({ cpus: 8, memoryMib: 32768 })
    f.box.state = BoxState.STOPPED
    await f.action.run(f.box, { lockCode: f.lock })
    expect(f.startBox.mock.calls[0][4]).toEqual({ cpus: 32, memoryMib: 98304 })
    expect(f.box).toMatchObject({ cpu: 1, memoryMib: 512 })
  })

  it('refreshes trusted boot limits when preparing a proxy create and restart', async () => {
    const f = fixture(false, false, true)
    const resolve = jest
      .fn()
      .mockResolvedValueOnce({ maxCpuPerBox: 8, maxMemoryPerBox: 32 })
      .mockResolvedValueOnce({ maxCpuPerBox: 4, maxMemoryPerBox: 16 })
    const adapter = Object.assign(Object.create(RunnerAdapterV2.prototype), {
      proxyCreatePayload: jest.fn(),
      assertFilestoreVolumeSupport: jest.fn(),
    })
    Object.assign(f.action, {
      organizationBoxLimits: { resolve },
      runnerAdapterFactory: { create: jest.fn().mockResolvedValue(adapter) },
    })
    const runner = { id: 'runner', capabilities: ['box-resize'] } as any
    f.box.image = 'alpine'
    await f.action.proxyPayload({} as any, f.box, runner, false)
    expect(adapter.proxyCreatePayload.mock.calls[0][4].bootLimits).toEqual({ cpus: 8, memoryMib: 32768 })
    const restart = await f.action.proxyPayload({} as any, f.box, runner, true)
    expect(restart).toMatchObject({ bootLimits: { cpus: 4, memoryMib: 16384 } })
  })

  it('keeps the shared warm pool on libkrun without a tenant policy', async () => {
    const f = fixture(false, false, true, ['box-resize'])
    f.box.organizationId = BOX_WARM_POOL_UNASSIGNED_ORGANIZATION
    f.policy.mockRejectedValue(new Error('no tenant policy for the shared pool'))
    f.box.state = BoxState.UNKNOWN
    f.box.image = 'alpine'
    await f.action.run(f.box, { lockCode: f.lock })
    expect(f.createBox).toHaveBeenCalledWith(f.box, 'alpine', {}, expect.objectContaining({ nativeVmm: false }))
  })

  it('stops dispatch when the organization policy cannot be read', async () => {
    const f = fixture(false, true)
    f.box.state = BoxState.UNKNOWN
    f.box.image = 'alpine'
    f.policy.mockRejectedValue(new Error('policy unavailable'))
    await expect(f.action.run(f.box, { lockCode: f.lock })).rejects.toThrow('policy unavailable')
    expect(f.createBox).not.toHaveBeenCalled()
  })

  it.each([true, false])('keeps start independent of current organization policy %p', async (allowed) => {
    const f = fixture(allowed, true)
    await f.action.run(f.box, { lockCode: f.lock })
    expect(f.startBox).toHaveBeenCalledWith('box', f.box.authToken, {}, f.box, undefined)
    expect(f.policy).not.toHaveBeenCalled()
    expect(f.runnerInfo).not.toHaveBeenCalled()
    expect(f.box.state).toBe(BoxState.STARTING)
  })

  it.each(['error', 'timeout'])('falls back at create after discovery %s', async (mode) => {
    const f = fixture(true, true)
    f.box.state = BoxState.UNKNOWN
    f.box.image = 'alpine'
    if (mode === 'error') f.runnerInfo.mockRejectedValue(new Error('unavailable'))
    else f.runnerInfo.mockImplementation(() => new Promise(() => {}))
    await f.action.run(f.box, { lockCode: f.lock })
    expect(f.createBox).toHaveBeenCalledWith(
      f.box,
      'alpine',
      {},
      { nestedVirtualization: false, nativeVmm: false, fenceCommittedSnapshot: false },
    )
  })
})
