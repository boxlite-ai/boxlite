/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { EVENT_LISTENER_METADATA } from '@nestjs/event-emitter/dist/constants'
import { FindOperator, IsNull } from 'typeorm'
import { BoxEvents } from '../../box/constants/box-events.constants'
import { Box } from '../../box/entities/box.entity'
import { BoxCreationAdmission } from '../../box/enums/box-creation-admission.enum'
import { BoxDesiredState } from '../../box/enums/box-desired-state.enum'
import { BoxState } from '../../box/enums/box-state.enum'
import { BoxCreatedEvent } from '../../box/events/box-create.event'
import { BoxDesiredStateUpdatedEvent } from '../../box/events/box-desired-state-updated.event'
import { BoxResourcesUpdatedEvent } from '../../box/events/box-resources-updated.event'
import { BoxStateUpdatedEvent } from '../../box/events/box-state-updated.event'
import { BoxUsagePeriod } from '../entities/box-usage-period.entity'
import { UsageService } from './usage.service'

const box = {
  id: 'box-1',
  organizationId: 'org-1',
  region: 'us',
  cpu: 2,
  gpu: 1,
  mem: 4,
  disk: 10,
} as Box

const event = (newState: BoxState) => new BoxStateUpdatedEvent(box, BoxState.UNKNOWN, newState)

// Evaluates the operators the service actually queries with, so a changed
// predicate changes what the fake returns. Anything else throws rather than
// quietly matching — a silent default would let a query drift past these tests.
const satisfies = (actual: unknown, condition: unknown): boolean => {
  if (condition instanceof FindOperator) {
    switch (condition.type) {
      case 'isNull':
        return actual === null
      case 'not':
        return !satisfies(actual, condition.child ?? condition.value)
      default:
        throw new Error(`usage.service.spec: unsupported find operator "${condition.type}"`)
    }
  }
  return actual === condition
}

const makeService = (stored: BoxUsagePeriod[] = []) => {
  const applyUpdate = async (save, args: any[]) => {
    const [where, updateData] = args.length === 2 ? args : args.slice(1)
    const period = stored.find((candidate) =>
      Object.entries(where).every(([column, condition]) => satisfies((candidate as any)[column], condition)),
    )
    if (!period) return { affected: 0 }
    Object.assign(period, updateData)
    await save(period)
    return { affected: 1 }
  }
  const lease = {
    signal: new AbortController().signal,
    release: jest.fn().mockResolvedValue(undefined),
  }
  const transactionalEntityManager: any = {
    find: jest.fn().mockResolvedValue([]),
    findOne: jest.fn(
      async (_entity, { where }: any): Promise<any> =>
        stored.find((period) =>
          Object.entries(where).every(([column, condition]) => satisfies((period as any)[column], condition)),
        ),
    ),
    delete: jest.fn().mockResolvedValue(undefined),
    update: jest.fn(async (...args) => applyUpdate(transactionalEntityManager.save, args)),
    save: jest.fn().mockImplementation(async (value) => usagePeriodRepository.save(value)),
  }
  const usagePeriodRepository: any = {
    findOne: jest.fn(async ({ where }: any) =>
      stored.find((period) =>
        Object.entries(where).every(([column, condition]) => satisfies((period as any)[column], condition)),
      ),
    ),
    find: jest.fn().mockResolvedValue([]),
    update: jest.fn(async (...args) => applyUpdate(usagePeriodRepository.save, args)),
    save: jest.fn().mockImplementation(async (period) => period),
    createQueryBuilder: jest.fn(),
    manager: {
      transaction: jest.fn(async (callback) => callback(transactionalEntityManager)),
    },
  }
  const redisLockProvider = {
    acquireLease: jest.fn().mockResolvedValue(lease),
    waitForLease: jest.fn().mockResolvedValue(lease),
  }
  const boxRepository = { findOne: jest.fn() }
  const usageExportOutboxService = { enqueue: jest.fn().mockResolvedValue(0) }
  // The reconcile pass builds a left join through the query builder, which this
  // fake cannot stand in for; its behaviour is covered in
  // usage.service.integration.spec.ts against a real Postgres.
  const runnerRepository = { find: jest.fn().mockResolvedValue([]) }

  const service = new UsageService(
    usagePeriodRepository as any,
    redisLockProvider as any,
    boxRepository as any,
    usageExportOutboxService as any,
    runnerRepository as any,
  )

  return {
    service,
    usagePeriodRepository,
    redisLockProvider,
    usageExportOutboxService,
    lease,
    transactionalEntityManager,
    boxRepository,
  }
}

