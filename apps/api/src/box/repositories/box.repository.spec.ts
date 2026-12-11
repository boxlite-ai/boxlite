/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BoxRepository } from './box.repository'
import { HttpStatus } from '@nestjs/common'
import { Box } from '../entities/box.entity'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { Checkpoint } from '../entities/checkpoint.entity'
import { CheckpointOperation } from '../entities/checkpoint-operation.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxConflictError } from '../errors/box-conflict.error'
import { BOX_CREATE_TIMEOUT_ERROR_REASON, BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { generateBoxId } from '../utils/box-id.util'
import { BOX_MONOTONIC_UPDATED_AT_SQL } from '../utils/box-monotonic-updated-at'
import { memoryMibOf } from '../utils/memory-allocation'

// A chainable UPDATE query-builder stub whose terminal execute() is supplied
// per-test. update/set/where/andWhere/returning all return the same builder.
function makeQueryBuilder(execute: jest.Mock) {
  const qb: any = {}
  qb.update = jest.fn(() => qb)
  qb.set = jest.fn(() => qb)
  qb.where = jest.fn(() => qb)
  qb.andWhere = jest.fn(() => qb)
  qb.returning = jest.fn(() => qb)
  qb.getQueryAndParameters = jest.fn(() => ['UPDATE "box" SET "state" = $1 WHERE "id" = $2', ['started', 'box-1']])
  qb.execute = execute
  return qb
}

// Build a BoxRepository whose `manager.transaction` runs the callback against a
// fake entityManager. We bypass DI: only `manager` (a BaseRepository getter
// over repository.manager) and the cache-invalidation hook are exercised here.
function makeRepository(
  execute: jest.Mock = jest.fn().mockResolvedValue({
    affected: 1,
    raw: [{ updatedAt: new Date('2026-12-09T00:00:00Z') }],
  }),
  configService?: { get: (key: string) => unknown },
) {
  const query = jest.fn().mockResolvedValue(undefined)
  const findOne = jest.fn()
  const queryBuilder = makeQueryBuilder(execute)
  // create() hydrates the RETURNING * raw row into a Box; the stub echoes the
  // row back so return-shape assertions stay on the same object.
  const create = jest.fn((_entity, raw) => raw)
  const entityManager = {
    query,
    findOne,
    update: jest.fn().mockResolvedValue({ affected: 1 }),
    upsert: jest.fn().mockResolvedValue(undefined),
    save: jest.fn().mockResolvedValue(undefined),
    createQueryBuilder: jest.fn(() => queryBuilder),
    create,
  }
  const manager = {
    query,
    findOneBy: jest.fn(),
    save: jest.fn().mockResolvedValue(undefined),
    transaction: jest.fn(async (cb: (em: typeof entityManager) => Promise<unknown>) => cb(entityManager)),
    createQueryBuilder: entityManager.createQueryBuilder,
    create: entityManager.create,
  }
  const dataSource = { getRepository: () => ({ manager }), manager, transaction: manager.transaction } as any
  const repo = new BoxRepository(dataSource, { emit: jest.fn() } as any, {} as any, configService as any)
  // invalidateLookupCacheOnUpdate touches the real cache service; stub it out —
  // it is incidental to the lock-timeout behavior under test.
  const invalidate = jest.spyOn(repo as any, 'invalidateLookupCacheOnUpdate').mockResolvedValue(undefined)
  const emit = jest.spyOn(repo as any, 'emitUpdateEvents').mockImplementation(() => undefined)
  return { repo, query, execute, create, findOne, manager, entityManager, invalidate, emit }
}

describe('BoxRepository organization activity', () => {
  it('does not make the committed Box write wait for activity persistence', async () => {
    const { repo, manager } = makeRepository(jest.fn())
    const box = Object.assign(new Box('region-1'), {
      id: 'box-1',
      organizationId: 'org-1',
      createdAt: new Date(),
      updatedAt: new Date(),
    })

    await (repo as any).afterBoxWrite(box)

    expect(manager.transaction).not.toHaveBeenCalled()
  })

  it('captures malformed activity snapshots without rejecting the background write', async () => {
    const { repo } = makeRepository(jest.fn())
    const box = Object.assign(new Box('region-1'), {
      id: 'box-1',
      organizationId: 'org-1',
      createdAt: undefined,
      updatedAt: new Date(),
    })
    const previous = {
      organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
      createdAt: undefined,
    }

    await expect((repo as any).recordOrganizationActivity(box, previous)).resolves.toBeUndefined()
  })

  it('uses one synchronous write without retries when asynchronous activity is disabled', async () => {
    jest.useFakeTimers()
    const { repo } = makeRepository(jest.fn(), { get: () => false })
    const manager = (repo as any).manager
    manager.transaction = jest.fn().mockRejectedValueOnce(new Error('temporary failure'))
    const box = Object.assign(new Box('region-1'), {
      id: 'box-1',
      organizationId: 'org-1',
      createdAt: new Date(),
      updatedAt: new Date(),
    })

    const afterWrite = (repo as any).afterBoxWrite(box)
    await jest.advanceTimersByTimeAsync(1_000)

    await expect(afterWrite).resolves.toBeUndefined()
    expect(manager.transaction).toHaveBeenCalledTimes(1)
    jest.useRealTimers()
  })

  it('stops after three failed asynchronous activity writes', async () => {
    jest.useFakeTimers()
    const { repo } = makeRepository(jest.fn())
    const manager = (repo as any).manager
    const error = jest.spyOn((repo as any).logger, 'error')
    manager.transaction = jest.fn().mockRejectedValue(new Error('persistent failure'))
    const box = Object.assign(new Box('region-1'), {
      id: 'box-1',
      organizationId: 'org-1',
      createdAt: new Date(),
      updatedAt: new Date(),
    })

    const recording = (repo as any).recordOrganizationActivity(box)
    await jest.advanceTimersByTimeAsync(1_000)

    await expect(recording).resolves.toBeUndefined()
    expect(manager.transaction).toHaveBeenCalledTimes(3)
    expect(error).toHaveBeenCalledWith(expect.objectContaining({ event: 'organization.activity.dropped', attempt: 3 }))
    jest.useRealTimers()
  })

  it('retries a failed activity upsert with bounded backoff', async () => {
    jest.useFakeTimers()
    const { repo } = makeRepository(jest.fn())
    const manager = (repo as any).manager
    manager.transaction = jest
      .fn()
      .mockRejectedValueOnce(new Error('temporary failure'))
      .mockResolvedValueOnce(undefined)
    const box = Object.assign(new Box('region-1'), {
      id: 'box-1',
      organizationId: 'org-1',
      createdAt: new Date(),
      updatedAt: new Date(),
    })

    const recording = (repo as any).recordOrganizationActivity(box)
    await jest.advanceTimersByTimeAsync(1_000)

    await expect(recording).resolves.toBeUndefined()
    expect(manager.transaction).toHaveBeenCalledTimes(2)
    jest.useRealTimers()
  })
  it('batches committed activity by organization and keeps only the newest timestamps', async () => {
    jest.useFakeTimers()
    try {
      const { repo, manager, query } = makeRepository(jest.fn())
      const first = Object.assign(new Box('region-1'), {
        organizationId: 'org-1',
        state: BoxState.STOPPED,
        desiredState: BoxDesiredState.DESTROYED,
        pending: true,
        createdAt: new Date('2026-01-01T00:00:00Z'),
        updatedAt: new Date('2026-01-01T00:00:01Z'),
      })
      const second = Object.assign(new Box('region-1'), {
        organizationId: 'org-1',
        state: BoxState.STOPPED,
        desiredState: BoxDesiredState.DESTROYED,
        pending: true,
        createdAt: new Date('2026-01-01T00:00:00Z'),
        updatedAt: new Date('2026-01-01T00:00:02Z'),
      })
      const previous = {
        organizationId: 'org-1',
        state: BoxState.STOPPED,
        desiredState: BoxDesiredState.STOPPED,
        createdAt: first.createdAt,
      }

      await (repo as any).afterBoxWrite(first, previous)
      await (repo as any).afterBoxWrite(second, previous)
      expect(manager.transaction).not.toHaveBeenCalled()

      await jest.advanceTimersByTimeAsync(1_000)

      expect(manager.transaction).toHaveBeenCalledTimes(1)
      expect(query).toHaveBeenCalledTimes(2)
      expect(query.mock.calls[1][0]).toContain('INSERT INTO organization_activation_facts')
      expect(query.mock.calls[1][1]).toEqual(['org-1', null, second.updatedAt])
    } finally {
      jest.useRealTimers()
    }
  })

  it('flushes different organizations in one transaction and one upsert', async () => {
    jest.useFakeTimers()
    try {
      const { repo, manager, query } = makeRepository(jest.fn())
      for (const organizationId of ['org-1', 'org-2']) {
        const box = Object.assign(new Box('region-1'), {
          organizationId,
          createdAt: new Date('2026-01-01T00:00:00Z'),
          updatedAt: new Date('2026-01-01T00:00:00Z'),
        })
        await (repo as any).afterBoxWrite(box)
      }

      await jest.advanceTimersByTimeAsync(1_000)

      expect(manager.transaction).toHaveBeenCalledTimes(1)
      expect(query).toHaveBeenCalledTimes(2)
      expect(query.mock.calls[1][0]).toContain('VALUES ($1::uuid, $2::timestamptz, $3::timestamptz)')
      expect(query.mock.calls[1][0]).toContain('($4::uuid, $5::timestamptz, $6::timestamptz)')
      expect(query.mock.calls[1][1]).toEqual([
        'org-1',
        new Date('2026-01-01T00:00:00Z'),
        null,
        'org-2',
        new Date('2026-01-01T00:00:00Z'),
        null,
      ])
    } finally {
      jest.useRealTimers()
    }
  })

  it('sorts organizations and flushes at most 1000 per transaction', async () => {
    jest.useFakeTimers()
    try {
      const { repo, manager, query } = makeRepository(jest.fn())
      for (let index = 1000; index >= 0; index--) {
        ;(repo as any).bufferOrganizationActivity({
          organizationId: `org-${index.toString().padStart(4, '0')}`,
          createdAt: new Date('2026-01-01T00:00:00Z'),
          modifiedAt: null,
        })
      }

      await (repo as any).flushOrganizationActivity()

      expect(manager.transaction).toHaveBeenCalledTimes(2)
      expect(query).toHaveBeenCalledTimes(4)
      expect(query.mock.calls[1][1][0]).toBe('org-0000')
      expect(query.mock.calls[1][1][3]).toBe('org-0001')
      expect(query.mock.calls[1][1]).toHaveLength(3000)
      expect(query.mock.calls[3][1]).toEqual(['org-1000', new Date('2026-01-01T00:00:00Z'), null])
    } finally {
      jest.useRealTimers()
    }
  })

  it('drops a single-organization foreign-key violation without retrying', async () => {
    jest.useFakeTimers()
    try {
      const { repo, manager } = makeRepository(jest.fn())
      const error = jest.spyOn((repo as any).logger, 'error')
      manager.transaction = jest
        .fn()
        .mockRejectedValue(Object.assign(new Error('violates foreign key constraint'), { code: '23503' }))
      const box = Object.assign(new Box('region-1'), {
        id: 'box-1',
        organizationId: 'org-1',
        createdAt: new Date(),
        updatedAt: new Date(),
      })

      await (repo as any).afterBoxWrite(box)
      await jest.advanceTimersByTimeAsync(2_000)

      expect(manager.transaction).toHaveBeenCalledTimes(1)
      expect(error).toHaveBeenCalledWith(
        expect.objectContaining({ event: 'organization.activity.dropped', organizationId: 'org-1', attempt: 1 }),
      )
    } finally {
      jest.useRealTimers()
    }
  })

  it('keeps a single flush in flight and drains activity buffered during it', async () => {
    jest.useFakeTimers()
    try {
      const { repo } = makeRepository(jest.fn())
      const manager = (repo as any).manager
      const pendingTransactions: Array<() => void> = []
      manager.transaction = jest.fn(() => new Promise<void>((resolve) => pendingTransactions.push(resolve)))
      const boxOf = (organizationId: string) =>
        Object.assign(new Box('region-1'), {
          organizationId,
          createdAt: new Date(),
          updatedAt: new Date(),
        })

      await (repo as any).afterBoxWrite(boxOf('org-1'))
      await jest.advanceTimersByTimeAsync(1_000)
      expect(manager.transaction).toHaveBeenCalledTimes(1)

      await (repo as any).afterBoxWrite(boxOf('org-2'))
      await jest.advanceTimersByTimeAsync(2_000)
      expect(manager.transaction).toHaveBeenCalledTimes(1)

      pendingTransactions[0]()
      await jest.advanceTimersByTimeAsync(1_000)
      expect(manager.transaction).toHaveBeenCalledTimes(2)

      pendingTransactions[1]()
      await jest.advanceTimersByTimeAsync(1_000)
      expect((repo as any).pendingOrganizationActivity.size).toBe(0)
    } finally {
      jest.useRealTimers()
    }
  })

  it('stops scheduling activity flushes once the module is destroyed', async () => {
    jest.useFakeTimers()
    try {
      const { repo, manager } = makeRepository(jest.fn())
      const box = Object.assign(new Box('region-1'), {
        organizationId: 'org-1',
        createdAt: new Date(),
        updatedAt: new Date(),
      })

      await (repo as any).afterBoxWrite(box)
      repo.onModuleDestroy()
      await jest.advanceTimersByTimeAsync(2_000)
      expect(manager.transaction).not.toHaveBeenCalled()

      await (repo as any).afterBoxWrite(box)
      await jest.advanceTimersByTimeAsync(2_000)
      expect(manager.transaction).not.toHaveBeenCalled()
    } finally {
      jest.useRealTimers()
    }
  })
})

describe('BoxRepository.requestDestroy', () => {
  function destroyableBox() {
    return Object.assign(new Box('region-1', 'box-name'), {
      organizationId: 'org-1',
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STOPPED,
      pending: false,
      createdAt: new Date('2026-01-01T00:00:00Z'),
      updatedAt: new Date('2026-01-01T00:00:00Z'),
    })
  }

  it('[R156] identifies a lost database connection during deletion admission', async () => {
    const { repo, query } = makeRepository()
    query.mockRejectedValue(Object.assign(new Error('connection terminated'), { code: '08006' }))

    await expect(repo.requestDestroy(destroyableBox())).rejects.toMatchObject({
      status: 503,
      response: { code: 'database_error' },
      retryAfterSeconds: expect.any(Number),
    })
  })

  it('[R155] refuses deletion during a known lifecycle transition', async () => {
    const { repo } = makeRepository()
    const box = Object.assign(destroyableBox(), { state: BoxState.STARTING })

    await expect(repo.requestDestroy(box)).rejects.toMatchObject({ status: 409, response: { code: 'invalid_state' } })
  })

  it('marks the Box and deletes its credentials in one statement', async () => {
    const { repo, query } = makeRepository(jest.fn())
    const box = destroyableBox()
    const dbUpdatedAt = new Date('2026-12-09T00:00:00Z')
    query.mockResolvedValue([{ id: box.id, updatedAt: dbUpdatedAt }])
    jest.spyOn(repo as any, 'afterBoxWrite').mockResolvedValue(undefined)

    const updated = await (repo as any).requestDestroy(box)

    expect(query).toHaveBeenCalledTimes(1)
    const [sql, parameters] = query.mock.calls[0]
    expect(sql).toContain('WITH destroyed AS')
    expect(sql).toContain('DELETE FROM secret_credential')
    expect(sql).toContain('box_id IN (SELECT id FROM destroyed)')
    expect(sql).toContain('GREATEST(clock_timestamp()')
    expect(sql).toContain('RETURNING id, "runnerId", "updatedAt"')
    expect(parameters).toEqual([box.id, updated.name, BoxDesiredState.DESTROYED, BoxState.STOPPED, false, true])
    expect(updated).toMatchObject({
      desiredState: BoxDesiredState.DESTROYED,
      pending: true,
      updatedAt: dbUpdatedAt,
    })
  })

  it('preserves the invariant pending value for an already-destroyed Box', async () => {
    const { repo, query } = makeRepository(jest.fn())
    const box = Object.assign(destroyableBox(), {
      state: BoxState.DESTROYED,
      desiredState: BoxDesiredState.DESTROYED,
      runnerId: 'runner-1',
    })
    query.mockResolvedValue([{ id: box.id, runnerId: null }])
    jest.spyOn(repo as any, 'afterBoxWrite').mockResolvedValue(undefined)

    const updated = await (repo as any).requestDestroy(box)

    const [sql, parameters] = query.mock.calls[0]
    expect(sql).toContain('SET pending = $6')
    expect(parameters[5]).toBe(false)
    expect(updated).toMatchObject({ pending: false, runnerId: null })
  })

  it('persists the Runner release required for an archived Box', async () => {
    const { repo, query } = makeRepository(jest.fn())
    const box = Object.assign(destroyableBox(), {
      state: BoxState.ARCHIVED,
      runnerId: 'runner-1',
    })
    query.mockResolvedValue([{ id: box.id, runnerId: null }])
    jest.spyOn(repo as any, 'afterBoxWrite').mockResolvedValue(undefined)

    await (repo as any).requestDestroy(box)

    expect(box.runnerId).toBeNull()
    expect(query.mock.calls[0][0]).toContain('"runnerId" = NULL')
  })

  it('turns a zero-row conditional update into a conflict', async () => {
    const { repo, query } = makeRepository(jest.fn())
    query.mockResolvedValue([])

    await expect((repo as any).requestDestroy(destroyableBox())).rejects.toThrow(BoxConflictError)
    expect(query).toHaveBeenCalledTimes(1)
  })
})

describe('BoxRepository.deleteCheckpointTarget', () => {
  it('persists a single DESTROYED_ prefix on the renamed box', async () => {
    const { repo, manager, findOne, entityManager } = makeRepository()
    jest.spyOn(repo as any, 'afterBoxWrite').mockResolvedValue(undefined)
    const box = Object.assign(new Box('region-1', 'ci-jit-' + 'a'.repeat(32)), {
      organizationId: 'org-1',
      state: BoxState.STOPPED,
      pending: true,
      updatedAt: new Date('2026-12-09T00:00:00Z'),
    })
    const checkpointState = { boxId: box.id, activeJobId: 'job-1', sequence: 2 } as BoxCheckpointState
    manager.findOneBy.mockResolvedValue({
      id: 'op-1',
      boxId: box.id,
      organizationId: 'org-1',
      jobId: 'job-1',
      checkpointId: 'cp-1',
      sequence: 2,
    })
    entityManager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Checkpoint) return { id: 'cp-1' }
      if (entity === Box) return box
      if (entity === BoxCheckpointState) return checkpointState
      if (entity === CheckpointOperation) return { id: 'op-1', jobId: 'job-1', state: 'pending' }
      return null
    })

    await repo.deleteCheckpointTarget(box, checkpointState)

    const builder = entityManager.createQueryBuilder.mock.results.at(-1)!.value
    const setValues = builder.set.mock.calls.at(-1)![0] as Record<string, unknown>
    // The soft-delete name embeds the box name; computing it twice (once on
    // the entity, once on the SET) would double-prefix and break the CI
    // deletion ledger lookup.
    expect(String(setValues.name)).toMatch(/^DESTROYED_ci-jit-[0-9a-f]{32}_[0-9]+$/)
    expect(String(setValues.name).match(/DESTROYED_/g)).toHaveLength(1)
    expect(String(box.name)).toMatch(/^DESTROYED_ci-jit-[0-9a-f]{32}_[0-9]+$/)
    void findOne
  })
})

