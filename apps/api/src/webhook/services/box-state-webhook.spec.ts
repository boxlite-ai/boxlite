/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { EventEmitter2 } from '@nestjs/event-emitter'
import { BoxEvents } from '../../box/constants/box-events.constants'
import { Box } from '../../box/entities/box.entity'
import { BoxCreationAdmission } from '../../box/enums/box-creation-admission.enum'
import { BoxDesiredState } from '../../box/enums/box-desired-state.enum'
import { BoxState } from '../../box/enums/box-state.enum'
import { RunnerState } from '../../box/enums/runner-state.enum'
import { BoxDestroyAction } from '../../box/managers/box-actions/box-destroy.action'
import { BoxStartAction } from '../../box/managers/box-actions/box-start.action'
import { BoxStopAction } from '../../box/managers/box-actions/box-stop.action'
import { BoxManager } from '../../box/managers/box.manager'
import { BoxRepository } from '../../box/repositories/box.repository'
import { BoxService } from '../../box/services/box.service'
import { Context } from '../../common/context/context'
import { PlatformReason } from '../../common/context/platform-reason.enum'
import { WebhookEventHandlerService } from './webhook-event-handler.service'

// Keep the request, action, state event and public payload real. Hold the
// manager callback until the test chooses which committed Box it reads.
function lifecycle() {
  const box = Object.assign(new Box('region-1'), {
    organizationId: 'org-1',
    runnerId: 'runner-1',
    state: BoxState.STARTED,
    desiredState: BoxDesiredState.STARTED,
    pending: false,
    updatedAt: new Date('2026-12-01T00:00:00Z'),
    errorReason: 'private error text',
    recoverable: true,
  })
  const events = new EventEmitter2()
  const sendWebhook = jest.fn()
  const handler = new WebhookEventHandlerService({ isEnabled: () => true, sendWebhook } as never)
  events.on(BoxEvents.STATE_UPDATED, (event) => handler.handleBoxStateUpdated(event))
  // Exercise the repository's stop transition and event attribution. Stub
  // storage below both update paths so they never call back into each other.
  const update = {
    update: jest.fn().mockReturnThis(),
    set: jest.fn().mockReturnThis(),
    where: jest.fn().mockReturnThis(),
    returning: jest.fn().mockReturnThis(),
    execute: async () => ({ raw: [{ updatedAt: new Date(box.updatedAt.getTime() + 1) }] }),
  }
  const storage = {
    findOne: async (entity: unknown) => (entity === Box ? box : { draining: false }),
    createQueryBuilder: () => update,
    upsert: jest.fn(),
    query: jest.fn(),
  }
  const transactionManager = { transaction: (work: (em: typeof storage) => unknown) => work(storage) }
  const repo = new BoxRepository({ getRepository: () => ({ manager: transactionManager }) } as never, events, {
    invalidateAndWait: jest.fn(),
  } as never)
  jest.spyOn(repo as any, 'updateWithLastActivity').mockResolvedValue(undefined)
  jest.spyOn(repo as any, 'withCreationAdmission').mockResolvedValue(undefined)
  jest.spyOn(repo, 'requestDestroy').mockImplementation(async () => Object.assign(box, Box.getSoftDeleteUpdate(box)))
  jest.spyOn(repo, 'hasPendingSourceExport').mockResolvedValue(false)
  jest
    .spyOn(repo, 'conditionalStartForProxy')
    .mockImplementation(async () => Object.assign(box, { desiredState: BoxDesiredState.STARTED, pending: true }))
  const read = jest.spyOn(repo, 'findWithCheckpointState').mockResolvedValue({ box, checkpointState: null })
  const service = Object.create(BoxService.prototype) as BoxService
  Object.assign(service, {
    findOneByIdOrName: async () => box,
    boxRepository: repo,
    logger: { log: jest.fn() },
    organizationService: { assertOrganizationIsNotSuspended: jest.fn() },
    eventEmitter: events,
  })
  const adapter = {
    stopBox: jest.fn(),
    startBox: jest.fn(),
    destroyBox: jest.fn(),
    assertFilestoreVolumeSupport: jest.fn(),
    boxInfo: jest.fn(),
  }
  const factory = { create: async () => adapter } as never
  const runners = {
    findOneOrFail: async () => ({ state: RunnerState.READY, apiVersion: '2' }),
    getRunnerApiVersion: async () => '2',
  } as never
  const locks = {
    lock: jest.fn().mockResolvedValue(true),
    unlock: jest.fn(),
    releaseLease: jest.fn(),
    getCode: jest.fn(),
  }
  locks.getCode.mockImplementation(() => locks.lock.mock.calls[0][2])
  const activity = { getLastActivityAt: async () => new Date(0) } as never
  const unused = {} as never
  const start = new BoxStartAction(
    runners,
    factory,
    repo,
    { findOne: async () => ({}) } as never,
    unused,
    locks as never,
    activity,
    unused,
    unused,
  )
  const stop = new BoxStopAction(runners, factory, repo, locks as never)
  const destroy = new BoxDestroyAction(runners, factory, repo, locks as never)
  const manager = new BoxManager(repo, runners, activity, locks as never, start, stop, destroy, unused, unused)
  let reconcile: () => Promise<void>
  events.on(BoxEvents.STOPPED, (event) => {
    reconcile = () => manager['handleBoxStoppedEvent'](event)
  })
  events.on(BoxEvents.STARTED, (event) => {
    reconcile = () => manager['handleBoxStartedEvent'](event)
  })
  events.on(BoxEvents.DESTROYED, (event) => {
    reconcile = () => manager['handleBoxDestroyedEvent'](event)
  })
  return { box, adapter, manager, read, repo, service, sendWebhook, reconcile: () => reconcile() }
}