const OTHER_BOX_ID = 'box-2'

const openPeriod = (cpu = box.cpu, boxId = box.id) => ({ boxId, cpu, endAt: null }) as unknown as BoxUsagePeriod
const closedPeriod = (cpu = box.cpu, boxId = box.id) => ({ boxId, cpu, endAt: new Date() }) as unknown as BoxUsagePeriod

// Every handler below is reached only through an @OnEvent subscription; calling
// them directly proves the body, not that anything ever calls it.
describe('UsageService event subscriptions', () => {
  it.each([
    ['handleBoxStateUpdate', BoxEvents.STATE_UPDATED],
    ['handleBoxDesiredStateUpdate', BoxEvents.DESIRED_STATE_UPDATED],
  ])('subscribes %s to %s', (handler, expectedEvent) => {
    const subscriptions = Reflect.getMetadata(EVENT_LISTENER_METADATA, (UsageService.prototype as any)[handler])

    expect(subscriptions).toEqual([expect.objectContaining({ event: expectedEvent })])
  })
})

describe('UsageService.closeUsagePeriod', () => {
  it('closes an open period with one conditional UPDATE and no SELECT or entity save', async () => {
    const usagePeriodRepository = {
      update: jest.fn().mockResolvedValue({ affected: 1 }),
      findOne: jest.fn(),
      save: jest.fn(),
    }
    const service = new UsageService(usagePeriodRepository as any, {} as any, {} as any, {} as any, {} as any)
    const endAt = new Date('2026-11-27T00:00:00.000Z')

    await (service as any).closeUsagePeriod('box-1', undefined, endAt)

    expect(usagePeriodRepository.update).toHaveBeenCalledWith({ boxId: 'box-1', endAt: IsNull() }, { endAt })
    expect(usagePeriodRepository.findOne).not.toHaveBeenCalled()
    expect(usagePeriodRepository.save).not.toHaveBeenCalled()
  })

  it('uses the caller transaction for the conditional UPDATE', async () => {
    const manager = { update: jest.fn().mockResolvedValue({ affected: 1 }), findOne: jest.fn(), save: jest.fn() }
    const service = new UsageService({} as any, {} as any, {} as any, {} as any, {} as any)
    const endAt = new Date('2026-11-27T00:00:00.000Z')

    await (service as any).closeUsagePeriod('box-1', manager, endAt)

    expect(manager.update).toHaveBeenCalledWith(BoxUsagePeriod, { boxId: 'box-1', endAt: IsNull() }, { endAt })
    expect(manager.findOne).not.toHaveBeenCalled()
    expect(manager.save).not.toHaveBeenCalled()
  })
})

