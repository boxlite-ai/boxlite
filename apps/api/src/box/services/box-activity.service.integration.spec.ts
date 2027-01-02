/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID } from 'node:crypto'
import { DataSource, Repository } from 'typeorm'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { Box } from '../entities/box.entity'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { BoxMigration } from '../entities/box-migration.entity'
import { Job } from '../entities/job.entity'
import { BoxActivityService } from './box-activity.service'
import { BoxRepository } from '../repositories/box.repository'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxConflictError } from '../errors/box-conflict.error'
import { BoxEvents } from '../constants/box-events.constants'
import { BOX_CREATE_TIMEOUT_ERROR_REASON } from '../constants/box.constants'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schemaName = `box_activity_flush_${process.pid}_${randomUUID().replaceAll('-', '')}`
const organizationId = '00000000-0000-4000-8000-0000000000ff'

function box(name: string): Box {
  const created = new Box('us', name)
  created.organizationId = organizationId
  created.osUser = 'boxlite'
  return created
}

// The flush swallows what the upsert throws — a statement Postgres rejects
// leaves no trace beyond a log line — so every case here is asserted on the
// rows the flush left behind rather than on the call.
describeIfDatabase('BoxActivityService.flushActivityToDb (integration, real Postgres)', () => {
  let dataSource: DataSource
  let boxes: Repository<Box>
  let activity: Repository<BoxLastActivity>
  let service: BoxActivityService
  let buffered: Array<{ boxId: string; lastActivityAt: Date }>
  let ownsSchema = false

  beforeAll(async () => {
    dataSource = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema: schemaName,
      entities: [Box, BoxLastActivity, BoxMigration, Job],
      namingStrategy: new CustomNamingStrategy(),
      entitySkipConstructor: true,
      synchronize: false,
      // Partial-index predicates reach CREATE INDEX with their enum casts
      // unqualified, so this run's schema has to be on the search_path for
      // synchronize() to build them here.
      extra: { options: `-c search_path=${schemaName},public` },
    }).initialize()

    await dataSource.query(`CREATE SCHEMA "${schemaName}"`)
    ownsSchema = true
    await dataSource.synchronize()
    boxes = dataSource.getRepository(Box)
    activity = dataSource.getRepository(BoxLastActivity)

    service = new BoxActivityService(
      {
        // What the buffer holds, in the flat member/score shape WITHSCORES returns.
        zrangebyscore: () =>
          Promise.resolve(buffered.flatMap(({ boxId, lastActivityAt }) => [boxId, String(lastActivityAt.getTime())])),
        zremrangebyscore: () => Promise.resolve(0),
      } as any,
      dataSource,
      { lock: () => Promise.resolve(true), unlock: () => Promise.resolve() } as any,
      { getOrThrow: () => 100 } as any,
    )
  })

  afterAll(async () => {
    if (!dataSource?.isInitialized) {
      return
    }

    try {
      if (ownsSchema) {
        await dataSource.query(`DROP SCHEMA IF EXISTS "${schemaName}" CASCADE`)
      }
    } finally {
      await dataSource.destroy()
    }
  })

  beforeEach(async () => {
    buffered = []
    await dataSource.query(`DELETE FROM "${schemaName}"."box_last_activity"`)
    await dataSource.query(`DELETE FROM "${schemaName}"."box"`)
  })

  it('writes the buffered timestamp for a box with no activity row', async () => {
    const target = box('first-activity')
    await boxes.insert(target)
    const lastActivityAt = new Date('2026-01-01T00:00:00.000Z')
    buffered = [{ boxId: target.id, lastActivityAt }]

    await service.flushActivityToDb()

    expect((await activity.findOneByOrFail({ boxId: target.id })).lastActivityAt).toEqual(lastActivityAt)
  })

  it('keeps the later of the buffered and stored timestamps', async () => {
    const advanced = box('advanced')
    const stale = box('stale')
    await boxes.insert([advanced, stale])
    const stored = new Date('2026-01-01T00:00:00.000Z')
    await activity.insert([
      { boxId: advanced.id, lastActivityAt: stored },
      { boxId: stale.id, lastActivityAt: stored },
    ])
    const newer = new Date('2026-01-02T00:00:00.000Z')
    const older = new Date('2025-12-31T00:00:00.000Z')
    buffered = [
      { boxId: advanced.id, lastActivityAt: newer },
      { boxId: stale.id, lastActivityAt: older },
    ]

    await service.flushActivityToDb()

    // The guard on the upsert is the whole point of the conditional: a buffered
    // value the database has already moved past must not travel backwards, or
    // an idle box would look freshly used to the auto-stop lifecycle.
    expect((await activity.findOneByOrFail({ boxId: advanced.id })).lastActivityAt).toEqual(newer)
    expect((await activity.findOneByOrFail({ boxId: stale.id })).lastActivityAt).toEqual(stored)
  })

  it('fills a row that has no timestamp yet', async () => {
    const target = box('never-active')
    await boxes.insert(target)
    await activity.insert({ boxId: target.id })
    const lastActivityAt = new Date('2026-01-01T00:00:00.000Z')
    buffered = [{ boxId: target.id, lastActivityAt }]

    await service.flushActivityToDb()

    // Null is not "later than everything" to Postgres — the comparison alone
    // would answer NULL and drop the write, so the guard names this case.
    expect((await activity.findOneByOrFail({ boxId: target.id })).lastActivityAt).toEqual(lastActivityAt)
  })

  it('persists a state transition and its activity through the single-statement repository path', async () => {
    const target = box('state-activity')
    target.pending = true
    await boxes.insert(target)
    const repository = new BoxRepository(
      dataSource,
      { emit: jest.fn() } as any,
      {
        invalidate: jest.fn(),
        invalidateAndWait: jest.fn().mockResolvedValue(undefined),
        invalidateOrgId: jest.fn(),
        invalidateAuthToken: jest.fn(),
      } as any,
      { get: () => true } as any,
    )

    const updated = await repository.update(target.id, {
      updateData: { state: BoxState.CREATING },
      entity: target,
    })

    expect(updated.state).toBe(BoxState.CREATING)
    expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(BoxState.CREATING)
    expect((await activity.findOneByOrFail({ boxId: target.id })).lastActivityAt).toEqual(updated.updatedAt)
  })

  it('completes CREATE with the previous state and no separate repository read', async () => {
    const target = box('complete-create')
    target.pending = true
    target.runnerId = '00000000-0000-4000-8000-000000000001'
    await boxes.insert(target)
    const eventEmitter = { emit: jest.fn() }
    const repository = new BoxRepository(
      dataSource,
      eventEmitter as any,
      {
        invalidate: jest.fn(),
        invalidateAndWait: jest.fn().mockResolvedValue(undefined),
        invalidateOrgId: jest.fn(),
        invalidateAuthToken: jest.fn(),
      } as any,
      { get: () => true } as any,
    )

    const updated = await repository.completeCreateBox(target.id, '00000000-0000-4000-8000-000000000001', {
      state: BoxState.STARTED,
      errorReason: null,
    })

    expect(updated).toMatchObject({ state: BoxState.STARTED, pending: false })
    expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(BoxState.STARTED)
    expect((await activity.findOneByOrFail({ boxId: target.id })).lastActivityAt).toEqual(updated!.updatedAt)
    expect(eventEmitter.emit).toHaveBeenCalledWith(
      BoxEvents.STATE_UPDATED,
      expect.objectContaining({ oldState: BoxState.UNKNOWN, newState: BoxState.STARTED }),
    )
  })

  // The completed row answers in database column names, so the three renamed
  // columns must reach the returned entity or memory reads through the DTO
  // would fall back to the rounded mem GiB.
  it('maps the renamed columns of the completed CREATE row onto the returned entity', async () => {
    const target = box('complete-create-columns')
    target.pending = true
    target.runnerId = '00000000-0000-4000-8000-000000000001'
    target.mem = 2
    target.memoryMib = 1536
    target.appId = 'app-1'
    target.environmentId = 'env-1'
    await boxes.insert(target)
    const repository = new BoxRepository(
      dataSource,
      { emit: jest.fn() } as any,
      {
        invalidate: jest.fn(),
        invalidateAndWait: jest.fn().mockResolvedValue(undefined),
        invalidateOrgId: jest.fn(),
        invalidateAuthToken: jest.fn(),
      } as any,
      { get: () => true } as any,
    )

    const updated = await repository.completeCreateBox(target.id, '00000000-0000-4000-8000-000000000001', {
      state: BoxState.STARTED,
      errorReason: null,
    })

    expect(updated).toMatchObject({ appId: 'app-1', environmentId: 'env-1', memoryMib: 1536 })
    expect((await boxes.findOneByOrFail({ id: target.id })).memoryMib).toBe(1536)
  })

  // The CTE only completes a pending, start-wanted box in a pre-STARTED state;
  // anything else updates nothing and must read as null rather than as a
  // completed create.
  it.each([
    ['a box no longer pending', (target: Box) => (target.pending = false)],
    ['a box whose desired state is not STARTED', (target: Box) => (target.desiredState = BoxDesiredState.STOPPED)],
  ])('returns null without touching the row or its activity for %s', async (_label, bend) => {
    const target = box('ineligible-create')
    target.pending = true
    target.runnerId = '00000000-0000-4000-8000-000000000001'
    bend(target)
    await boxes.insert(target)
    const eventEmitter = { emit: jest.fn() }
    const repository = new BoxRepository(
      dataSource,
      eventEmitter as any,
      {
        invalidate: jest.fn(),
        invalidateAndWait: jest.fn().mockResolvedValue(undefined),
        invalidateOrgId: jest.fn(),
        invalidateAuthToken: jest.fn(),
      } as any,
      { get: () => true } as any,
    )

    await expect(
      repository.completeCreateBox(target.id, '00000000-0000-4000-8000-000000000001', {
        state: BoxState.STARTED,
        errorReason: null,
      }),
    ).resolves.toBeNull()

    const row = await boxes.findOneByOrFail({ id: target.id })
    expect(row.state).toBe(BoxState.UNKNOWN)
    expect(row.pending).toBe(target.pending)
    expect(row.desiredState).toBe(target.desiredState)
    expect(await activity.findOneBy({ boxId: target.id })).toBeNull()
    expect(eventEmitter.emit).not.toHaveBeenCalled()
  })

  // A write that lost the race against a concurrent transition must fail with a
  // conflict instead of silently overwriting the newer state.
  it('rejects a stale entity snapshot with a conflict and leaves the newer row state alone', async () => {
    const target = box('stale-snapshot')
    await boxes.insert(target)
    const repository = new BoxRepository(
      dataSource,
      { emit: jest.fn() } as any,
      {
        invalidate: jest.fn(),
        invalidateAndWait: jest.fn().mockResolvedValue(undefined),
        invalidateOrgId: jest.fn(),
        invalidateAuthToken: jest.fn(),
      } as any,
      { get: () => true } as any,
    )
    // The concurrent write moved the row after the entity was read; its
    // where-clause (state UNKNOWN, pending false) no longer matches anything.
    await boxes.update({ id: target.id }, { state: BoxState.CREATING, pending: true })

    await expect(
      repository.update(target.id, { updateData: { state: BoxState.STARTED }, entity: target }),
    ).rejects.toThrow(BoxConflictError)

    const row = await boxes.findOneByOrFail({ id: target.id })
    expect(row.state).toBe(BoxState.CREATING)
    expect(row.pending).toBe(true)
  })

  // A startup-timeout ERROR row the runner finished late must be rescued here:
  // the completion whitelist rejects ERROR rows, so this statement is the only
  // thing between the box and a permanently ERROR row over a running VM.
  it('recovers a create-timeout ERROR box to STARTED with activity and events', async () => {
    const target = box('create-timeout-recovery')
    target.runnerId = '00000000-0000-4000-8000-000000000001'
    target.pending = true
    await boxes.insert(target)
    await boxes.update(
      { id: target.id },
      { state: BoxState.ERROR, errorReason: BOX_CREATE_TIMEOUT_ERROR_REASON, recoverable: false },
    )
    const eventEmitter = { emit: jest.fn() }
    const repository = new BoxRepository(
      dataSource,
      eventEmitter as any,
      {
        invalidate: jest.fn(),
        invalidateAndWait: jest.fn().mockResolvedValue(undefined),
        invalidateOrgId: jest.fn(),
        invalidateAuthToken: jest.fn(),
      } as any,
      { get: () => true } as any,
    )

    const recovered = await repository.recoverFromCreateTimeout(target.id, target.runnerId, 'daemon-9')

    expect(recovered).toMatchObject({
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      pending: false,
      errorReason: null,
      daemonVersion: 'daemon-9',
    })
    const row = await boxes.findOneByOrFail({ id: target.id })
    expect(row.state).toBe(BoxState.STARTED)
    expect(row.pending).toBe(false)
    expect(row.errorReason).toBeNull()
    expect(row.daemonVersion).toBe('daemon-9')
    expect((await activity.findOneByOrFail({ boxId: target.id })).lastActivityAt).toEqual(recovered!.updatedAt)
    expect(eventEmitter.emit).toHaveBeenCalledWith(
      BoxEvents.STATE_UPDATED,
      expect.objectContaining({ oldState: BoxState.ERROR, newState: BoxState.STARTED }),
    )
  })

  it.each([
    ['a destroy-intent box', BoxDesiredState.DESTROYED, BOX_CREATE_TIMEOUT_ERROR_REASON],
    ['a box whose error reason is not the create timeout', BoxDesiredState.STARTED, 'Failed to create box'],
  ])('does not recover %s', async (_label, desiredState, errorReason) => {
    const target = box('create-timeout-ineligible')
    target.runnerId = '00000000-0000-4000-8000-000000000001'
    target.pending = true
    target.desiredState = desiredState
    await boxes.insert(target)
    await boxes.update({ id: target.id }, { state: BoxState.ERROR, errorReason, recoverable: false })
    const eventEmitter = { emit: jest.fn() }
    const repository = new BoxRepository(
      dataSource,
      eventEmitter as any,
      {
        invalidate: jest.fn(),
        invalidateAndWait: jest.fn().mockResolvedValue(undefined),
        invalidateOrgId: jest.fn(),
        invalidateAuthToken: jest.fn(),
      } as any,
      { get: () => true } as any,
    )

    await expect(repository.recoverFromCreateTimeout(target.id, target.runnerId, 'daemon-9')).resolves.toBeNull()

    const row = await boxes.findOneByOrFail({ id: target.id })
    expect(row.state).toBe(BoxState.ERROR)
    expect(row.pending).toBe(true)
    expect(row.errorReason).toBe(errorReason)
    expect(await activity.findOneBy({ boxId: target.id })).toBeNull()
    expect(eventEmitter.emit).not.toHaveBeenCalled()
  })

  it('flushes the boxes that still exist when one in the batch is gone', async () => {
    const live = box('still-here')
    await boxes.insert(live)
    const lastActivityAt = new Date('2026-01-01T00:00:00.000Z')
    // The buffer outlives the box it was written for, so the batch carries a
    // foreign key no box row satisfies.
    buffered = [
      { boxId: 'box-deleted-mid-flush', lastActivityAt },
      { boxId: live.id, lastActivityAt },
    ]

    await service.flushActivityToDb()

    expect((await activity.findOneByOrFail({ boxId: live.id })).lastActivityAt).toEqual(lastActivityAt)
    expect(await activity.count()).toBe(1)
  })
})