describe('box.state.updated attribution', () => {
  it.each([
    [Context.user({ userId: 'private-user', authMethod: 'jwt' }), { actorKind: 'user' }],
    [Context.admin(), { actorKind: 'admin' }],
    [Context.platform(PlatformReason.ORG_SUSPENSION), { actorKind: 'platform', reason: 'org_suspension' }],
    [
      Context.platform(PlatformReason.BILLING_NEGATIVE, { lockTimeoutMs: 500 }),
      { actorKind: 'platform', reason: 'billing_negative' },
    ],
  ] as const)('publishes only known public stop fields for %j', async (ctx, fields) => {
    const { box, service, reconcile, sendWebhook, adapter, repo } = lifecycle()
    await service.stop(box.id, box.organizationId, ctx, true)
    await reconcile()

    expect(adapter.stopBox).toHaveBeenCalledWith(box.id, true)
    expect(sendWebhook.mock.calls[0]).toStrictEqual([
      box.organizationId,
      'box.state.updated',
      {
        event: 'box.state.updated',
        timestamp: expect.any(String),
        id: box.id,
        organizationId: box.organizationId,
        oldState: 'started',
        newState: 'stopping',
        updatedAt: box.updatedAt.toISOString(),
        ...fields,
      },
    ])

    await repo.update(box.id, { entity: box, updateData: { state: BoxState.STOPPED } })
    const completion = sendWebhook.mock.calls[1][2]
    expect(completion.newState).toBe('stopped')
    expect(completion).not.toHaveProperty('reason')
    expect(completion).not.toHaveProperty('actorKind')
  })

  it('recognizes an automatic resume', async () => {
    const { box, service, reconcile, sendWebhook } = lifecycle()
    Object.assign(box, { state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED })
    await service.ensureStartedForProxy(box.id, { id: box.organizationId } as never)
    await reconcile()
    expect(sendWebhook.mock.calls[0][2]).toMatchObject({
      newState: 'starting',
      actorKind: 'platform',
      reason: 'auto_resume',
    })
  })

  it('carries a CI deletion through the committed destroy snapshot', async () => {
    const { box, adapter, service, reconcile, sendWebhook } = lifecycle()
    adapter.boxInfo.mockResolvedValue({ state: BoxState.STARTED })
    await service.destroy(box.id, box.organizationId, Context.platform(PlatformReason.CI_RUNNER))
    await reconcile()
    expect(sendWebhook.mock.calls[0][2]).toMatchObject({
      newState: 'destroying',
      actorKind: 'platform',
      reason: 'ci_runner',
    })
  })

  it('does not attribute a newer stop to a delayed request', async () => {
    const { box, service, reconcile, sendWebhook, read } = lifecycle()
    await service.stop(box.id, box.organizationId, Context.platform(PlatformReason.ORG_SUSPENSION))
    const current = Object.assign(new Box(box.region), box, { updatedAt: new Date(box.updatedAt.getTime() + 1) })
    read.mockResolvedValue({ box: current, checkpointState: null })
    await reconcile()
    const payload = sendWebhook.mock.calls[0][2]
    expect(payload.newState).toBe('stopping')
    expect(payload).not.toHaveProperty('actorKind')
    expect(payload).not.toHaveProperty('reason')
  })

  it('identifies a creation timeout without leaking an error or inventing an actor', async () => {
    const { box, adapter, manager, sendWebhook } = lifecycle()
    Object.assign(box, { pending: true, state: BoxState.CREATING })
    adapter.boxInfo.mockResolvedValue({ state: BoxState.CREATING })
    await manager.syncInstanceState(box.id)
    const payload = sendWebhook.mock.calls[0][2]
    expect(payload).toMatchObject({ oldState: 'creating', newState: 'error', reason: 'create_timeout' })
    for (const key of ['actorKind', 'errorReason', 'recoverable']) expect(payload).not.toHaveProperty(key)
  })

  it.each([BoxCreationAdmission.PENDING, BoxCreationAdmission.REJECTED])(
    'keeps %s boxes private',
    async (admission) => {
      const { box, repo, sendWebhook } = lifecycle()
      Object.assign(box, { pending: true, state: BoxState.CREATING, creationAdmission: admission })
      await repo.update(box.id, {
        entity: box,
        updateData: { state: BoxState.ERROR },
        cause: { reason: 'create_timeout' },
      })
      expect(box.state).toBe(BoxState.ERROR)
      expect(sendWebhook).not.toHaveBeenCalled()
    },
  )
})