describe('UsageService.handleBoxStateUpdate', () => {
  // Transitions that never change billing (provisioning, resuming from ERROR)
  // must not touch the lock or the periods at all.
  it.each([BoxState.UNKNOWN, BoxState.CREATING, BoxState.STARTING, BoxState.ARCHIVING])(
    'ignores a transition into %s without acquiring the box lease',
    async (newState) => {
      const { service, redisLockProvider, usagePeriodRepository } = makeService()

      await service.handleBoxStateUpdate(event(newState))

      expect(redisLockProvider.waitForLease).not.toHaveBeenCalled()
      expect(usagePeriodRepository.save).not.toHaveBeenCalled()
    },
  )

  it('cancels a pending lock wait during application shutdown', async () => {
    const { service, redisLockProvider } = makeService()
    redisLockProvider.waitForLease.mockImplementation(
      (_key: string, _ttl: number, signal: AbortSignal) =>
        new Promise((_resolve, reject) => {
          signal.addEventListener('abort', () => reject(signal.reason), { once: true })
        }),
    )

    const handling = service.handleBoxStateUpdate(event(BoxState.STARTED)).catch((error) => error)
    await Promise.resolve()
    await service.onApplicationShutdown()

    await expect(handling).resolves.toEqual(expect.objectContaining({ message: 'UsageService is shutting down' }))
    expect(service.activeJobs.size).toBe(0)
  })

  it('opens a full-resource period when the box starts', async () => {
    const { service, usagePeriodRepository } = makeService()

    await service.handleBoxStateUpdate(event(BoxState.STARTED))

    expect(usagePeriodRepository.save).toHaveBeenCalledTimes(1)
    expect(usagePeriodRepository.save).toHaveBeenCalledWith(
      expect.objectContaining({
        boxId: 'box-1',
        organizationId: 'org-1',
        region: 'us',
        cpu: 2,
        gpu: 1,
        mem: 4,
        disk: 10,
        endAt: null,
      }),
    )
    // billing starts now, not at some inherited timestamp
    const [[opened]] = usagePeriodRepository.save.mock.calls
    expect(opened.startAt).toBeInstanceOf(Date)
    expect(Date.now() - opened.startAt.getTime()).toBeLessThan(5_000)
  })

  it('closes the previous period before opening a new one when the box starts', async () => {
    const stale = openPeriod()
    const { service, usagePeriodRepository } = makeService([stale])

    await service.handleBoxStateUpdate(event(BoxState.STARTED))

    const [closed, opened] = usagePeriodRepository.save.mock.calls.map(([period]) => period)
    expect(closed).toBe(stale)
    expect(stale.endAt).toBeInstanceOf(Date)
    expect(opened).toEqual(expect.objectContaining({ cpu: 2, endAt: null }))
  })

  it('switches stopped billing to started billing atomically at one timestamp', async () => {
    const stopped = openPeriod(0)
    const { service, usagePeriodRepository, transactionalEntityManager } = makeService([stopped])
    transactionalEntityManager.findOne.mockResolvedValue(stopped)

    await service.handleBoxStateUpdate(new BoxStateUpdatedEvent(box, BoxState.STOPPED, BoxState.STARTED))

    expect(usagePeriodRepository.manager.transaction).toHaveBeenCalledTimes(1)
    const [closed, opened] = transactionalEntityManager.save.mock.calls.map(([period]) => period)
    expect(closed).toBe(stopped)
    expect(opened.startAt).toEqual(closed.endAt)
  })

  it('never closes a period belonging to a different box', async () => {
    const otherBoxPeriod = openPeriod(box.cpu, OTHER_BOX_ID)
    const { service, usagePeriodRepository } = makeService([otherBoxPeriod])

    await service.handleBoxStateUpdate(event(BoxState.STARTED))

    // only the newly opened period is written; the other box keeps accruing
    expect(usagePeriodRepository.save).toHaveBeenCalledTimes(1)
    expect(otherBoxPeriod.endAt).toBeNull()
  })

  it('ignores a still-billing period owned by another box when this box lands in STOPPED', async () => {
    const otherBoxPeriod = openPeriod(box.cpu, OTHER_BOX_ID)
    const { service, usagePeriodRepository } = makeService([otherBoxPeriod])

    await service.handleBoxStateUpdate(event(BoxState.STOPPED))

    expect(usagePeriodRepository.save).not.toHaveBeenCalled()
    expect(otherBoxPeriod.endAt).toBeNull()
  })

  it('does not re-close an already closed period when the box is destroyed', async () => {
    const alreadyClosed = closedPeriod()
    const closedAt = alreadyClosed.endAt
    const { service, usagePeriodRepository } = makeService([alreadyClosed])

    await service.handleBoxStateUpdate(event(BoxState.DESTROYED))

    expect(usagePeriodRepository.save).not.toHaveBeenCalled()
    expect(alreadyClosed.endAt).toBe(closedAt)
  })

  it('closes the open period and reopens it disk-only when the box stops', async () => {
    const open = openPeriod()
    const { service, usagePeriodRepository } = makeService([open])

    await service.handleBoxStateUpdate(event(BoxState.STOPPING))

    const [closed, reopened] = usagePeriodRepository.save.mock.calls.map(([period]) => period)
    expect(closed).toBe(open)
    expect(closed.endAt).toBeInstanceOf(Date)
    // a stopped box keeps paying for disk, but not for cpu/gpu/mem
    expect(reopened).toEqual(expect.objectContaining({ cpu: 0, gpu: 0, mem: 0, disk: 10, endAt: null }))
  })

  it('closes the open period without reopening when the box is destroyed', async () => {
    const open = openPeriod()
    const { service, usagePeriodRepository } = makeService([open])

    await service.handleBoxStateUpdate(event(BoxState.DESTROYED))

    expect(usagePeriodRepository.save).toHaveBeenCalledTimes(1)
    expect(usagePeriodRepository.save).toHaveBeenCalledWith(open)
    expect(open.endAt).toBeInstanceOf(Date)
  })

  it('closes a still-billing period when the box lands in STOPPED without passing through STOPPING', async () => {
    const open = openPeriod()
    const { service, usagePeriodRepository } = makeService([open])

    await service.handleBoxStateUpdate(event(BoxState.STOPPED))

    const [closed, reopened] = usagePeriodRepository.save.mock.calls.map(([period]) => period)
    expect(closed).toBe(open)
    expect(closed.endAt).toBeInstanceOf(Date)
    expect(reopened).toEqual(expect.objectContaining({ cpu: 0, gpu: 0, mem: 0, disk: 10, endAt: null }))
  })

  it('leaves an already disk-only period alone when the box lands in STOPPED', async () => {
    // the box passed through STOPPING normally, so its open period already
    // charges no compute — reopening it would only add a spurious row
    const { service, usagePeriodRepository } = makeService([openPeriod(0)])

    await service.handleBoxStateUpdate(event(BoxState.STOPPED))

    expect(usagePeriodRepository.save).not.toHaveBeenCalled()
  })

  it('ignores a compute period that is already closed when the box lands in STOPPED', async () => {
    // only open periods are still accruing; a closed one must not be reopened
    const { service, usagePeriodRepository } = makeService([closedPeriod()])

    await service.handleBoxStateUpdate(event(BoxState.STOPPED))

    expect(usagePeriodRepository.save).not.toHaveBeenCalled()
  })

  it('closes the period when the box is destroyed but has not reached DESTROYED yet', async () => {
    const open = openPeriod()
    const { service, usagePeriodRepository } = makeService([open])

    await service.handleBoxStateUpdate(event(BoxState.DESTROYING))

    expect(usagePeriodRepository.save).toHaveBeenCalledTimes(1)
    expect(open.endAt).toBeInstanceOf(Date)
  })

  it.each([
    ['ERROR', BoxState.ERROR],
    ['ARCHIVED', BoxState.ARCHIVED],
    ['DESTROYED', BoxState.DESTROYED],
    ['DESTROYING', BoxState.DESTROYING],
  ])('stops billing when the box reaches %s', async (_label, state) => {
    const open = openPeriod()
    const { service, usagePeriodRepository } = makeService([open])

    await service.handleBoxStateUpdate(event(state))

    expect(usagePeriodRepository.save).toHaveBeenCalledTimes(1)
    expect(open.endAt).toBeInstanceOf(Date)
  })

  it.each([BoxState.CREATING, BoxState.STARTING])('does not acquire the per-box lock for %s', async (state) => {
    const { service, redisLockProvider, lease } = makeService()

    await service.handleBoxStateUpdate(event(state))

    expect(redisLockProvider.waitForLease).not.toHaveBeenCalled()
    expect(lease.release).not.toHaveBeenCalled()
  })

  it('does not reopen a period after lease ownership is lost while closing it', async () => {
    const open = openPeriod()
    const { service, usagePeriodRepository, lease } = makeService([open])
    const ownershipError = new Error('ownership was lost')
    const controller = new AbortController()
    lease.signal = controller.signal
    usagePeriodRepository.save.mockImplementationOnce(async (period) => {
      controller.abort(ownershipError)
      return period
    })

    await expect(service.handleBoxStateUpdate(event(BoxState.STARTED))).rejects.toBe(ownershipError)

    expect(usagePeriodRepository.save).toHaveBeenCalledTimes(1)
    expect(usagePeriodRepository.save).toHaveBeenCalledWith(open)
    expect(lease.release).toHaveBeenCalledTimes(1)
  })
})

