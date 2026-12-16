/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { BoxStartAction } from './box-start.action'
import { DONT_SYNC_AGAIN } from './box.action'
import { Box } from '../../entities/box.entity'
import { BoxState } from '../../enums/box-state.enum'
import { BoxDesiredState } from '../../enums/box-desired-state.enum'
import { RunnerState } from '../../enums/runner-state.enum'
import { LockCode } from '../../common/redis-lock.provider'

describe('BoxStartAction committed create snapshot fallback', () => {
  it('uses a live read before dispatch when the runner has no CREATE_BOX job fence', async () => {
    const box = new Box('us', 'legacy-create')
    box.id = 'legacy-create-id'
    box.runnerId = 'runner-0'
    box.state = BoxState.UNKNOWN
    box.desiredState = BoxDesiredState.STARTED
    box.pending = true
    const live = { ...box, state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED }
    const boxRepository = {
      findWithCheckpointState: jest.fn().mockResolvedValue({ box: live, checkpointState: null }),
    }
    const runnerAdapterFactory = { create: jest.fn() }
    const action = new BoxStartAction(
      {
        findOneOrFail: jest.fn().mockResolvedValue({ apiVersion: '0', state: RunnerState.READY }),
      } as any,
      runnerAdapterFactory as any,
      boxRepository as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
    )

    await expect(action.run(box, { lockCode: new LockCode('lock-1') }, true)).resolves.toBe(DONT_SYNC_AGAIN)

    expect(boxRepository.findWithCheckpointState).toHaveBeenCalledWith(box.id)
    expect(runnerAdapterFactory.create).not.toHaveBeenCalled()
  })

  // A delayed BoxCreatedEvent can re-enter the start path after the desired
  // state moved on (the sync loop would have dispatched destroy instead).
  // Re-running start from a STOPPED row would pull the Box back up.
  it('does not restart a Box whose live desired state is no longer STARTED', async () => {
    const box = new Box('us', 'legacy-destroy')
    box.id = 'legacy-destroy-id'
    box.runnerId = 'runner-0'
    box.state = BoxState.UNKNOWN
    box.desiredState = BoxDesiredState.STARTED
    box.pending = true
    const live = { ...box, state: BoxState.STOPPED, desiredState: BoxDesiredState.DESTROYED }
    const boxRepository = {
      findWithCheckpointState: jest.fn().mockResolvedValue({ box: live, checkpointState: null }),
    }
    const organizationService = { findOne: jest.fn() }
    const runnerAdapterFactory = { create: jest.fn() }
    const action = new BoxStartAction(
      {
        findOneOrFail: jest.fn().mockResolvedValue({ apiVersion: '0', state: RunnerState.READY }),
      } as any,
      runnerAdapterFactory as any,
      boxRepository as any,
      organizationService as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
    )

    await expect(action.run(box, { lockCode: new LockCode('lock-1') }, true)).resolves.toBe(DONT_SYNC_AGAIN)

    expect(boxRepository.findWithCheckpointState).toHaveBeenCalledWith(box.id)
    // No recursion into the start path: no organization read, no adapter.
    expect(organizationService.findOne).not.toHaveBeenCalled()
    expect(runnerAdapterFactory.create).not.toHaveBeenCalled()
  })
})
