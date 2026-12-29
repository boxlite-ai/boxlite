/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

jest.mock('uuid', () => ({
  v4: jest.fn(() => 'mock-uuid'),
  validate: jest.fn(() => true),
}))

import { BoxStartAction } from './box-start.action'
import { BoxAction, DONT_SYNC_AGAIN, SYNC_AGAIN } from './box.action'
import { Box } from '../../entities/box.entity'
import { Runner } from '../../entities/runner.entity'
import { BoxState } from '../../enums/box-state.enum'
import { BoxDesiredState } from '../../enums/box-desired-state.enum'
import { RunnerState } from '../../enums/runner-state.enum'
import { LockCode } from '../../common/redis-lock.provider'
import { RunnerAdapterV0 } from '../../runner-adapter/runnerAdapter.v0'
import { ServiceUnavailableException } from '@nestjs/common'

describe('BoxStartAction.handleRunnerBoxStoppedStateOnDesiredStateStart', () => {
  function stoppedFilestoreFixture(adapter: any, readOnly = false, runnerCapabilities: string[] = []) {
    const box = new Box('region-1', 'filestore-box')
    box.runnerId = 'runner-1'
    box.state = BoxState.STOPPED
    box.desiredState = BoxDesiredState.STARTED
    box.pending = true
    box.volumes = [
      {
        volumeId: 'volume-1',
        mountPath: '/data',
        ...(readOnly ? { readOnly: true } : {}),
        filestore: { instance: 'ml-scratch', server: '10.0.0.7', export: '/vol1' },
      },
    ] as any
    const lockCode = new LockCode('lock-filestore-start')
    const locks = { getCode: jest.fn(async () => lockCode) }
    const update = jest.fn(async () => box)
    const filestoreInstanceResolver = {
      resolve: jest.fn().mockResolvedValue({ server: '10.0.0.9', export: '/vol2' }),
    }
    const organizationService = { findOne: jest.fn(async () => ({ boxMetadata: {} })) }
    const action = new BoxStartAction(
      {
        findOneOrFail: jest.fn(async () => ({
          id: 'runner-1',
          apiVersion: '2',
          state: RunnerState.READY,
          capabilities: runnerCapabilities,
        })),
      } as any,
      { create: jest.fn(async () => adapter) } as any,
      { update } as any,
      organizationService as any,
      { getOrThrow: () => 1 } as any,
      locks as any,
      {} as any,
      {} as any,
      filestoreInstanceResolver as any,
    )
    return { box, lockCode, action, update, filestoreInstanceResolver, organizationService, locks }
  }

  it('defers a native restart until the runner is ready, then dispatches once', async () => {
    const caps = ['extended-outbound']
    const startBox = jest.fn()
    const { box, lockCode, action, update } = stoppedFilestoreFixture(
      { startBox, assertFilestoreVolumeSupport: jest.fn() },
      false,
      caps,
    )
    box.outboundDenyNet = ['2001:db8::1']
    await expect(action.run(box, { lockCode })).resolves.toBe(DONT_SYNC_AGAIN)
    expect(startBox).not.toHaveBeenCalled()
    expect(update).not.toHaveBeenCalled()
    caps.push('extended_dual_stack')
    await expect(action.run(box, { lockCode })).resolves.toBe(SYNC_AGAIN)
    expect(startBox).toHaveBeenCalledTimes(1)
  })

  it('skips restart when preparation outlives the lock', async () => {
    const startBox = jest.fn()
    const { box, lockCode, action, update, locks } = stoppedFilestoreFixture({
      startBox,
      assertFilestoreVolumeSupport: async () => locks.getCode.mockResolvedValue(new LockCode('replacement')),
    })
    await expect(action.run(box, { lockCode })).resolves.toBe(DONT_SYNC_AGAIN)
    expect(startBox).not.toHaveBeenCalled()
    expect(update).not.toHaveBeenCalled()
  })

  it('reads fresh organization data once on restart', async () => {
    const startBox = jest.fn(async () => undefined)
    const { box, lockCode, action, organizationService } = stoppedFilestoreFixture({
      startBox,
      assertFilestoreVolumeSupport: jest.fn(async () => undefined),
    })

    await action.run(box, { lockCode })

    expect(organizationService.findOne).toHaveBeenCalledTimes(1)
    expect(organizationService.findOne).toHaveBeenCalledWith(box.organizationId)
  })

  it('keeps a stopped box retryable until the runner regains Filestore capability', async () => {
    const capabilityError = Object.assign(new Error('FILESTORE_CAPABILITY_MISSING'), {
      code: 'FILESTORE_CAPABILITY_MISSING',
    })
    const assertFilestoreVolumeSupport = jest
      .fn()
      .mockRejectedValueOnce(capabilityError)
      .mockResolvedValueOnce(undefined)
    const startBox = jest.fn(async (_boxId: string, _token: string, _metadata: Record<string, string>) => undefined)
    const { box, lockCode, action, update } = stoppedFilestoreFixture({ assertFilestoreVolumeSupport, startBox })

    await expect((action as BoxAction).run(box, { lockCode })).resolves.toBe(DONT_SYNC_AGAIN)
    expect(assertFilestoreVolumeSupport).toHaveBeenCalledWith(expect.objectContaining({ id: box.id }))
    expect(startBox).not.toHaveBeenCalled()
    expect(update).not.toHaveBeenCalled()
    expect(box.state).toBe(BoxState.STOPPED)

    await expect((action as BoxAction).run(box, { lockCode })).resolves.toBe(SYNC_AGAIN)
    expect(startBox).toHaveBeenCalledTimes(1)
    expect(update).toHaveBeenCalledWith(
      box.id,
      expect.objectContaining({ updateData: expect.objectContaining({ state: BoxState.STARTING }) }),
    )
  })

  it('does not send a Filestore restart to a v0 runner', async () => {
    const adapter = new RunnerAdapterV0()
    await adapter.init({ id: 'runner-1', apiVersion: '0', apiUrl: 'http://runner.invalid' } as any)
    const start = jest.fn().mockResolvedValue({ data: {} })
    ;(adapter as any).boxApiClient = { start }
    const { box, lockCode, action } = stoppedFilestoreFixture(adapter)

    await expect((action as BoxAction).run(box, { lockCode })).rejects.toThrow(/requires a v2 runner/)
    expect(start).not.toHaveBeenCalled()
  })

  it('keeps a stopped box retryable when Filestore resolution is temporarily unavailable', async () => {
    const startBox = jest.fn(async () => undefined)
    const { box, lockCode, action, update, filestoreInstanceResolver } = stoppedFilestoreFixture({
      startBox,
      assertFilestoreVolumeSupport: jest.fn(async () => undefined),
    })
    filestoreInstanceResolver.resolve
      .mockRejectedValueOnce(new ServiceUnavailableException('temporary GCP outage'))
      .mockResolvedValueOnce({ server: '10.0.0.9', export: '/vol2' })

    await expect((action as BoxAction).run(box, { lockCode })).resolves.toBe(DONT_SYNC_AGAIN)
    expect(startBox).not.toHaveBeenCalled()
    expect(update).not.toHaveBeenCalled()
    expect(box.state).toBe(BoxState.STOPPED)

    await expect((action as BoxAction).run(box, { lockCode })).resolves.toBe(SYNC_AGAIN)
    expect(startBox).toHaveBeenCalledTimes(1)
    expect(update).toHaveBeenCalledWith(
      box.id,
      expect.objectContaining({ updateData: expect.objectContaining({ state: BoxState.STARTING }) }),
    )
  })

  it('restarts a stopped box on its own runner (no cross-runner reassignment)', async () => {
    const ownRunnerId = 'runner-own-1'

    const box = new Box('region-1', 'my-box')
    box.runnerId = ownRunnerId
    box.state = BoxState.STOPPED
    box.desiredState = BoxDesiredState.STARTED
    box.pending = true

    const ownRunner = { id: ownRunnerId, state: RunnerState.READY, capabilities: ['volume-mount-options'] } as Runner

    // findOneOrFail must return the runner that matches the requested id so we can
    // prove the action selected box.runnerId and nothing else.
    const runnerService = {
      findOneOrFail: jest.fn(async (id: string) => {
        if (id !== ownRunnerId) {
          throw new Error(`unexpected runner lookup: ${id}`)
        }
        return ownRunner
      }),
    }

    // Capture the runner the action chose to start the box on.
    let runnerUsedForStart: Runner | undefined
    const startBox = jest.fn(async () => undefined)
    const runnerAdapterFactory = {
      create: jest.fn(async (runner: Runner) => {
        runnerUsedForStart = runner
        return { startBox, assertFilestoreVolumeSupport: jest.fn(async () => undefined) } as any
      }),
    }

    const lockCode = new LockCode('lock-1')
    const updatedFields: Partial<Box>[] = []
    const boxRepository = {
      update: jest.fn(async (_id: string, opts: { updateData: Partial<Box> }) => {
        updatedFields.push(opts.updateData)
        return box
      }),
    }
    const redisLockProvider = {
      getCode: jest.fn(async () => lockCode),
    }
    const organizationService = {
      findOne: jest.fn(async () => ({ boxMetadata: {} })),
      readBoxCreationPolicy: jest
        .fn()
        .mockResolvedValue({ nestedVirtualizationEnabled: false, nativeVmmEnabled: false }),
    }

    const action = new BoxStartAction(
      runnerService as any,
      runnerAdapterFactory as any,
      boxRepository as any,
      organizationService as any,
      { getOrThrow: () => 1 } as any, // configService
      redisLockProvider as any,
      {} as any, // boxActivityService
      {} as any, // curatedImagePins
      {} as any,
    )

    const result = await (action as BoxAction).run(box, { lockCode })

    // The action started the box on its OWN runner, not a different one.
    expect(runnerUsedForStart?.id).toBe(ownRunnerId)
    expect(startBox).toHaveBeenCalledWith(box.id, box.authToken, expect.any(Object), box, undefined)
    // findOneOrFail was only ever asked about the box's own runner.
    for (const call of runnerService.findOneOrFail.mock.calls) {
      expect(call[0]).toBe(ownRunnerId)
    }
    expect(result).toBe(SYNC_AGAIN)
    expect(updatedFields.some((u) => u.state === BoxState.STARTING)).toBe(true)
  })

  it('re-resolves the filestore target in the start metadata of a restarted box', async () => {
    const ownRunnerId = 'runner-own-1'

    const box = new Box('region-1', 'my-box')
    box.runnerId = ownRunnerId
    box.state = BoxState.STOPPED
    box.desiredState = BoxDesiredState.STARTED
    box.pending = true
    box.volumes = [
      {
        volumeId: 'volume-1',
        mountPath: '/data',
        readOnly: true,
        filestore: { instance: 'ml-scratch', server: '10.0.0.7', export: '/vol1' },
      },
    ] as any

    const ownRunner = {
      id: ownRunnerId,
      state: RunnerState.READY,
      capabilities: ['volume-mount-options'],
    } as Runner
    const runnerService = {
      findOneOrFail: jest.fn(async (id: string) => {
        if (id !== ownRunnerId) {
          throw new Error(`unexpected runner lookup: ${id}`)
        }
        return ownRunner
      }),
    }

    const startBox = jest.fn(async (_boxId: string, _token: string, _metadata: Record<string, string>) => undefined)
    const runnerAdapterFactory = {
      create: jest.fn(
        async () =>
          ({
            startBox,
            assertFilestoreVolumeSupport: jest.fn(async () => undefined),
            runnerInfo: jest.fn(async () => ({ capabilities: ['volume-mount-options'] })),
          }) as any,
      ),
    }

    const lockCode = new LockCode('lock-1')
    const updatedFields: Partial<Box>[] = []
    const boxRepository = {
      update: jest.fn(async (_id: string, opts: { updateData: Partial<Box> }) => {
        updatedFields.push(opts.updateData)
        return box
      }),
    }
    const redisLockProvider = {
      getCode: jest.fn(async () => lockCode),
    }
    const organizationService = {
      findOne: jest.fn(async () => ({ boxMetadata: {} })),
    }

    const action = new BoxStartAction(
      runnerService as any,
      runnerAdapterFactory as any,
      boxRepository as any,
      organizationService as any,
      { getOrThrow: () => 1 } as any, // configService
      redisLockProvider as any,
      {} as any, // boxActivityService
      {} as any, // curatedImagePins
      {} as any,
    )
    const filestoreInstanceResolver = {
      resolve: jest.fn().mockResolvedValue({ server: '10.0.0.9', export: '/vol2' }),
    }
    Object.assign(action, { filestoreInstanceResolver })

    await (action as BoxAction).run(box, { lockCode })

    expect(filestoreInstanceResolver.resolve).toHaveBeenCalledWith('ml-scratch', 'configured')
    const metadata = startBox.mock.calls[0][2] as { volumes: string }
    const volumes = JSON.parse(metadata['volumes'])
    expect(volumes).toEqual([
      {
        volumeId: 'volume-1',
        mountPath: '/data',
        subpath: undefined,
        readOnly: true,
        filestore: { instance: 'ml-scratch', server: '10.0.0.9', export: '/vol2' },
      },
    ])
  })

  it('normalizes a legacy trailing slash in restart metadata', async () => {
    const ownRunnerId = 'runner-own-1'
    const box = new Box('region-1', 'legacy-subpath-box')
    box.runnerId = ownRunnerId
    box.state = BoxState.STOPPED
    box.desiredState = BoxDesiredState.STARTED
    box.pending = true
    box.volumes = [
      {
        volumeId: 'volume-1',
        mountPath: '/data',
        subpath: 'team/backend/',
      },
    ] as any

    const startBox = jest.fn(async (_boxId: string, _token: string, _metadata: Record<string, string>) => undefined)
    const action = new BoxStartAction(
      { findOneOrFail: jest.fn(async () => ({ id: ownRunnerId, state: RunnerState.READY })) } as any,
      {
        create: jest.fn(async () => ({
          startBox,
          assertFilestoreVolumeSupport: jest.fn(async () => undefined),
        })),
      } as any,
      { update: jest.fn(async () => box) } as any,
      { findOne: jest.fn(async () => ({ boxMetadata: {} })) } as any,
      { getOrThrow: () => 1 } as any,
      { getCode: jest.fn(async () => new LockCode('lock-legacy-subpath')) } as any,
      {} as any,
      {} as any,
      {} as any,
    )

    await (action as BoxAction).run(box, { lockCode: new LockCode('lock-legacy-subpath') })

    const metadata = startBox.mock.calls[0][2] as { volumes: string }
    const volumes = JSON.parse(metadata.volumes)
    expect(volumes[0].subpath).toBe('team/backend')
  })

  it('restarts a read-only box when the stored row is stale but the live runner supports the mounts', async () => {
    const ownRunnerId = 'runner-own-1'
    const box = new Box('region-1', 'readonly-box')
    box.runnerId = ownRunnerId
    box.state = BoxState.STOPPED
    box.desiredState = BoxDesiredState.STARTED
    box.pending = true
    box.volumes = [{ volumeId: 'volume-1', mountPath: '/data', readOnly: true }] as any

    const startBox = jest.fn(async () => undefined)
    const runnerInfo = jest.fn(async () => ({ capabilities: ['volume-mount-options'] }))
    const lockCode = new LockCode('lock-readonly-stale-row')
    const update = jest.fn(async (_id: string, opts: { updateData: Partial<Box> }) => {
      Object.assign(box, opts.updateData)
      return box
    })
    const action = new BoxStartAction(
      // The stored row lags the runner upgrade: no capability recorded yet.
      { findOneOrFail: jest.fn(async () => ({ id: ownRunnerId, state: RunnerState.READY, capabilities: [] })) } as any,
      {
        create: jest.fn(async () => ({
          startBox,
          runnerInfo,
          assertFilestoreVolumeSupport: jest.fn(async () => undefined),
        })),
      } as any,
      { update } as any,
      { findOne: jest.fn(async () => ({ boxMetadata: {} })) } as any,
      { getOrThrow: () => 1 } as any,
      { getCode: jest.fn(async () => lockCode) } as any,
      {} as any,
      {} as any,
      {} as any,
    )

    await (action as BoxAction).run(box, { lockCode: new LockCode('lock-readonly-stale-row') })

    // The live probe decides: a supported probe must not condemn the box to
    // ERROR just because the stored row has not heartbeated the capability.
    expect(startBox).toHaveBeenCalled()
    expect(box.state).not.toBe(BoxState.ERROR)
    expect(
      update.mock.calls.every(
        ([, opts]) => !String(opts.updateData.errorReason ?? '').includes('VOLUME_MOUNT_OPTIONS'),
      ),
    ).toBe(true)
  })

  it('does not restart a read-only box when the live probe reports no mount options', async () => {
    const ownRunnerId = 'runner-own-1'
    const box = new Box('region-1', 'readonly-box')
    box.runnerId = ownRunnerId
    box.state = BoxState.STOPPED
    box.desiredState = BoxDesiredState.STARTED
    box.pending = true
    box.volumes = [{ volumeId: 'volume-1', mountPath: '/data', readOnly: true }] as any

    const startBox = jest.fn(async () => undefined)
    const runnerInfo = jest.fn(async () => ({ capabilities: [] }))
    const lockCode = new LockCode('lock-readonly-unsupported')
    const updateWhere = jest.fn(async (_id: string, opts: { updateData: Partial<Box> }) => ({
      ...box,
      ...opts.updateData,
    }))
    const action = new BoxStartAction(
      { findOneOrFail: jest.fn(async () => ({ id: ownRunnerId, state: RunnerState.READY, capabilities: [] })) } as any,
      { create: jest.fn(async () => ({ startBox, runnerInfo })) } as any,
      { updateWhere } as any,
      { findOne: jest.fn(async () => ({ boxMetadata: {} })) } as any,
      { getOrThrow: () => 1 } as any,
      { getCode: jest.fn(async () => lockCode) } as any,
      {} as any,
      {} as any,
      {} as any,
    )

    await expect((action as BoxAction).run(box, { lockCode })).resolves.toBe(DONT_SYNC_AGAIN)
    expect(startBox).not.toHaveBeenCalled()
    expect(box.state).toBe(BoxState.ERROR)
    expect(updateWhere.mock.calls[0][1].updateData.errorReason).toContain('VOLUME_MOUNT_OPTIONS_UNSUPPORTED')
  })

  it('keeps a read-only restart retryable when the v2 capability report is stale', async () => {
    const ownRunnerId = 'runner-own-1'
    const box = new Box('region-1', 'readonly-stale-box')
    box.runnerId = ownRunnerId
    box.state = BoxState.STOPPED
    box.desiredState = BoxDesiredState.STARTED
    box.pending = true
    box.volumes = [{ volumeId: 'volume-1', mountPath: '/data', readOnly: true }] as any

    const startBox = jest.fn(async () => undefined)
    const runnerInfo = jest.fn(async () => ({ capabilities: [], capabilitiesKnown: false }))
    const lockCode = new LockCode('lock-readonly-stale')
    const update = jest.fn(async (_id: string, opts: { updateData: Partial<Box> }) => {
      Object.assign(box, opts.updateData)
      return box
    })
    const action = new BoxStartAction(
      {
        findOneOrFail: jest.fn(async () => ({
          id: ownRunnerId,
          state: RunnerState.READY,
          capabilities: ['volume-mount-options'],
        })),
      } as any,
      { create: jest.fn(async () => ({ startBox, runnerInfo })) } as any,
      { update } as any,
      { findOne: jest.fn(async () => ({ boxMetadata: {} })) } as any,
      { getOrThrow: () => 1 } as any,
      { getCode: jest.fn(async () => lockCode) } as any,
      {} as any,
      {} as any,
      {} as any,
    )

    await expect((action as BoxAction).run(box, { lockCode })).resolves.toBe(DONT_SYNC_AGAIN)
    expect(startBox).not.toHaveBeenCalled()
    expect(update).not.toHaveBeenCalled()
    expect(box.state).toBe(BoxState.STOPPED)
  })

  it('keeps a read-only restart retryable when the live capability probe is unavailable', async () => {
    const ownRunnerId = 'runner-own-1'
    const box = new Box('region-1', 'readonly-probe-box')
    box.runnerId = ownRunnerId
    box.state = BoxState.STOPPED
    box.desiredState = BoxDesiredState.STARTED
    box.pending = true
    box.volumes = [{ volumeId: 'volume-1', mountPath: '/data', readOnly: true }] as any

    const startBox = jest.fn(async () => undefined)
    const runnerInfo = jest.fn(async () => {
      throw new Error('network unavailable')
    })
    const lockCode = new LockCode('lock-readonly-probe')
    const update = jest.fn(async (_id: string, opts: { updateData: Partial<Box> }) => {
      Object.assign(box, opts.updateData)
      return box
    })
    const action = new BoxStartAction(
      {
        findOneOrFail: jest.fn(async () => ({
          id: ownRunnerId,
          state: RunnerState.READY,
          capabilities: ['volume-mount-options'],
        })),
      } as any,
      { create: jest.fn(async () => ({ startBox, runnerInfo })) } as any,
      { update } as any,
      { findOne: jest.fn(async () => ({ boxMetadata: {} })) } as any,
      { getOrThrow: () => 1 } as any,
      { getCode: jest.fn(async () => lockCode) } as any,
      {} as any,
      {} as any,
      {} as any,
    )

    await expect((action as BoxAction).run(box, { lockCode })).resolves.toBe(DONT_SYNC_AGAIN)
    expect(startBox).not.toHaveBeenCalled()
    expect(update).not.toHaveBeenCalled()
    expect(box.state).toBe(BoxState.STOPPED)
  })

  it('moves a stopped box with no runner to ERROR (cross-runner recovery is not supported)', async () => {
    const box = new Box('region-1', 'orphan-box')
    box.runnerId = null
    box.state = BoxState.STOPPED
    box.desiredState = BoxDesiredState.STARTED
    box.pending = true

    const runnerService = { findOneOrFail: jest.fn() }
    const runnerAdapterFactory = { create: jest.fn() }
    const lockCode = new LockCode('lock-2')
    const updatedFields: Partial<Box>[] = []
    const boxRepository = {
      updateWhere: jest.fn(async (_id: string, opts: { updateData: Partial<Box> }) => {
        updatedFields.push(opts.updateData)
        return { ...box, ...opts.updateData }
      }),
    }
    const redisLockProvider = { getCode: jest.fn(async () => lockCode) }
    const organizationService = {
      findOne: jest.fn(async () => ({ boxMetadata: {} })),
      readBoxCreationPolicy: jest
        .fn()
        .mockResolvedValue({ nestedVirtualizationEnabled: false, nativeVmmEnabled: false }),
    }

    const action = new BoxStartAction(
      runnerService as any,
      runnerAdapterFactory as any,
      boxRepository as any,
      organizationService as any,
      { getOrThrow: () => 1 } as any,
      redisLockProvider as any,
      {} as any,
      {} as any,
      {} as any,
    )

    await (action as BoxAction).run(box, { lockCode })

    // No runner lookup or adapter creation: there is no runner to recover onto.
    expect(runnerService.findOneOrFail).not.toHaveBeenCalled()
    expect(runnerAdapterFactory.create).not.toHaveBeenCalled()
    expect(updatedFields.some((u) => u.state === BoxState.ERROR)).toBe(true)
  })
})