describe('UsageService.handleBoxResourcesUpdate', () => {
  const started = { ...box, state: BoxState.STARTED, cpu: 4 } as Box

  it('keeps disk-only billing when a STARTED resource event arrives after stop', async () => {
    const diskOnly = Object.assign(openPeriod(0), { gpu: 0, mem: 0, disk: box.disk })
    const { service, transactionalEntityManager, usagePeriodRepository } = makeService([diskOnly])
    transactionalEntityManager.findOne.mockResolvedValueOnce({ ...box, state: BoxState.STOPPED })

    await service.handleBoxResourcesUpdate(new BoxResourcesUpdatedEvent(started))

    expect(diskOnly.endAt).toBeNull()
    expect(usagePeriodRepository.save).not.toHaveBeenCalled()
  })

  it.each([BoxState.DESTROYED, null])('does not reopen billing when the current box state is %s', async (state) => {
    const { service, transactionalEntityManager, usagePeriodRepository } = makeService()
    transactionalEntityManager.findOne.mockResolvedValueOnce(state === null ? null : { ...box, state })

    await service.handleBoxResourcesUpdate(new BoxResourcesUpdatedEvent(started))

    expect(usagePeriodRepository.save).not.toHaveBeenCalled()
  })

  it('switches to the current allocation and owner at the resource change timestamp', async () => {
    const previous = Object.assign(openPeriod(), {
      startAt: new Date('2026-11-27T00:00:00Z'),
      gpu: box.gpu,
      mem: box.mem,
      disk: box.disk,
    })
    const effectiveAt = new Date('2026-11-27T00:01:00Z')
    const { service, transactionalEntityManager } = makeService([previous])
    const current = { ...started, organizationId: 'org-2', region: 'eu' }
    transactionalEntityManager.findOne.mockResolvedValueOnce(current)

    await service.handleBoxResourcesUpdate(new BoxResourcesUpdatedEvent(started, effectiveAt))

    expect(previous.endAt).toEqual(effectiveAt)
    expect(transactionalEntityManager.save).toHaveBeenLastCalledWith(
      expect.objectContaining({
        boxId: box.id,
        cpu: 4,
        organizationId: 'org-2',
        region: 'eu',
        startAt: effectiveAt,
        endAt: null,
      }),
    )
  })

  it('ignores a delayed 4 CPU event after a newer resize to 6 CPUs', async () => {
    const previous = Object.assign(openPeriod(), { startAt: new Date('2026-11-27T00:00:00Z') })
    const { service, transactionalEntityManager } = makeService([previous])
    transactionalEntityManager.findOne.mockResolvedValueOnce({ ...started, cpu: 6 })

    await service.handleBoxResourcesUpdate(new BoxResourcesUpdatedEvent(started, new Date('2026-11-27T00:01:00Z')))

    expect(previous.endAt).toBeNull()
    expect(transactionalEntityManager.save).not.toHaveBeenCalled()
  })
})

