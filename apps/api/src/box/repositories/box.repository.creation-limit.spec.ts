/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import crypto from 'node:crypto'
import { performance } from 'node:perf_hooks'
import { FindOperator } from 'typeorm'
import { BoxRepository, CREATION_ADMISSION_LOCK_NAMESPACE } from './box.repository'
import { Box } from '../entities/box.entity'
import { BoxState } from '../enums/box-state.enum'
import {
  BOX_CREATION_ADMISSION_UNAVAILABLE_CODE,
  BOX_CREATION_LIMIT_EXCEEDED_CODE,
  BoxCreationAdmissionUnavailableError,
  BoxCreationLimitExceededError,
} from '../errors/box-creation-limit.error'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { BoxConflictError } from '../errors/box-conflict.error'

type TransactionCallback = (entityManager: ReturnType<typeof makeEntityManager>) => Promise<unknown>

function makeEntityManager(currentCount = 0, affected = 1) {
  return {
    query: jest.fn().mockResolvedValue([]),
    count: jest.fn().mockResolvedValue(currentCount),
    insert: jest.fn().mockResolvedValue(undefined),
    update: jest.fn().mockResolvedValue({ affected: 1 }),
    upsert: jest.fn().mockResolvedValue(undefined),
    createQueryBuilder: jest.fn(() => {
      const builder = {
        insert: () => builder,
        into: () => builder,
        values: () => builder,
        update: jest.fn().mockReturnThis(),
        set: jest.fn().mockReturnThis(),
        where: jest.fn().mockReturnThis(),
        returning: () => builder,
        getQueryAndParameters: async () => ['INSERT INTO box DEFAULT VALUES RETURNING id, "createdAt"', []],
        execute: jest.fn(async () => ({
          affected,
          raw: [{ updatedAt: new Date('2026-12-09T00:00:00Z') }],
        })),
      }
      return builder
    }),
  }
}

function makeRepository(currentCount = 0, affected = 1) {
  const entityManager = makeEntityManager(currentCount, affected)
  const transaction: jest.Mock = jest.fn(async (...args: unknown[]) => {
    const callback = (typeof args[0] === 'function' ? args[0] : args[1]) as TransactionCallback
    return callback(entityManager)
  })
  const repository = { update: jest.fn(), manager: {} }
  const dataSource = {
    manager: entityManager,
    getRepository: jest.fn(() => repository),
    transaction,
  }
  const eventEmitter = { emit: jest.fn() }
  const cacheInvalidation = {
    invalidateOrgId: jest.fn(),
    invalidate: jest.fn(),
  }
  const boxRepository = new BoxRepository(dataSource as never, eventEmitter as never, cacheInvalidation as never)
  return { boxRepository, entityManager, transaction, eventEmitter, cacheInvalidation }
}

function box(organizationId = '11111111-1111-4111-8111-111111111111'): Box {
  const entity = new Box('region-1', 'test-box')
  entity.organizationId = organizationId
  entity.osUser = 'boxlite'
  entity.pending = true
  return entity
}

function mockAdmissionLanes(...lanes: number[]) {
  const { randomInt } = crypto
  return jest.spyOn(crypto, 'randomInt').mockImplementation((...args: unknown[]) => {
    // Preserve other uses of crypto, including Box ID generation.
    const lane = args.length === 1 && args[0] === 8 ? lanes.shift() : undefined
    return lane ?? Reflect.apply(randomInt, crypto, args)
  })
}

function responseCode(error: BoxCreationLimitExceededError | BoxCreationAdmissionUnavailableError): string {
  return (error.getResponse() as { code: string }).code
}

// The lock statement caps its own wait and restores the default lock_timeout
// before the count and persist run.
function expectAdmissionLock(entityManager: ReturnType<typeof makeEntityManager>, organizationId: string): void {
  const lockCalls = entityManager.query.mock.calls.filter(([sql]) => String(sql).includes('pg_advisory_xact_lock'))
  expect(lockCalls).toHaveLength(1)
  const [sql, params] = lockCalls[0] as [string, unknown[]]
  expect(sql.indexOf("set_config('lock_timeout', $1, true)")).toBeLessThan(sql.indexOf('pg_advisory_xact_lock($2'))
  expect(sql.lastIndexOf('reset_val')).toBeGreaterThan(sql.indexOf('pg_advisory_xact_lock($2'))
  expect(params).toEqual(['5000ms', CREATION_ADMISSION_LOCK_NAMESPACE, organizationId])
}