describe('BoxRepository.update state activity', () => {
  it('uses one atomic statement instead of a transaction with separate UPDATE and activity upsert', async () => {
    const { repo, query, manager } = makeRepository(jest.fn())
    const updatedAt = new Date('2026-12-05T00:00:00Z')
    query.mockResolvedValue([{ id: 'box123456789', updatedAt }])
    const box = Object.assign(new Box('region-1'), {
      id: 'box123456789',
      organizationId: 'org-1',
      state: BoxState.UNKNOWN,
      desiredState: BoxDesiredState.STARTED,
      pending: true,
      createdAt: new Date('2026-12-04T00:00:00Z'),
      updatedAt: new Date('2026-12-04T00:00:00Z'),
    })

    await repo.update('box123456789', { updateData: { state: BoxState.CREATING }, entity: box })

    expect(manager.transaction).not.toHaveBeenCalled()
    expect(query).toHaveBeenCalledTimes(1)
    expect(query.mock.calls[0][0]).toContain('WITH updated_box AS')
    expect(query.mock.calls[0][0]).toContain('INSERT INTO box_last_activity')
    expect(box.updatedAt).toEqual(updatedAt)
  })

  // The pinned-lifecycle overrides answer a claim race, not an activity
  // change: they must keep riding the guarded admission branch, whose
  // optimistic where pins the lifecycle the claim read, even when no
  // admission budget is in play.
  it('runs an override-pinned update through the admission branch without a budget', async () => {
    const { repo, manager, query, execute } = makeRepository()
    const box = Object.assign(new Box('region-1'), {
      id: 'box123456789',
      organizationId: 'org-1',
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      pending: false,
      createdAt: new Date('2026-12-04T00:00:00Z'),
      updatedAt: new Date('2026-12-04T00:00:00Z'),
    })
    const admission = jest.spyOn(repo as any, 'withCreationAdmission')

    await repo.update('box123456789', {
      updateData: { state: BoxState.CREATING },
      entity: box,
      whereOrganizationId: 'org-1',
      whereLifecycle: { state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED, pending: false },
    })

    expect(admission).toHaveBeenCalled()
    expect(manager.transaction).toHaveBeenCalledTimes(1)
    expect(query).not.toHaveBeenCalled()
    expect(execute).toHaveBeenCalledTimes(1)
  })
})

