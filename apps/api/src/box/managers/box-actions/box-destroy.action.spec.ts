/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BoxDestroyAction } from './box-destroy.action'
import { BoxState } from '../../enums/box-state.enum'
import { BoxDesiredState } from '../../enums/box-desired-state.enum'
import { RunnerState } from '../../enums/runner-state.enum'
import { SYNC_AGAIN } from './box.action'

describe('BoxDestroyAction', () => {
  it('returns the apiVersion of the Runner it already read', async () => {
    const runner = { id: 'runner-1', state: RunnerState.READY, apiVersion: '2' }
    const adapter = {
      boxInfo: jest.fn().mockResolvedValue({ state: BoxState.STOPPED }),
      destroyBox: jest.fn().mockResolvedValue(undefined),
    }
    const action = new BoxDestroyAction(
      { findOneOrFail: jest.fn().mockResolvedValue(runner) } as never,
      { create: jest.fn().mockResolvedValue(adapter) } as never,
      {} as never,
      {} as never,
    )
    jest.spyOn(action as any, 'updateBoxState').mockResolvedValue(undefined)
    const box = {
      id: 'box-1',
      runnerId: runner.id,
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.DESTROYED,
      pending: true,
    } as never

    await expect(action.run(box, {} as never)).resolves.toEqual({
      syncState: SYNC_AGAIN,
      runnerApiVersion: '2',
    })
  })
})