describe('UsageService.handleBoxDesiredStateUpdate', () => {
  it('stops billing as soon as deletion is requested', async () => {
    const open = openPeriod()
    const { service, usagePeriodRepository } = makeService([open])

    await service.handleBoxDesiredStateUpdate(
      new BoxDesiredStateUpdatedEvent(box, BoxDesiredState.STARTED, BoxDesiredState.DESTROYED),
    )

    expect(usagePeriodRepository.save).toHaveBeenCalledWith(open)
    expect(open.endAt).toBeInstanceOf(Date)
  })

  it('keeps billing for a desired state that is not deletion', async () => {
    const { service, usagePeriodRepository } = makeService([openPeriod()])

    await service.handleBoxDesiredStateUpdate(
      new BoxDesiredStateUpdatedEvent(box, BoxDesiredState.STARTED, BoxDesiredState.STOPPED),
    )

    expect(usagePeriodRepository.save).not.toHaveBeenCalled()
  })

  it('releases the per-box lock it took', async () => {
    const { service, lease } = makeService([openPeriod()])

    await service.handleBoxDesiredStateUpdate(
      new BoxDesiredStateUpdatedEvent(box, BoxDesiredState.STARTED, BoxDesiredState.DESTROYED),
    )

    expect(lease.release).toHaveBeenCalledTimes(1)
  })
})