describe('BoxRepository.completeCreateBox', () => {
  it('returns the updated Box and previous state from one statement', async () => {
    const { repo, query, manager, create, invalidate } = makeRepository(jest.fn())
    const updatedAt = new Date('2026-12-05T00:00:00Z')
    query.mockResolvedValue([
      {
        id: 'box123456789',
        organizationId: 'org-1',
        state: BoxState.STARTED,
        desiredState: BoxDesiredState.STARTED,
        pending: false,
        createdAt: new Date('2026-12-04T00:00:00Z'),
        updatedAt,
        previousState: BoxState.CREATING,
      },
    ])

    const box = await repo.completeCreateBox('box123456789', 'runner-1', { state: BoxState.STARTED, errorReason: null })

    expect(manager.transaction).not.toHaveBeenCalled()
    expect(query).toHaveBeenCalledTimes(1)
    expect(query.mock.calls[0][0]).toContain('WITH previous_box AS')
    expect(query.mock.calls[0][0]).toContain('INSERT INTO box_last_activity')
    expect(box).toMatchObject({ id: 'box123456789', state: BoxState.STARTED, pending: false, updatedAt })
    expect(create).toHaveBeenCalledWith(Box, expect.objectContaining({ state: BoxState.CREATING, pending: true }))
    expect(invalidate).toHaveBeenCalledTimes(1)
    expect((repo as any).emitUpdateEvents).toHaveBeenCalledWith(
      box,
      expect.objectContaining({ state: BoxState.CREATING }),
    )
  })

  // RETURNING * answers in database column names, and `create()` maps by
  // property name — the columns the table renames would otherwise never reach
  // either snapshot.
  it('maps the renamed database columns into both returned snapshots', async () => {
    const { repo, query, create } = makeRepository(jest.fn())
    query.mockResolvedValue([
      {
        id: 'box123456789',
        organizationId: 'org-1',
        app_id: 'app-1',
        environment_id: 'env-1',
        memory_mib: 1536,
        mem: 2,
        state: BoxState.STARTED,
        desiredState: BoxDesiredState.STARTED,
        pending: false,
        previousState: BoxState.CREATING,
      },
    ])

    const box = await repo.completeCreateBox('box123456789', 'runner-1', { state: BoxState.STARTED, errorReason: null })

    expect(box).toMatchObject({ appId: 'app-1', environmentId: 'env-1', memoryMib: 1536 })
    // A 1.5 GiB box must not read as its rounded mem GiB through the DTOs.
    expect(memoryMibOf(box!)).toBe(1536)
    expect(create).toHaveBeenNthCalledWith(
      2,
      Box,
      expect.objectContaining({
        appId: 'app-1',
        environmentId: 'env-1',
        memoryMib: 1536,
        state: BoxState.CREATING,
        pending: true,
      }),
    )
  })

  // CREATE_BOX never writes STARTING — only START_BOX does — so the completion
  // whitelist must not reach a STARTING row, and the verdict belongs to the
  // job's own runner. An unfinished job on that runner means another lifecycle
  // operation owns the row and its effects must not be overwritten.
  it('guards completion on the job runner, the narrowed create whitelist, and no incomplete job', async () => {
    const { repo, entityManager, query } = makeRepository(jest.fn())
    query.mockResolvedValue([])

    await repo.completeCreateBox('box123456789', 'runner-1', { state: BoxState.STARTED, errorReason: null })

    const qb = (entityManager.createQueryBuilder as jest.Mock).mock.results[0].value
    expect(qb.where).toHaveBeenCalledWith(
      expect.objectContaining({
        id: 'box123456789',
        runnerId: 'runner-1',
        desiredState: BoxDesiredState.STARTED,
        pending: true,
      }),
    )
    expect(qb.andWhere).toHaveBeenCalledWith('state IN (:...states)', {
      states: [BoxState.UNKNOWN, BoxState.CREATING],
    })
    expect(qb.andWhere).toHaveBeenCalledWith(
      `NOT EXISTS (SELECT 1 FROM job active WHERE active."resourceType" = 'BOX' AND active."resourceId" = "box"."id"::text AND active."runnerId" = "box"."runnerId"::text AND active."completedAt" IS NULL)`,
    )
  })
})

