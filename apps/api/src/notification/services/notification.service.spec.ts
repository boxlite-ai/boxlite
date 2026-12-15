/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { NotificationService } from './notification.service'
import { BoxStateUpdatedEvent } from '../../box/events/box-state-updated.event'
import { BoxDesiredStateUpdatedEvent } from '../../box/events/box-desired-state-updated.event'
import { BoxState } from '../../box/enums/box-state.enum'
import { BoxDesiredState } from '../../box/enums/box-desired-state.enum'
import { BoxCreationAdmission } from '../../box/enums/box-creation-admission.enum'
import { Box } from '../../box/entities/box.entity'

describe('NotificationService commercial admission', () => {
  function makeService() {
    const boxService = { toBoxDto: jest.fn().mockResolvedValue({ id: 'box-1' }) }
    const emitter = { emitBoxCreated: jest.fn() }
    const service = new NotificationService(emitter as never, {} as never, boxService as never, {} as never)
    return { service, boxService, emitter }
  }

  it('withholds a pending create notification', async () => {
    const { service, boxService, emitter } = makeService()

    await service.handleBoxCreated({ box: { creationAdmission: BoxCreationAdmission.PENDING } } as never)

    expect(boxService.toBoxDto).not.toHaveBeenCalled()
    expect(emitter.emitBoxCreated).not.toHaveBeenCalled()
  })

  it('publishes the create notification after admission', async () => {
    const { service, emitter } = makeService()

    await service.handleBoxAdmitted({ box: { creationAdmission: BoxCreationAdmission.ADMITTED } } as never)

    expect(emitter.emitBoxCreated).toHaveBeenCalledWith({ id: 'box-1' })
  })

  it('publishes the create notification for an admitted box on the created event', async () => {
    const { service, boxService, emitter } = makeService()

    await service.handleBoxCreated({ box: { creationAdmission: BoxCreationAdmission.ADMITTED } } as never)

    expect(boxService.toBoxDto).toHaveBeenCalledWith({ creationAdmission: BoxCreationAdmission.ADMITTED })
    expect(emitter.emitBoxCreated).toHaveBeenCalledWith({ id: 'box-1' })
  })
})

describe('NotificationService box state events', () => {
  function makeService() {
    const updatedAt = new Date('2026-12-01T00:00:00.000Z')
    const box = Object.assign(new Box('us', 'box-1'), { id: 'box-id-1', updatedAt })
    const notificationEmitter = { emitBoxStateUpdated: jest.fn(), emitBoxDesiredStateUpdated: jest.fn() }
    const boxService = { toBoxDto: jest.fn().mockResolvedValue({ id: 'box-id-1' }) }
    const publish = jest.fn().mockResolvedValue(1)
    const service = new NotificationService(
      notificationEmitter as never,
      {} as never,
      boxService as never,
      { publish } as never,
    )
    return { service, box, updatedAt, notificationEmitter, boxService, publish }
  }

  it('keeps webhook attribution out of the readiness and dashboard payloads', async () => {
    const { service, box, publish, notificationEmitter } = makeService()
    const event = new BoxStateUpdatedEvent(box, BoxState.CREATING, BoxState.ERROR, { reason: 'create_timeout' })

    await service.handleBoxStateUpdated(event)

    expect(Object.keys(JSON.parse(publish.mock.calls[0][1])).sort()).toEqual(['box', 'newState', 'oldState'])
    expect(notificationEmitter.emitBoxStateUpdated).toHaveBeenCalledWith({ id: box.id }, 'creating', 'error')
  })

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

  // External dashboards must not observe a Box they never received a
  // created/admitted event for, in either state event shape.
  it.each([BoxCreationAdmission.PENDING, BoxCreationAdmission.REJECTED])(
    'withholds the state event dashboard emission for a %s box',
    async (admission) => {
      const { service, box, notificationEmitter, boxService } = makeService()
      box.creationAdmission = admission

      await service.handleBoxStateUpdated(new BoxStateUpdatedEvent(box, BoxState.CREATING, BoxState.STARTED))

      expect(notificationEmitter.emitBoxStateUpdated).not.toHaveBeenCalled()
      expect(boxService.toBoxDto).not.toHaveBeenCalled()
    },
  )

  it.each([BoxCreationAdmission.PENDING, BoxCreationAdmission.REJECTED])(
    'withholds the desired-state event dashboard emission for a %s box',
    async (admission) => {
      const { service, box, notificationEmitter, boxService } = makeService()
      box.creationAdmission = admission

      await service.handleBoxDesiredStateUpdated(
        new BoxDesiredStateUpdatedEvent(box, BoxDesiredState.STARTED, BoxDesiredState.STOPPED),
      )

      expect(notificationEmitter.emitBoxDesiredStateUpdated).not.toHaveBeenCalled()
      expect(boxService.toBoxDto).not.toHaveBeenCalled()
    },
  )
})