describe('UsageService.handleBoxAdmitted', () => {
  const admittedStarted = () => ({ ...box, state: BoxState.STARTED, creationAdmission: 'admitted' }) as Box
  // The chain the service builds for its single billing statement.
  const insertChain = () => ({
    insert: jest.fn().mockReturnThis(),
    into: jest.fn().mockReturnThis(),
    values: jest.fn().mockReturnThis(),
    onConflict: jest.fn().mockReturnThis(),
    execute: jest.fn().mockResolvedValue(undefined),
  })

  it('opens billing with one insert that yields to a period the STARTED handler already opened', async () => {
    const { service, boxRepository, usagePeriodRepository } = makeService()
    const chain = insertChain()
    boxRepository.findOne.mockResolvedValue(admittedStarted())
    usagePeriodRepository.createQueryBuilder.mockReturnValue(chain)

    await service.handleBoxAdmitted(new BoxCreatedEvent(admittedStarted()))

    expect(chain.into).toHaveBeenCalledWith(BoxUsagePeriod)
    expect(chain.values).toHaveBeenCalledWith(expect.objectContaining({ boxId: box.id, endAt: null, cpu: box.cpu }))
    expect(chain.onConflict).toHaveBeenCalledWith('("boxId") WHERE "endAt" IS NULL DO NOTHING')
    expect(chain.execute).toHaveBeenCalledTimes(1)
    // No read precedes the insert and no transaction wraps it, so the handler
    // issues the one statement it always did.
    expect(usagePeriodRepository.findOne).not.toHaveBeenCalled()
    expect(usagePeriodRepository.save).not.toHaveBeenCalled()
    expect(usagePeriodRepository.manager.transaction).not.toHaveBeenCalled()
  })

  it('leaves billing untouched while the Box is not started', async () => {
    const { service, redisLockProvider, boxRepository, usagePeriodRepository } = makeService()

    await service.handleBoxAdmitted(new BoxCreatedEvent({ ...box, state: BoxState.CREATING } as Box))

    expect(redisLockProvider.waitForLease).not.toHaveBeenCalled()
    expect(boxRepository.findOne).not.toHaveBeenCalled()
    expect(usagePeriodRepository.createQueryBuilder).not.toHaveBeenCalled()
  })
})