describe('BoxRepository.failCreateBox', () => {
  const failUpdateData = {
    state: BoxState.ERROR,
    errorReason: 'image pull failed',
    recoverable: false,
    runnerReported: true,
  }

  it('writes the FAILED verdict in one conditional statement and reports the previous state', async () => {
    const { repo, query, manager, create, invalidate } = makeRepository(jest.fn())
    const updatedAt = new Date('2026-12-05T00:00:00Z')
    query.mockResolvedValue([
      {
        id: 'box123456789',
        organizationId: 'org-1',
        state: BoxState.ERROR,
        desiredState: BoxDesiredState.STARTED,
        pending: false,
        createdAt: new Date('2026-12-04T00:00:00Z'),
        updatedAt,
        previousState: BoxState.CREATING,
      },
    ])

    const box = await repo.failCreateBox('box123456789', 'runner-1', failUpdateData)

    expect(manager.transaction).not.toHaveBeenCalled()
    expect(query).toHaveBeenCalledTimes(1)
    expect(query.mock.calls[0][0]).toContain('WITH previous_box AS')
    expect(query.mock.calls[0][0]).toContain('FOR UPDATE')
    expect(query.mock.calls[0][0]).toContain('INSERT INTO box_last_activity')
    expect(box).toMatchObject({ id: 'box123456789', state: BoxState.ERROR, pending: false, updatedAt })
    expect(create).toHaveBeenCalledWith(Box, expect.objectContaining({ state: BoxState.CREATING, pending: true }))
    expect(invalidate).toHaveBeenCalledTimes(1)
    expect((repo as any).emitUpdateEvents).toHaveBeenCalledWith(
      box,
      expect.objectContaining({ state: BoxState.CREATING }),
    )
  })

  // A row that already moved to its terminal state — completed, recovered,
  // destroyed, or failed by another delivery — matches nothing and answers
  // null instead of being overwritten: that null is what makes a redelivered
  // FAILED callback a harmless no-op.
  it('answers null and touches nothing when the guard matches no row', async () => {
    const { repo, query, create, invalidate, emit } = makeRepository(jest.fn())
    query.mockResolvedValue([])

    await expect(repo.failCreateBox('box123456789', 'runner-1', failUpdateData)).resolves.toBeNull()

    expect(query).toHaveBeenCalledTimes(1)
    expect(create).not.toHaveBeenCalled()
    expect(invalidate).not.toHaveBeenCalled()
    expect(emit).not.toHaveBeenCalled()
  })

  // The guard pins the intended outcome, not the state the caller read: the
  // job's own runner, the still-creating whitelist (CREATE_BOX never writes
  // STARTING — only START_BOX does), the desired state, and the pending flag
  // are what keep a box that moved on — to another runner or another state —
  // out of the statement's reach.
  it('guards the statement on the job runner, the create whitelist, and the desired state', async () => {
    const { repo, entityManager, query } = makeRepository(jest.fn())
    query.mockResolvedValue([])

    await repo.failCreateBox('box123456789', 'runner-1', failUpdateData)

    const qb = (entityManager.createQueryBuilder as jest.Mock).mock.results[0].value
    expect(qb.where).toHaveBeenCalledWith(
      expect.objectContaining({
        id: 'box123456789',
        runnerId: 'runner-1',
        desiredState: BoxDesiredState.STARTED,
        pending: true,
      }),
    )
    expect(qb.andWhere).toHaveBeenCalledWith('state IN (:...states)', {
      states: [BoxState.UNKNOWN, BoxState.CREATING],
    })
  })

  // An unfinished job on the box's runner means another lifecycle operation
  // owns the row: the FAILED verdict must not overwrite its effects, so the
  // fence is what turns this delivery into a no-op instead of a clobber.
  it('refuses the verdict while an incomplete job remains on the box runner', async () => {
    const { repo, entityManager, query } = makeRepository(jest.fn())
    query.mockResolvedValue([])

    await repo.failCreateBox('box123456789', 'runner-1', failUpdateData)

    const qb = (entityManager.createQueryBuilder as jest.Mock).mock.results[0].value
    expect(qb.andWhere).toHaveBeenCalledWith(
      `NOT EXISTS (SELECT 1 FROM job active WHERE active."resourceType" = 'BOX' AND active."resourceId" = "box"."id"::text AND active."runnerId" = "box"."runnerId"::text AND active."completedAt" IS NULL)`,
    )
  })

  // Every Box write rides the DB-monotonic clock: an unstamped ERROR write
  // would regress updatedAt below the last committed stamp, and the
  // exec-snapshot guard would then reject the next legitimate write-through.
  it('stamps the write with the DB-monotonic clock and settles the pending flag', async () => {
    const { repo, entityManager, query } = makeRepository(jest.fn())
    query.mockResolvedValue([])

    await repo.failCreateBox('box123456789', 'runner-1', failUpdateData)

    const qb = (entityManager.createQueryBuilder as jest.Mock).mock.results[0].value
    const set = qb.set.mock.calls[0][0] as Record<string, unknown>
    expect(set).toMatchObject({ ...failUpdateData, pending: false })
    expect(typeof set.updatedAt).toBe('function')
    expect((set.updatedAt as () => string)()).toBe(BOX_MONOTONIC_UPDATED_AT_SQL)
  })
})