describe('BoxStartAction.handleRunnerBoxUnknownStateOnDesiredStateStart', () => {
  it('uses the refreshed Filestore target in both the create payload and start metadata', async () => {
    const box = new Box('region-1', 'filestore-create')
    box.runnerId = 'runner-1'
    box.image = 'boxlite/base'
    box.state = BoxState.UNKNOWN
    box.desiredState = BoxDesiredState.STARTED
    box.pending = true
    box.volumes = [
      {
        volumeId: 'volume-1',
        mountPath: '/data',
        filestore: { instance: 'ml-scratch', server: '10.0.0.7', export: '/vol1' },
      },
    ] as any
    const createBox: jest.Mock = jest.fn(async () => undefined)
    const lockCode = new LockCode('lock-filestore-create')
    const action = new BoxStartAction(
      { findOneOrFail: jest.fn(async () => ({ id: 'runner-1', state: RunnerState.READY })) } as any,
      { create: jest.fn(async () => ({ createBox })) } as any,
      { update: jest.fn(async () => box) } as any,
      {
        findOne: jest.fn(async () => ({ boxMetadata: {} })),
        readBoxCreationPolicy: jest
          .fn()
          .mockResolvedValue({ nestedVirtualizationEnabled: false, nativeVmmEnabled: false }),
      } as any,
      { getOrThrow: () => 1 } as any,
      { getCode: jest.fn(async () => lockCode) } as any,
      {} as any,
      { refFor: jest.fn(async (_runnerId, image) => image) } as any,
      { resolve: jest.fn().mockResolvedValue({ server: '10.0.0.9', export: '/vol2' }) } as any,
    )

    await (action as BoxAction).run(box, { lockCode })

    const [dispatchBox, , metadata] = createBox.mock.calls[0]
    const refreshed = { instance: 'ml-scratch', server: '10.0.0.9', export: '/vol2' }
    expect(dispatchBox.volumes[0].filestore).toEqual(refreshed)
    expect(JSON.parse(metadata.volumes)[0].filestore).toEqual(refreshed)
    expect(box.volumes[0].filestore.server).toBe('10.0.0.7')
  })

  function createFixture(apiVersion: '0' | '2') {
    const runnerId = 'runner-boot-1'

    const box = new Box('region-1', 'fresh-box')
    box.runnerId = runnerId
    box.image = 'boxlite/base'
    box.state = BoxState.UNKNOWN
    box.desiredState = BoxDesiredState.STARTED
    box.pending = true

    const runner = { id: runnerId, state: RunnerState.READY, apiVersion } as Runner
    const runnerService = { findOneOrFail: jest.fn(async () => runner) }

    const createBox = jest.fn(async () => undefined)
    const runnerAdapterFactory = { create: jest.fn(async () => ({ createBox }) as any) }

    const lockCode = new LockCode('lock-boot-1')
    const updatedFields: Partial<Box>[] = []
    const boxRepository = {
      update: jest.fn(async (_id: string, opts: { updateData: Partial<Box> }) => {
        updatedFields.push(opts.updateData)
        return box
      }),
    }
    const redisLockProvider = { getCode: jest.fn(async () => lockCode) }
    const organizationService = {
      findOne: jest.fn(async () => ({ boxMetadata: {} })),
      readBoxCreationPolicy: jest
        .fn()
        .mockResolvedValue({ nestedVirtualizationEnabled: false, nativeVmmEnabled: false }),
    }

    const action = new BoxStartAction(
      runnerService as any,
      runnerAdapterFactory as any,
      boxRepository as any,
      organizationService as any,
      { getOrThrow: () => 1 } as any,
      redisLockProvider as any,
      {} as any,
      {} as any,
      {} as any,
    )

    return { action, box, lockCode, createBox, updatedFields, boxRepository, redisLockProvider }
  }

  it('boots an unknown box via runnerAdapter.createBox and moves it to CREATING', async () => {
    const { action, box, lockCode, createBox, updatedFields } = createFixture('2')
    const result = await action.run(box, { lockCode })
    expect(createBox).toHaveBeenCalledWith(box, 'boxlite/base', expect.any(Object), {
      nestedVirtualization: false,
      nativeVmm: false,
      fenceCommittedSnapshot: false,
    })
    expect(result).toBe(SYNC_AGAIN)
    expect(updatedFields.some((u) => u.state === BoxState.CREATING)).toBe(true)
  })

  it('does not write CREATING if the lock changed owners during reconnect', async () => {
    const { action, box, lockCode, createBox, boxRepository, redisLockProvider } = createFixture('2')
    createBox.mockImplementationOnce(async () => {
      redisLockProvider.getCode.mockResolvedValue(new LockCode('new-owner'))
    })
    await action.run(box, { lockCode }, true)
    expect(createBox).toHaveBeenCalledTimes(1)
    expect(boxRepository.update).not.toHaveBeenCalled()
  })

  it.each(['0', '2'] as const)('propagates a terminal lock read failure on v%s', async (version) => {
    const { action, box, lockCode, createBox, redisLockProvider } = createFixture(version)
    createBox.mockImplementationOnce(async () => {
      redisLockProvider.getCode.mockRejectedValue(new Error('lock read failed'))
    })
    await expect(action.run(box, { lockCode })).rejects.toThrow('lock read failed')
  })

  it('propagates a CREATING write failure after a successful lock check', async () => {
    const { action, box, lockCode, boxRepository } = createFixture('2')
    boxRepository.update.mockRejectedValue(new Error('write failed'))
    await expect(action.run(box, { lockCode })).rejects.toThrow('write failed')
  })

  it('moves an unknown box with no image to ERROR without calling createBox', async () => {
    const runnerId = 'runner-boot-2'

    const box = new Box('region-1', 'imageless-box')
    box.runnerId = runnerId
    box.state = BoxState.UNKNOWN
    box.desiredState = BoxDesiredState.STARTED
    box.pending = true

    const runner = { id: runnerId, state: RunnerState.READY } as Runner
    const runnerService = { findOneOrFail: jest.fn(async () => runner) }

    const createBox = jest.fn(async () => undefined)
    const runnerAdapterFactory = { create: jest.fn(async () => ({ createBox }) as any) }

    const lockCode = new LockCode('lock-boot-2')
    const updatedFields: Partial<Box>[] = []
    const boxRepository = {
      updateWhere: jest.fn(async (_id: string, opts: { updateData: Partial<Box> }) => {
        updatedFields.push(opts.updateData)
        return { ...box, ...opts.updateData }
      }),
    }
    const redisLockProvider = { getCode: jest.fn(async () => lockCode) }
    const organizationService = {
      findOne: jest.fn(async () => ({ boxMetadata: {} })),
      readBoxCreationPolicy: jest
        .fn()
        .mockResolvedValue({ nestedVirtualizationEnabled: false, nativeVmmEnabled: false }),
    }

    const action = new BoxStartAction(
      runnerService as any,
      runnerAdapterFactory as any,
      boxRepository as any,
      organizationService as any,
      { getOrThrow: () => 1 } as any,
      redisLockProvider as any,
      {} as any,
      {} as any,
      {} as any,
    )

    await (action as BoxAction).run(box, { lockCode })

    expect(createBox).not.toHaveBeenCalled()
    expect(updatedFields.some((u) => u.state === BoxState.ERROR)).toBe(true)
  })
})