describe('BoxRepository creation admission', () => {
  // Every refusal of a warm-pool claim is the compare-and-set loss the claimant
  // releases its quota reservation on: a 503 raised here would hide it.
  it.each([null, box()] as const)(
    'answers a claim that finds the pool Box gone or taken (%s) as a conflict',
    async (row) => {
      const { boxRepository, transaction } = makeRepository()
      jest.spyOn(boxRepository, 'findOneBy').mockResolvedValue(row)
      const updateData = { organizationId: 'another-organization' }

      await expect(
        boxRepository.update(box().id, { updateData, whereOrganizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION }),
      ).rejects.toBeInstanceOf(BoxConflictError)
      expect(transaction).not.toHaveBeenCalled()
    },
  )

  it('answers a missing Box of an ordinary update as not found', async () => {
    const { boxRepository, transaction } = makeRepository()
    jest.spyOn(boxRepository, 'findOneBy').mockResolvedValue(null)

    await expect(
      boxRepository.update(box().id, { updateData: { organizationId: 'another-organization' } }),
    ).rejects.toMatchObject({
      status: 404,
      response: { code: 'not_found' },
    })
    expect(transaction).not.toHaveBeenCalled()
  })

  it('answers a claim whose guarded update takes no row as the same conflict', async () => {
    const { boxRepository, entityManager } = makeRepository(0, 0)
    const warmPoolBox = box(BOX_WARM_POOL_UNASSIGNED_ORGANIZATION)
    warmPoolBox.state = BoxState.STARTED
    warmPoolBox.pending = false

    await expect(
      boxRepository.update(warmPoolBox.id, {
        updateData: { organizationId: '22222222-2222-4222-8222-222222222222' },
        entity: warmPoolBox,
        whereOrganizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
        maxCreatedBoxes: 1,
      }),
    ).rejects.toBeInstanceOf(BoxConflictError)
    expect(entityManager.upsert).not.toHaveBeenCalled()
  })

  it('keeps checkpoint initialization before insertion and CI ownership after insertion', async () => {
    const { boxRepository, entityManager } = makeRepository(1)
    const entity = box()
    const initialize = jest.fn().mockResolvedValue(undefined)
    const onPersist = jest.fn().mockResolvedValue(undefined)
    const afterInsert = jest.fn().mockResolvedValue(undefined)

    await boxRepository.insert(entity, 100, onPersist, initialize, afterInsert)

    expectAdmissionLock(entityManager, entity.organizationId)
    expect(initialize).toHaveBeenCalledWith(entityManager)
    expect(onPersist).toHaveBeenCalledWith(entityManager, entity)
    expect(afterInsert).toHaveBeenCalledWith(entityManager)
    expect(initialize.mock.invocationCallOrder[0]).toBeLessThan(entityManager.insert.mock.invocationCallOrder[0])
    expect(entityManager.insert.mock.invocationCallOrder[0]).toBeLessThan(onPersist.mock.invocationCallOrder[0])
    expect(onPersist.mock.invocationCallOrder[0]).toBeLessThan(afterInsert.mock.invocationCallOrder[0])
    expect(afterInsert.mock.invocationCallOrder[0]).toBeLessThan(entityManager.upsert.mock.invocationCallOrder[0])
  })

  it('counts and inserts under the organization advisory lock in one READ COMMITTED transaction', async () => {
    const { boxRepository, entityManager, transaction, cacheInvalidation } = makeRepository(1)
    const entity = box()

    await expect(boxRepository.insert(entity, 2)).resolves.toBe(entity)

    expect(transaction).toHaveBeenCalledWith('READ COMMITTED', expect.any(Function))
    expectAdmissionLock(entityManager, entity.organizationId)
    const lockCall = entityManager.query.mock.calls.findIndex(([sql]) => String(sql).includes('pg_advisory_xact_lock'))
    expect(entityManager.query.mock.invocationCallOrder[lockCall]).toBeLessThan(
      entityManager.count.mock.invocationCallOrder[0],
    )
    expect(entityManager.count).toHaveBeenCalledWith(
      Box,
      expect.objectContaining({ where: expect.objectContaining({ organizationId: entity.organizationId }) }),
    )
    expect(entityManager.query.mock.calls.some(([sql]) => String(sql).includes('WITH inserted_box AS'))).toBe(true)
    expect(entityManager.insert).not.toHaveBeenCalled()
    expect(entityManager.upsert).not.toHaveBeenCalled()
    expect(cacheInvalidation.invalidateOrgId).toHaveBeenCalledTimes(1)

    const stateFilter = entityManager.count.mock.calls[0][1].where.state as FindOperator<BoxState>
    expect(stateFilter.type).toBe('not')
    const excludedStates = stateFilter.child as FindOperator<BoxState>
    expect(excludedStates.type).toBe('in')
    expect(excludedStates.value).toEqual([
      BoxState.ERROR,
      BoxState.DESTROYING,
      BoxState.DESTROYED,
      BoxState.ARCHIVING,
      BoxState.ARCHIVED,
    ])
  })

  it.each(['onPersist', 'initialize', 'afterInsert'])('keeps a create with just %s exclusive', async (callback) => {
    const { boxRepository, entityManager } = makeRepository()
    const entity = box()
    const persist = jest.fn().mockResolvedValue(undefined)
    await boxRepository.insert(
      entity,
      100,
      callback === 'onPersist' ? persist : undefined,
      callback === 'initialize' ? persist : undefined,
      callback === 'afterInsert' ? persist : undefined,
    )
    expect(persist).toHaveBeenCalledTimes(1)
    expectAdmissionLock(entityManager, entity.organizationId)
  })

  it.each([7, 100.5, Infinity, Number.MAX_SAFE_INTEGER + 1])('uses the exclusive path for limit %s', async (limit) => {
    const { boxRepository, entityManager } = makeRepository()
    const entity = box()
    await boxRepository.insert(entity, limit)
    expectAdmissionLock(entityManager, entity.organizationId)
  })

  it.each([
    { count: 0, limit: 8, attempts: 1 },
    { count: 1, limit: 8, attempts: 2 },
    { count: 91, limit: 99, attempts: 1 },
    { count: 92, limit: 100, attempts: 1 },
    { count: 93, limit: 100, attempts: 2 },
    { count: 93, limit: 200, attempts: 1 },
    { count: 100, limit: 150, attempts: 1 },
    { count: 992, limit: 1000, attempts: 1 },
    { count: 993, limit: 1000, attempts: 2 },
    { count: Number.MAX_SAFE_INTEGER - 8, limit: Number.MAX_SAFE_INTEGER, attempts: 1 },
    { count: Number.MAX_SAFE_INTEGER - 7, limit: Number.MAX_SAFE_INTEGER, attempts: 2 },
  ])('uses $attempts admission transactions for $count counted of $limit', async ({ count, limit, attempts }) => {
    const { boxRepository, entityManager, transaction } = makeRepository(count)
    await boxRepository.insert(box(), limit)
    expect(transaction).toHaveBeenCalledTimes(attempts)
    expect(entityManager.query).toHaveBeenCalledTimes(attempts + 2)
    expect(entityManager.count).toHaveBeenCalledTimes(attempts)
    expect(entityManager.query.mock.calls.some(([sql]) => String(sql).includes('WITH inserted_box AS'))).toBe(true)
  })

  it.each([Number.NaN, -1, 12.5, Number.MAX_SAFE_INTEGER + 1])(
    'recounts under the exclusive lock rather than trusting an invalid parallel count of %s',
    async (count) => {
      const { boxRepository, entityManager, transaction } = makeRepository(1000)
      entityManager.count.mockResolvedValueOnce(count)

      await expect(boxRepository.insert(box(), 1000)).rejects.toBeInstanceOf(BoxCreationLimitExceededError)
      expect(transaction).toHaveBeenCalledTimes(2)
      expect(entityManager.count).toHaveBeenCalledTimes(2)
      expect(entityManager.query.mock.calls[2][0]).toContain('pg_advisory_xact_lock($2')
      expect(entityManager.query.mock.calls[2][1][1]).toBe(CREATION_ADMISSION_LOCK_NAMESPACE)
      expect(entityManager.insert).not.toHaveBeenCalled()
    },
  )

  it('propagates a parallel count error without retrying or writing', async () => {
    const { boxRepository, entityManager, transaction } = makeRepository(850)
    const countError = Object.assign(new Error('canceling count due to lock timeout'), { code: '55P03' })
    entityManager.count.mockRejectedValueOnce(countError)

    await expect(boxRepository.insert(box(), 1000)).rejects.toBe(countError)
    expect(transaction).toHaveBeenCalledTimes(1)
    expect(entityManager.query).toHaveBeenCalledTimes(2)
    expect(entityManager.insert).not.toHaveBeenCalled()
  })

  it('uses the selected random lane for each create, including repeated lanes', async () => {
    const { boxRepository, entityManager } = makeRepository()
    const random = mockAdmissionLanes(7, 0, 7)

    try {
      const entities = [box(), box(), box()]
      for (const entity of entities) await boxRepository.insert(entity, 100)

      const laneCalls = entityManager.query.mock.calls.filter(([sql]) => sql.includes('pg_advisory_xact_lock($2'))
      expect(laneCalls.map(([, params]) => params.slice(1))).toEqual([
        [0x43525007, entities[0].organizationId],
        [0x43525000, entities[1].organizationId],
        [0x43525007, entities[2].organizationId],
      ])
      expect(random.mock.calls.filter(([max]) => max === 8)).toHaveLength(3)
    } finally {
      random.mockRestore()
    }
  })

  it('shares one lock budget across the lane, shared key, and fallback without charging the count', async () => {
    const { boxRepository, entityManager } = makeRepository(993)
    const random = mockAdmissionLanes(0)
    let now = 0
    const clock = jest.spyOn(performance, 'now').mockImplementation(() => now)
    const lockWaits = [1200, 1900, 7100]
    entityManager.query.mockImplementation(async () => {
      now += lockWaits.shift() ?? 0
      return []
    })

    try {
      await boxRepository.insert(box(), 1000)
      const calls = entityManager.query.mock.calls as Array<[string, [string, number, string]]>
      expect(calls.map(([, params]) => params[0])).toEqual(['5000ms', '3800ms', '1900ms'])
      expect(calls[0][0]).toContain('pg_advisory_xact_lock($2')
      expect(calls[0][1][1]).toBe(0x43525000)
      expect(calls[1][0]).toContain('pg_advisory_xact_lock_shared($2')
      expect(calls[1][1][1]).toBe(CREATION_ADMISSION_LOCK_NAMESPACE)
      expect(calls[2][0]).toContain('pg_advisory_xact_lock($2')
      expect(calls[2][1][1]).toBe(CREATION_ADMISSION_LOCK_NAMESPACE)
    } finally {
      clock.mockRestore()
      random.mockRestore()
    }
  })

  it('does not start another lock wait once the admission budget is exhausted', async () => {
    const { boxRepository, entityManager, transaction } = makeRepository()
    let now = 0
    const clock = jest.spyOn(performance, 'now').mockImplementation(() => now)
    entityManager.query.mockImplementation(async () => {
      now = 5000
      return []
    })

    try {
      await expect(boxRepository.insert(box(), 100)).rejects.toBeInstanceOf(BoxCreationAdmissionUnavailableError)
      expect(entityManager.query).toHaveBeenCalledTimes(1)
      expect(entityManager.count).not.toHaveBeenCalled()
      expect(transaction).toHaveBeenCalledTimes(1)
    } finally {
      clock.mockRestore()
    }
  })

  it('rejects at the limit before persistence or post-commit side effects', async () => {
    const { boxRepository, entityManager, cacheInvalidation, eventEmitter } = makeRepository(2)

    const error = await boxRepository.insert(box(), 2).catch((caught) => caught)

    expect(error).toBeInstanceOf(BoxCreationLimitExceededError)
    expect(responseCode(error)).toBe(BOX_CREATION_LIMIT_EXCEEDED_CODE)
    expect(error.getStatus()).toBe(429)
    expect(error.getResponse()).toEqual(expect.objectContaining({ message: expect.stringContaining('2 of 2') }))
    expect(entityManager.insert).not.toHaveBeenCalled()
    expect(entityManager.upsert).not.toHaveBeenCalled()
    expect(cacheInvalidation.invalidateOrgId).not.toHaveBeenCalled()
    expect(eventEmitter.emit).not.toHaveBeenCalled()
  })

  it('applies the same admission transaction when assigning a warm-pool box', async () => {
    const { boxRepository, entityManager, transaction } = makeRepository(0)
    const warmPoolBox = box(BOX_WARM_POOL_UNASSIGNED_ORGANIZATION)
    warmPoolBox.state = BoxState.STARTED
    warmPoolBox.pending = false
    const organizationId = '22222222-2222-4222-8222-222222222222'

    await boxRepository.update(warmPoolBox.id, {
      updateData: { organizationId },
      entity: warmPoolBox,
      whereOrganizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
      maxCreatedBoxes: 1,
    })

    expect(transaction).toHaveBeenCalledWith('READ COMMITTED', expect.any(Function))
    expectAdmissionLock(entityManager, organizationId)
    expect(entityManager.count).toHaveBeenCalledWith(
      Box,
      expect.objectContaining({ where: expect.objectContaining({ organizationId }) }),
    )
    // The conditional Box update runs through the queryBuilder (monotonic
    // updatedAt stamp + RETURNING) inside the same admission transaction.
    const builder = entityManager.createQueryBuilder.mock.results.at(-1)?.value
    expect(builder.set).toHaveBeenCalled()
    expect(builder.execute).toHaveBeenCalledTimes(1)
    expect(entityManager.upsert).toHaveBeenCalledTimes(1)
  })

  it('returns a retryable 503 when the admission lock wait times out', async () => {
    const { boxRepository, entityManager, transaction } = makeRepository(0)
    entityManager.query.mockImplementation(async (sql: string) => {
      if (sql.includes('pg_advisory_xact_lock')) {
        throw Object.assign(new Error('canceling statement due to lock timeout'), { code: '55P03' })
      }
      return []
    })

    const error = await boxRepository.insert(box(), 3).catch((caught) => caught)

    expect(error).toBeInstanceOf(BoxCreationAdmissionUnavailableError)
    expect(responseCode(error)).toBe(BOX_CREATION_ADMISSION_UNAVAILABLE_CODE)
    expect(error.getStatus()).toBe(503)
    expect((error as unknown as { retryAfterSeconds?: number }).retryAfterSeconds).toBe(5)
    expect(transaction).toHaveBeenCalledTimes(1)
    expect(entityManager.insert).not.toHaveBeenCalled()
  })

  it.each([3, 100])('propagates a persistence lock timeout at limit %d as the original error', async (limit) => {
    const { boxRepository, entityManager } = makeRepository(0)
    const rowLockTimeout = Object.assign(new Error('canceling statement due to lock timeout'), { code: '55P03' })
    entityManager.query.mockImplementation(async (sql: string) => {
      if (sql.includes('WITH inserted_box AS')) throw rowLockTimeout
      return []
    })

    const error = await boxRepository.insert(box(), limit).catch((caught) => caught)

    expect(error).not.toBeInstanceOf(BoxCreationAdmissionUnavailableError)
    expect(error).toBe(rowLockTimeout)
  })

  it('propagates a database failure without retrying the admission transaction', async () => {
    const { boxRepository, transaction } = makeRepository(0)
    transaction.mockRejectedValue(Object.assign(new Error('connection lost'), { code: '08006' }))

    await expect(boxRepository.insert(box(), 3)).rejects.toThrow('connection lost')
    expect(transaction).toHaveBeenCalledTimes(1)
  })

  it('preserves the plain transaction without the admission lock when admission is disabled', async () => {
    const { boxRepository, transaction, entityManager } = makeRepository()

    await boxRepository.insert(box())

    expect(transaction).not.toHaveBeenCalled()
    expect(entityManager.query).toHaveBeenCalledTimes(1)
    expect(entityManager.query.mock.calls[0][0]).toContain('WITH inserted_box AS')
    expect(entityManager.count).not.toHaveBeenCalled()
  })
})