describe('BoxRepository.recoverFromCreateTimeout', () => {
  it('recovers with one conditional statement and reports the ERROR previous state', async () => {
    const { repo, query, manager, create, invalidate } = makeRepository(jest.fn())
    const updatedAt = new Date('2026-12-05T00:00:00Z')
    query.mockResolvedValue([
      {
        id: 'box123456789',
        organizationId: 'org-1',
        app_id: 'app-1',
        environment_id: 'env-1',
        memory_mib: 1536,
        state: BoxState.STARTED,
        desiredState: BoxDesiredState.STARTED,
        pending: false,
        createdAt: new Date('2026-12-04T00:00:00Z'),
        updatedAt,
      },
    ])

    const box = await repo.recoverFromCreateTimeout('box123456789', '2.4.1')

    expect(manager.transaction).not.toHaveBeenCalled()
    expect(query).toHaveBeenCalledTimes(1)
    expect(query.mock.calls[0][0]).toContain('WITH updated_box AS')
    expect(query.mock.calls[0][0]).toContain('INSERT INTO box_last_activity')
    expect(box).toMatchObject({
      id: 'box123456789',
      state: BoxState.STARTED,
      pending: false,
      appId: 'app-1',
      environmentId: 'env-1',
      memoryMib: 1536,
      updatedAt,
    })
    expect(create).toHaveBeenCalledWith(Box, expect.objectContaining({ state: BoxState.ERROR, pending: true }))
    expect(invalidate).toHaveBeenCalledTimes(1)
    expect((repo as any).emitUpdateEvents).toHaveBeenCalledWith(box, expect.objectContaining({ state: BoxState.ERROR }))
  })

  it('binds the timeout error reason into the conditional update alongside the version', async () => {
    const { repo, entityManager, query } = makeRepository(jest.fn())
    query.mockResolvedValue([])
    await expect(repo.recoverFromCreateTimeout('box123456789', '2.4.1')).resolves.toBeNull()

    expect(entityManager.createQueryBuilder).toHaveBeenCalled()
    const qb = (entityManager.createQueryBuilder as jest.Mock).mock.results[0].value
    expect(qb.set).toHaveBeenCalledWith(
      expect.objectContaining({
        state: BoxState.STARTED,
        errorReason: null,
        pending: false,
        recoverable: false,
        runnerReported: false,
        daemonVersion: '2.4.1',
        updatedAt: expect.anything(),
      }),
    )
    expect(qb.where).toHaveBeenCalledWith(
      expect.objectContaining({
        state: BoxState.ERROR,
        desiredState: BoxDesiredState.STARTED,
        errorReason: BOX_CREATE_TIMEOUT_ERROR_REASON,
      }),
    )
  })

  it('omits the daemon version from the SET clause when the job reports none', async () => {
    const { repo, entityManager, query } = makeRepository(jest.fn())
    query.mockResolvedValue([])
    await repo.recoverFromCreateTimeout('box123456789')

    const qb = (entityManager.createQueryBuilder as jest.Mock).mock.results[0].value
    expect(qb.set).toHaveBeenCalledWith(
      expect.objectContaining({
        state: BoxState.STARTED,
        errorReason: null,
        pending: false,
        recoverable: false,
        runnerReported: false,
        updatedAt: expect.anything(),
      }),
    )
    expect(qb.set.mock.calls[0][0]).not.toHaveProperty('daemonVersion')
  })
})