describe('BoxStartAction image dispatch', () => {
  const CURATED = 'ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0'
  const PINNED = `ghcr.io/boxlite-ai/boxlite-agent-base@sha256:${'a'.repeat(64)}`

  async function dispatch(image: string, imageIsOrgOwned: boolean, replaceLock = false) {
    const box = new Box('region-1', 'fresh-box')
    box.runnerId = 'runner-1'
    box.image = image
    box.imageIsOrgOwned = imageIsOrgOwned
    box.state = BoxState.UNKNOWN
    box.desiredState = BoxDesiredState.STARTED

    const createBox = jest.fn(async () => undefined)
    const curatedImagePins = { refFor: jest.fn(async () => PINNED) }
    const lockCode = new LockCode('lock-dispatch')
    let owner = lockCode
    const update = jest.fn(async () => box)
    const action = new BoxStartAction(
      { findOneOrFail: jest.fn(async () => ({ id: 'runner-1', state: RunnerState.READY })) } as any,
      { create: jest.fn(async () => ({ createBox })) } as any,
      { update } as any,
      {
        findOne: jest.fn(async () => ({ boxMetadata: {} })),
        readBoxCreationPolicy: async () => {
          if (replaceLock) owner = new LockCode('replacement')
          return { nestedVirtualizationEnabled: false, nativeVmmEnabled: false }
        },
      } as any,
      { getOrThrow: () => 1 } as any,
      { getCode: async () => owner } as any,
      {} as any,
      curatedImagePins as any,
      {} as any,
    )

    await (action as BoxAction).run(box, { lockCode })
    return { box, createBox, curatedImagePins, update }
  }

  it('skips creation when the lock changes during the organization policy lookup', async () => {
    const { createBox, update } = await dispatch(CURATED, false, true)
    expect(createBox).not.toHaveBeenCalled()
    expect(update).not.toHaveBeenCalled()
  })

  /**
   * A runner re-resolves a tag for every new disk. Handing it the build it
   * already booted is what keeps a curated box on that runner's cache.
   */
  it('hands the runner the build it already booted for a curated tag', async () => {
    const { box, createBox, curatedImagePins } = await dispatch(CURATED, false)

    expect(curatedImagePins.refFor).toHaveBeenCalledWith('runner-1', CURATED)
    expect(createBox).toHaveBeenCalledWith(box, PINNED, expect.any(Object), {
      nestedVirtualization: false,
      nativeVmm: false,
      fenceCommittedSnapshot: false,
    })
    expect(box.image).toBe(CURATED)
  })

  it('hands a tenant image over as the resolver left it', async () => {
    const { box, createBox, curatedImagePins } = await dispatch('quay.io/acme/app:v1', true)

    expect(curatedImagePins.refFor).not.toHaveBeenCalled()
    expect(createBox).toHaveBeenCalledWith(box, 'quay.io/acme/app:v1', expect.any(Object), {
      nestedVirtualization: false,
      nativeVmm: false,
      fenceCommittedSnapshot: false,
    })
  })
})
