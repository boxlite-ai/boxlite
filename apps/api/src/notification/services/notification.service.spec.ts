/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { NotificationService } from './notification.service'
import { BoxStateUpdatedEvent } from '../../box/events/box-state-updated.event'
import { BoxState } from '../../box/enums/box-state.enum'
import { Box } from '../../box/entities/box.entity'

describe('NotificationService box state events', () => {
  function makeService() {
    const updatedAt = new Date('2026-12-01T00:00:00.000Z')
    const box = Object.assign(new Box('us', 'box-1'), { id: 'box-id-1', updatedAt })
    const notificationEmitter = { emitBoxStateUpdated: jest.fn() }
    const boxService = { toBoxDto: jest.fn().mockResolvedValue({ id: 'box-id-1' }) }
    const service = new NotificationService(
      notificationEmitter as never,
      {} as never,
      boxService as never,
      { publish: jest.fn().mockResolvedValue(1) } as never,
    )
    return { service, box, updatedAt, notificationEmitter, boxService }
  }

  it.each([BoxState.DESTROYING, BoxState.DESTROYED])(
    'enriches a terminal %s event from a full DTO read without activity options',
    async (newState) => {
      const { service, box, notificationEmitter, boxService } = makeService()

      await service.handleBoxStateUpdated(new BoxStateUpdatedEvent(box, BoxState.STOPPED, newState))

      expect(boxService.toBoxDto).toHaveBeenCalledWith(box)
      expect(notificationEmitter.emitBoxStateUpdated).toHaveBeenCalledWith(
        { id: 'box-id-1' },
        BoxState.STOPPED,
        newState,
      )
    },
  )

  it('serves a non-terminal event the activity timestamp without a full enrichment read', async () => {
    const { service, box, updatedAt, notificationEmitter, boxService } = makeService()

    await service.handleBoxStateUpdated(new BoxStateUpdatedEvent(box, BoxState.CREATING, BoxState.STARTED))

    expect(boxService.toBoxDto).toHaveBeenCalledWith(box, { lastActivityAt: updatedAt })
    expect(notificationEmitter.emitBoxStateUpdated).toHaveBeenCalledWith(
      { id: 'box-id-1' },
      BoxState.CREATING,
      BoxState.STARTED,
    )
  })
})