describe('BoxRepository.recoverFromReconciliationError', () => {
  it('recovers with one conditional statement and reports the ERROR previous state', async () => {
    const { repo, query, manager, create, invalidate } = makeRepository(jest.fn())
    const updatedAt = new Date('2026-12-05T00:00:00Z')
    query.mockResolvedValue([
      {
        id: 'box123456789',
        organizationId: 'org-1',
        state: BoxState.STARTED,
        desiredState: BoxDesiredState.STARTED,
        pending: false,
        createdAt: new Date('2026-12-04T00:00:00Z'),
        updatedAt,
      },
    ])

    const box = await repo.recoverFromReconciliationError('box123456789', '2.4.1')

    expect(manager.transaction).not.toHaveBeenCalled()
    expect(query).toHaveBeenCalledTimes(1)
    expect(query.mock.calls[0][0]).toContain('WITH updated_box AS')
    expect(query.mock.calls[0][0]).toContain('INSERT INTO box_last_activity')
    expect(box).toMatchObject({ id: 'box123456789', state: BoxState.STARTED, pending: false, updatedAt })
    expect(create).toHaveBeenCalledWith(Box, expect.objectContaining({ state: BoxState.ERROR, pending: true }))
    expect(invalidate).toHaveBeenCalledTimes(1)
    expect((repo as any).emitUpdateEvents).toHaveBeenCalledWith(box, expect.objectContaining({ state: BoxState.ERROR }))
  })

  // The guard is the recovery marker the sync error write records — the words
  // kept as this control plane's — not an errorReason and not `recoverable`:
  // a reconciliation failure of the control plane carries no recoverability
  // claim, while a create the runner reported failed is not rewritable here,
  // even when the runner claimed its own failure recoverable.
  it('binds the runner-reported marker into the conditional update alongside the version', async () => {
    const { repo, entityManager, query } = makeRepository(jest.fn())
    query.mockResolvedValue([])
    await expect(repo.recoverFromReconciliationError('box123456789', '2.4.1')).resolves.toBeNull()

    expect(entityManager.createQueryBuilder).toHaveBeenCalled()
    const qb = (entityManager.createQueryBuilder as jest.Mock).mock.results[0].value
    expect(qb.set).toHaveBeenCalledWith(
      expect.objectContaining({
        state: BoxState.STARTED,
        errorReason: null,
        pending: false,
        recoverable: false,
        runnerReported: false,
        daemonVersion: '2.4.1',
        updatedAt: expect.anything(),
      }),
    )
    expect(qb.where).toHaveBeenCalledWith(
      expect.objectContaining({
        state: BoxState.ERROR,
        desiredState: BoxDesiredState.STARTED,
        runnerReported: false,
      }),
    )
    expect(qb.where).not.toHaveBeenCalledWith(expect.objectContaining({ recoverable: expect.anything() }))
    expect(qb.where).not.toHaveBeenCalledWith(expect.objectContaining({ errorReason: expect.anything() }))
  })
})