describe('UsageService.closeAndReopenUsagePeriods', () => {
  const previousPeriod = () =>
    Object.assign(new BoxUsagePeriod(), {
      id: 'period-1',
      boxId: box.id,
      organizationId: 'org-previous',
      region: 'us',
      startAt: new Date(Date.now() - 25 * 60 * 60 * 1000),
      endAt: null,
      cpu: 1,
      gpu: 0,
      mem: 2,
      disk: 5,
    })

  const currentBox = {
    ...box,
    organizationId: 'org-current',
    region: 'eu',
    state: BoxState.STARTED,
    cpu: 6,
    gpu: 2,
    mem: 12,
    disk: 80,
  } as Box

  it('rollover locks the current Box before the eligible open period and uses current attribution', async () => {
    const previous = previousPeriod()
    const { service, usagePeriodRepository, transactionalEntityManager, boxRepository } = makeService()
    usagePeriodRepository.find.mockResolvedValue([previous])
    boxRepository.findOne.mockResolvedValue(currentBox)
    transactionalEntityManager.findOne.mockResolvedValueOnce(currentBox).mockResolvedValueOnce(previous)

    await service.closeAndReopenUsagePeriods()

    expect(transactionalEntityManager.findOne).toHaveBeenNthCalledWith(1, Box, {
      where: { id: box.id },
      lock: { mode: 'pessimistic_write' },
      loadEagerRelations: false,
    })
    expect(transactionalEntityManager.findOne).toHaveBeenNthCalledWith(2, BoxUsagePeriod, {
      where: { id: previous.id, boxId: box.id, endAt: expect.anything() },
      lock: { mode: 'pessimistic_write' },
    })
    expect(boxRepository.findOne).not.toHaveBeenCalled()

    const [closed, opened] = transactionalEntityManager.save.mock.calls.map(([period]) => period)
    expect(closed).toBe(previous)
    expect(closed.endAt).toBeInstanceOf(Date)
    expect(opened.startAt).toEqual(closed.endAt)
    expect(opened).toEqual(
      expect.objectContaining({
        boxId: box.id,
        organizationId: currentBox.organizationId,
        region: currentBox.region,
        cpu: currentBox.cpu,
        gpu: currentBox.gpu,
        mem: currentBox.mem,
        disk: currentBox.disk,
        endAt: null,
      }),
    )
  })

  it('rollover skips a candidate that is no longer open when its transaction begins', async () => {
    const previous = previousPeriod()
    const { service, usagePeriodRepository, transactionalEntityManager, boxRepository } = makeService()
    usagePeriodRepository.find.mockResolvedValue([previous])
    boxRepository.findOne.mockResolvedValue(currentBox)
    transactionalEntityManager.findOne.mockResolvedValueOnce(currentBox).mockResolvedValueOnce(null)

    await service.closeAndReopenUsagePeriods()

    expect(transactionalEntityManager.save).not.toHaveBeenCalled()
    expect(previous.endAt).toBeNull()
  })
})

describe('UsageService lease lifecycle', () => {
  it('releases the archive lease when the transaction fails', async () => {
    const { service, usagePeriodRepository, lease } = makeService()
    const transactionError = new Error('archive transaction failed')
    usagePeriodRepository.manager.transaction.mockRejectedValue(transactionError)

    await expect(service.archiveUsagePeriods()).rejects.toBe(transactionError)

    expect(lease.release).toHaveBeenCalledTimes(1)
  })

  it('rolls back archive writes when lease ownership is lost before commit', async () => {
    const { service, usagePeriodRepository, usageExportOutboxService, lease, transactionalEntityManager } =
      makeService()
    const ownershipError = new Error('ownership was lost')
    const controller = new AbortController()
    lease.signal = controller.signal
    const period = { id: 'period-1' } as BoxUsagePeriod
    transactionalEntityManager.find.mockResolvedValue([period])
    usageExportOutboxService.enqueue.mockImplementation(async () => {
      controller.abort(ownershipError)
    })
    let committed = false
    usagePeriodRepository.manager.transaction.mockImplementation(async (callback) => {
      const result = await callback(transactionalEntityManager)
      committed = true
      return result
    })

    await expect(service.archiveUsagePeriods()).rejects.toBe(ownershipError)

    expect(transactionalEntityManager.delete).toHaveBeenCalledWith(BoxUsagePeriod, [period.id])
    expect(transactionalEntityManager.save).toHaveBeenCalledTimes(1)
    expect(usageExportOutboxService.enqueue).toHaveBeenCalledTimes(1)
    expect(committed).toBe(false)
    expect(lease.release).toHaveBeenCalledTimes(1)
  })
})