describe('BoxRepository.updateWhere', () => {
  it('does not emit or write a snapshot when the transaction rolls back', async () => {
    const { repo, manager, findOne, invalidate, emit, entityManager } = makeRepository(jest.fn())
    const box = new Box('us-east', 'box-1')
    Object.assign(box, {
      id: 'box123456789',
      organizationId: 'org-1',
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      pending: false,
    })
    findOne.mockResolvedValue(box)
    const rollback = new Error('rollback')
    manager.transaction.mockImplementation(async (callback) => {
      await callback(entityManager)
      throw rollback
    })

    await expect(
      repo.updateWhere('box-1', {
        updateData: { pending: true, desiredState: BoxDesiredState.STOPPED },
        whereCondition: { pending: false, state: BoxState.STARTED },
      }),
    ).rejects.toBe(rollback)

    expect(invalidate).not.toHaveBeenCalled()
    expect(emit).not.toHaveBeenCalled()
  })

  it.each([500, undefined])(
    'uses the optional lock timeout (%s) and propagates a row-lock failure',
    async (lockTimeoutMs) => {
      const { repo, query, findOne } = makeRepository(jest.fn())
      const lockTimeout = Object.assign(new Error('canceling statement due to lock timeout'), { code: '55P03' })
      findOne.mockRejectedValue(lockTimeout)
      const params = {
        updateData: { pending: true, desiredState: BoxDesiredState.STOPPED },
        whereCondition: { pending: false, state: BoxState.STARTED },
        lockTimeoutMs,
      }

      await expect(repo.updateWhere('box-1', params)).rejects.toBe(lockTimeout)

      expect(findOne).toHaveBeenCalledWith(
        Box,
        expect.objectContaining({
          where: { id: 'box-1', pending: false, state: BoxState.STARTED },
          lock: { mode: 'pessimistic_write' },
        }),
      )
      if (lockTimeoutMs === undefined) {
        expect(query).not.toHaveBeenCalled()
      } else {
        expect(query).toHaveBeenCalledWith("SELECT set_config('lock_timeout', $1, true)", ['500ms'])
        expect(query.mock.invocationCallOrder[0]).toBeLessThan(findOne.mock.invocationCallOrder[0])
      }
    },
  )
})

describe('BoxRepository terminal activity', () => {
  function pendingDestroyBox() {
    return Object.assign(new Box('region-1', 'box-name'), {
      organizationId: 'org-1',
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.DESTROYED,
      pending: true,
      createdAt: new Date('2026-01-01T00:00:00Z'),
      updatedAt: new Date('2026-01-01T00:00:00Z'),
    })
  }

  it.each([BoxState.DESTROYING, BoxState.DESTROYED])(
    'does not upsert lifecycle activity when updateWhere enters %s',
    async (state) => {
      const { repo, findOne, entityManager } = makeRepository(jest.fn())
      const box = pendingDestroyBox()
      findOne.mockResolvedValue(box)

      await repo.updateWhere(box.id, {
        updateData: { state },
        whereCondition: { state: BoxState.STARTED, pending: true },
      })

      expect(entityManager.upsert).not.toHaveBeenCalled()
    },
  )

  it('does not upsert lifecycle activity when update enters DESTROYED', async () => {
    const { repo, entityManager } = makeRepository()
    const box = pendingDestroyBox()

    await repo.update(box.id, { updateData: { state: BoxState.DESTROYED }, entity: box })

    expect(entityManager.upsert).not.toHaveBeenCalled()
  })
})

describe('BoxRepository.update warm-pool claim', () => {
  // Notion 3.5 create rows 10 and 17: a warm-pool claim that finds no row, or one another
  // organization already holds, is a platform failure (503 upstream_unavailable). Only the
  // claim is checked; an ordinary write that changes organizationId is not a claim.
  function claimedBox(organizationId: string) {
    return Object.assign(new Box('region-1', 'box-name'), {
      id: generateBoxId(),
      organizationId,
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      createdAt: new Date('2026-01-01T00:00:00Z'),
      updatedAt: new Date('2026-01-01T00:00:00Z'),
    })
  }

  it('hands an unassigned warm-pool Box to the organization', async () => {
    const { repo } = makeRepository()
    const box = claimedBox(BOX_WARM_POOL_UNASSIGNED_ORGANIZATION)

    const updated = await repo.update(box.id, {
      updateData: { organizationId: 'org-1' },
      entity: box,
      whereOrganizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
    })

    expect(updated.organizationId).toBe('org-1')
  })

  // Notion 3.5 create row 10: the caller did not look up a wrong ID, so a claim
  // that rereads no row is a platform race, not a missing Box.
  it('refuses a claim whose row disappeared before the reread', async () => {
    const { repo, execute } = makeRepository()
    jest.spyOn(repo, 'findOneBy').mockResolvedValue(null)

    await expect(
      repo.update(generateBoxId(), {
        updateData: { organizationId: 'org-1' },
        whereOrganizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
      }),
    ).rejects.toMatchObject({
      status: HttpStatus.SERVICE_UNAVAILABLE,
      response: { code: 'upstream_unavailable' },
    })
    expect(execute).not.toHaveBeenCalled()
  })

  it('answers a missing Box for a write that is not a claim', async () => {
    const { repo, execute } = makeRepository()
    jest.spyOn(repo, 'findOneBy').mockResolvedValue(null)

    await expect(repo.update(generateBoxId(), { updateData: { state: BoxState.STOPPED } })).rejects.toMatchObject({
      status: HttpStatus.NOT_FOUND,
      response: { code: 'not_found' },
    })
    expect(execute).not.toHaveBeenCalled()
  })

  it('refuses a claim whose row another organization already holds', async () => {
    const { repo, execute } = makeRepository()
    const box = claimedBox('org-1')

    await expect(
      repo.update(box.id, {
        updateData: { organizationId: 'org-2' },
        entity: box,
        whereOrganizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
      }),
    ).rejects.toMatchObject({
      status: HttpStatus.SERVICE_UNAVAILABLE,
      response: { code: 'upstream_unavailable' },
    })
    expect(execute).not.toHaveBeenCalled()
  })

  it('lets an ordinary write move a Box to another organization', async () => {
    const { repo, query } = makeRepository()
    const box = claimedBox('org-1')
    // An organization move takes the combined write, which answers with the row it updated.
    query.mockResolvedValue([{ ...box, organizationId: 'org-2' }])

    const updated = await repo.update(box.id, { updateData: { organizationId: 'org-2' }, entity: box })

    expect(updated.organizationId).toBe('org-2')
  })
})