describe('UsageService reconciliation from ERROR', () => {
  const makeInsertBuilder = () => {
    const execute = jest.fn().mockResolvedValue(undefined)
    const onConflict = jest.fn().mockReturnValue({ execute })
    const values = jest.fn().mockReturnValue({ onConflict })
    const into = jest.fn().mockReturnValue({ values })
    const insert = jest.fn().mockReturnValue({ into })
    return { builder: { insert }, insert, into, values, onConflict, execute }
  }

  it('reopens disk-only billing idempotently on ERROR -> STOPPED when the live row is admitted and not destroyed', async () => {
    const { service, boxRepository, usagePeriodRepository } = makeService()
    const qb = makeInsertBuilder()
    usagePeriodRepository.createQueryBuilder.mockReturnValue(qb.builder)
    const live = {
      ...box,
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STOPPED,
      creationAdmission: BoxCreationAdmission.ADMITTED,
    } as Box
    boxRepository.findOne.mockResolvedValue(live)

    await service.handleBoxStateUpdate(new BoxStateUpdatedEvent(live, BoxState.ERROR, BoxState.STOPPED))
    await service.handleBoxStateUpdate(new BoxStateUpdatedEvent(live, BoxState.ERROR, BoxState.STOPPED))

    expect(boxRepository.findOne).toHaveBeenCalledWith({ where: { id: box.id } })
    expect(usagePeriodRepository.save).not.toHaveBeenCalled()
    expect(qb.values).toHaveBeenCalledWith(expect.objectContaining({ boxId: box.id, cpu: 0, gpu: 0, mem: 0, disk: 10 }))
    expect(qb.onConflict).toHaveBeenCalledWith('("boxId") WHERE "endAt" IS NULL DO NOTHING')
    expect(qb.execute).toHaveBeenCalledTimes(2)
  })

  it.each([
    ['DESTROYED state', { state: BoxState.DESTROYED, desiredState: BoxDesiredState.DESTROYED }],
    ['DESTROYED desiredState', { state: BoxState.STOPPED, desiredState: BoxDesiredState.DESTROYED }],
    ['STARTED state', { state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED }],
    [
      'PENDING admission',
      {
        state: BoxState.STOPPED,
        desiredState: BoxDesiredState.STOPPED,
        creationAdmission: BoxCreationAdmission.PENDING,
      },
    ],
  ])('opens zero disk usage periods on ERROR -> STOPPED when live row has %s', async (_label, liveOverrides) => {
    const { service, boxRepository, usagePeriodRepository } = makeService()
    const qb = makeInsertBuilder()
    usagePeriodRepository.createQueryBuilder.mockReturnValue(qb.builder)
    boxRepository.findOne.mockResolvedValue({
      ...box,
      creationAdmission: BoxCreationAdmission.ADMITTED,
      ...liveOverrides,
    })

    await service.handleBoxStateUpdate(new BoxStateUpdatedEvent(box, BoxState.ERROR, BoxState.STOPPED))

    expect(qb.execute).not.toHaveBeenCalled()
    expect(usagePeriodRepository.save).not.toHaveBeenCalled()
  })

  it.each([
    ['DESTROYED state', { state: BoxState.DESTROYED, desiredState: BoxDesiredState.DESTROYED }],
    ['DESTROYED desiredState', { state: BoxState.STARTED, desiredState: BoxDesiredState.DESTROYED }],
    ['STOPPED state', { state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED }],
    ['missing row', null],
  ])('opens zero compute usage periods on ERROR -> STARTED when live row is %s', async (_label, liveOverrides) => {
    const { service, boxRepository, usagePeriodRepository } = makeService()
    boxRepository.findOne.mockResolvedValue(
      liveOverrides === null ? null : { ...box, creationAdmission: BoxCreationAdmission.ADMITTED, ...liveOverrides },
    )
    const admittedSnapshot = { ...box, creationAdmission: BoxCreationAdmission.ADMITTED } as Box

    await service.handleBoxStateUpdate(new BoxStateUpdatedEvent(admittedSnapshot, BoxState.ERROR, BoxState.STARTED))

    expect(boxRepository.findOne).toHaveBeenCalledWith({ where: { id: box.id } })
    expect(usagePeriodRepository.save).not.toHaveBeenCalled()
  })

  it('reopens compute billing on ERROR -> STARTED when the live row is admitted, STARTED, and not destroyed', async () => {
    const { service, boxRepository, usagePeriodRepository } = makeService()
    const live = {
      ...box,
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      creationAdmission: BoxCreationAdmission.ADMITTED,
    } as Box
    boxRepository.findOne.mockResolvedValue(live)

    await service.handleBoxStateUpdate(new BoxStateUpdatedEvent(live, BoxState.ERROR, BoxState.STARTED))

    expect(boxRepository.findOne).toHaveBeenCalledWith({ where: { id: box.id } })
    expect(usagePeriodRepository.save).toHaveBeenCalledWith(
      expect.objectContaining({ boxId: box.id, cpu: 2, gpu: 1, mem: 4, disk: 10, endAt: null }),
    )
  })
})