const startedRow = {
  id: 'box-1',
  organizationId: 'org-1',
  name: 'box-1',
  authToken: 'redacted',
  state: BoxState.STOPPED,
  desiredState: BoxDesiredState.STARTED,
  pending: true,
}

describe('BoxRepository.conditionalStartForProxy', () => {
  it('does not write a snapshot when the transaction rolls back', async () => {
    const execute = jest.fn().mockResolvedValue({ raw: [startedRow] })
    const { repo, manager, invalidate, entityManager } = makeRepository(execute)
    const rollback = new Error('rollback')
    manager.transaction.mockImplementation(async (callback) => {
      await callback(entityManager)
      throw rollback
    })

    await expect(repo.conditionalStartForProxy('box-1', 'org-1')).rejects.toBe(rollback)
    expect(invalidate).not.toHaveBeenCalled()
  })

  it('bounds the row-lock wait with a lock_timeout before the UPDATE', async () => {
    const execute = jest.fn().mockResolvedValue({ raw: [startedRow] })
    const { repo, query, create } = makeRepository(execute)

    const updated = await repo.conditionalStartForProxy('box-1', 'org-1')

    expect(updated).toEqual(startedRow)
    // The RETURNING * row is a plain pg object; the repo must hydrate it into a
    // Box entity, not leak a raw row through the Promise<Box> contract.
    expect(create).toHaveBeenCalledWith(Box, startedRow)
    // The fix's core: the transaction sets a per-statement lock_timeout so a
    // contended row aborts at the DB instead of pinning the connection.
    expect(query).toHaveBeenCalledWith(expect.stringContaining('SET LOCAL lock_timeout'))
    // ...and it must be armed BEFORE the UPDATE runs — otherwise the UPDATE
    // could block on the row lock with no bound. Assert call order, not just
    // presence.
    expect(query.mock.invocationCallOrder[0]).toBeLessThan(execute.mock.invocationCallOrder[0])
  })

  // Lock wait exceeded lock_timeout (SQLSTATE 55P03): the row is being
  // started/stopped concurrently. Treated as a race-lost no-op, NOT propagated —
  // without the catch this rejects and surfaces as an error to the caller.
  it('returns null when the lock_timeout fires (SQLSTATE 55P03)', async () => {
    const lockTimeout = Object.assign(new Error('canceling statement due to lock timeout'), { code: '55P03' })
    const execute = jest.fn().mockRejectedValue(lockTimeout)
    const { repo } = makeRepository(execute)

    await expect(repo.conditionalStartForProxy('box-1', 'org-1')).resolves.toBeNull()
  })

  it('identifies a database outage during the conditional proxy start', async () => {
    const dbError = Object.assign(new Error('connection terminated'), { code: '08006' })
    const execute = jest.fn().mockRejectedValue(dbError)
    const { repo } = makeRepository(execute)

    await expect(repo.conditionalStartForProxy('box-1', 'org-1')).rejects.toMatchObject({
      status: 503,
      response: { code: 'database_error' },
    })
  })

  it('returns null when the conditional UPDATE matches no row', async () => {
    const execute = jest.fn().mockResolvedValue({ raw: [] })
    const { repo } = makeRepository(execute)

    await expect(repo.conditionalStartForProxy('box-1', 'org-1')).resolves.toBeNull()
  })
})

describe('BoxRepository.updateWhere database outage', () => {
  it.each([
    ['[R016]', BoxDesiredState.STARTED],
    ['[R150]', BoxDesiredState.STOPPED],
  ])('%s reports the failed lifecycle transaction as a database outage', async (_row, desiredState) => {
    const { repo, manager } = makeRepository()
    manager.transaction.mockRejectedValue(Object.assign(new Error('connection refused'), { code: 'ECONNREFUSED' }))

    await expect(
      repo.updateWhere('box-1', { updateData: { desiredState }, whereCondition: { pending: false } }),
    ).rejects.toMatchObject({
      status: 503,
      response: { code: 'database_error' },
      retryAfterSeconds: expect.any(Number),
    })
  })
})

describe('BoxRepository.findOne — database outage', () => {
  // [R016] A Postgres that cannot be reached is an outage the caller can retry,
  // not a defect and not a missing Box. The pool rejects with the socket error
  // unwrapped, so the query runner never gets to wrap it.
  it.each(['lookup', 'locked lookup'])(
    '[R176] answers a database outage during a %s with 503 database_error',
    async (path) => {
      const poolError = Object.assign(new Error('connect ECONNREFUSED 127.0.0.1:5432'), {
        code: 'ECONNREFUSED',
        syscall: 'connect',
      })
      const { repo, entityManager } = makeRepository()
      entityManager.findOne.mockRejectedValue(poolError)
      ;(repo as any).repository.findOne = jest.fn().mockRejectedValue(poolError)
      const options = { where: { id: 'box-1' }, ...(path === 'locked lookup' ? { lockTimeoutMs: 100 } : {}) }

      await expect(repo.findOne(options)).rejects.toMatchObject({
        status: HttpStatus.SERVICE_UNAVAILABLE,
        response: { code: 'database_error' },
      })
    },
  )
})
