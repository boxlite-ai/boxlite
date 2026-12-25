/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { randomUUID } from 'node:crypto'
import { EventEmitter2 } from '@nestjs/event-emitter'
import Redis from 'ioredis'
import { DataSource } from 'typeorm'
import { BoxLookupCacheInvalidationService } from './box-lookup-cache-invalidation.service'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { Box } from '../entities/box.entity'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { BoxRepository } from '../repositories/box.repository'
import { boxLookupCacheKeyById } from '../utils/box-lookup-cache.util'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'

const describeIfRedis = process.env.REDIS_HOST ? describe : describe.skip
const describeIfServices = process.env.DB_HOST && process.env.REDIS_HOST ? describe : describe.skip

// Executes WRITE_EXEC_SNAPSHOT against a real Redis so the Lua guard is
// verified end-to-end instead of via script-text matching.
describeIfRedis('BoxLookupCacheInvalidationService write-through (real Redis)', () => {
  const base = (boxId: string) => ({
    id: boxId,
    organizationId: 'org-1',
    name: 'my-box',
    runnerId: 'runner-1',
    state: BoxState.STARTED,
    desiredState: BoxDesiredState.STARTED,
    pending: false,
    autoResume: true,
    autoStop: 0,
    ownerId: null,
  })
  const stopping = (boxId: string, at: string) => ({
    ...base(boxId),
    state: BoxState.STOPPING,
    pending: true,
    updatedAt: new Date(at),
  })
  const at = (iso: string) => new Date(iso)

  let redis: Redis
  let service: BoxLookupCacheInvalidationService

  beforeAll(async () => {
    redis = new Redis({
      host: process.env.REDIS_HOST,
      port: Number(process.env.REDIS_PORT || 6379),
      username: process.env.REDIS_USERNAME || undefined,
      password: process.env.REDIS_PASSWORD || undefined,
      lazyConnect: true,
      connectTimeout: 2_000,
      maxRetriesPerRequest: 1,
      retryStrategy: null,
    })
    await redis.connect()
    service = new BoxLookupCacheInvalidationService(
      { queryResultCache: { remove: async () => undefined } } as any,
      redis,
    )
  })

  afterAll(async () => {
    redis.disconnect()
  })

  // The first exec after a create reads this snapshot. RETURNING * names columns as the database
  // does, so only a real row shows whether the owner survives the write.
  describeIfServices('after the writes that finish a create (real PostgreSQL)', () => {
    const schema = `exec_snapshot_${randomUUID().replaceAll('-', '')}`
    let dataSource: DataSource
    let repository: BoxRepository

    beforeAll(async () => {
      dataSource = await new DataSource({
        type: 'postgres',
        host: process.env.DB_HOST,
        port: Number(process.env.DB_PORT || 5432),
        username: process.env.DB_USERNAME,
        password: process.env.DB_PASSWORD,
        database: process.env.DB_DATABASE,
        schema,
        entities: [Box, BoxLastActivity],
        namingStrategy: new CustomNamingStrategy(),
        entitySkipConstructor: true,
        extra: { options: `-c search_path=${schema},public` },
      }).initialize()
      await dataSource.query(`CREATE SCHEMA "${schema}"`)
      await dataSource.synchronize()
      await dataSource.query(
        'CREATE TABLE job ("resourceType" text, "resourceId" text, "runnerId" text, "completedAt" timestamptz)',
      )
      repository = new BoxRepository(dataSource, new EventEmitter2(), service)
    }, 30_000)

    afterAll(async () => {
      if (!dataSource?.isInitialized) return
      await dataSource.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
      await dataSource.destroy()
    })

    const insert = async (fields: Partial<Box>): Promise<Box> => {
      const box = Object.assign(new Box('us', `box-${randomUUID()}`), {
        organizationId: randomUUID(),
        runnerId: randomUUID(),
        osUser: 'boxlite',
        desiredState: BoxDesiredState.STARTED,
        ...fields,
      })
      await dataSource.getRepository(Box).insert(box)
      return box
    }

    it.each([null, 'ana'])('serves exec after an admission commit, with owner %s', async (ownerId) => {
      const box = await insert({
        ownerId,
        state: BoxState.STARTED,
        pending: false,
        creationAdmission: BoxCreationAdmission.PENDING,
      })

      await repository.transitionCreationAdmission(box.id, BoxCreationAdmission.PENDING, BoxCreationAdmission.ADMITTED)

      await expect(service.getStartedExecSnapshot(box.id, box.organizationId)).resolves.toMatchObject({ ownerId })
    })

    it.each([null, 'ana'])('serves exec after a completed create, with owner %s', async (ownerId) => {
      const box = await insert({ ownerId, state: BoxState.CREATING, pending: true })
      const written = jest.spyOn(service, 'invalidateAndWait')

      await repository.completeCreateBox(box.id, String(box.runnerId), { state: BoxState.STARTED })
      await Promise.all(written.mock.results.map(({ value }) => value))
      written.mockRestore()

      await expect(service.getStartedExecSnapshot(box.id, box.organizationId)).resolves.toMatchObject({ ownerId })
    })
  })

  const storedSnapshot = async (boxId: string): Promise<Record<string, unknown>> =>
    JSON.parse((await redis.get(`box:exec-snapshot:v1:${boxId}`))!)

  it('keeps the newer committed state: an older write-through is rejected in every direction', async () => {
    const boxId = randomUUID()
    await service.invalidateAndWait({ ...base(boxId), updatedAt: at('2026-12-08T00:00:10Z') })
    await service.invalidateAndWait(stopping(boxId, '2026-12-08T00:00:00Z'))

    // The older STOP write-through must not land: rejecting it keeps the
    // snapshot aligned with the newer committed state.
    expect(await storedSnapshot(boxId)).toMatchObject({ state: BoxState.STARTED, pending: false })
  })

  it('lands a STOP write-through that is strictly newer than the ready snapshot', async () => {
    const boxId = randomUUID()
    await service.invalidateAndWait({ ...base(boxId), updatedAt: at('2026-12-08T00:00:10Z') })
    await service.invalidateAndWait(stopping(boxId, '2026-12-08T00:00:20Z'))

    await expect(service.getStartedExecSnapshot(boxId, 'org-1')).resolves.toBeNull()
    expect(await storedSnapshot(boxId)).toMatchObject({ state: BoxState.STOPPING, pending: true })
  })

  it('rejects a stale ready write-through that would resurrect a stopped box', async () => {
    const boxId = randomUUID()
    await service.invalidateAndWait(stopping(boxId, '2026-12-08T00:00:10Z'))
    await service.invalidateAndWait({ ...base(boxId), updatedAt: at('2026-12-08T00:00:00Z') })

    await expect(service.getStartedExecSnapshot(boxId, 'org-1')).resolves.toBeNull()
    expect(await storedSnapshot(boxId)).toMatchObject({ state: BoxState.STOPPING })
  })

  it('never lets an older not-ready write-through lower the watermark for a stale ready write', async () => {
    const boxId = randomUUID()
    // Out-of-order delivery: not-ready@t3 committed, then not-ready@t1 and
    // ready@t2 arrive late (t1 < t2 < t3).
    await service.invalidateAndWait(stopping(boxId, '2026-12-08T00:00:30Z'))
    await service.invalidateAndWait(stopping(boxId, '2026-12-08T00:00:10Z'))
    await service.invalidateAndWait({ ...base(boxId), updatedAt: at('2026-12-08T00:00:20Z') })

    // The watermark must stay at t3: both stale write-throughs are rejected.
    expect(await storedSnapshot(boxId)).toMatchObject({
      state: BoxState.STOPPING,
      pending: true,
      updatedAt: Date.parse('2026-12-08T00:00:30Z'),
    })
    await expect(service.getStartedExecSnapshot(boxId, 'org-1')).resolves.toBeNull()
  })

  it('keeps the newest runner projection for ready-to-ready updates', async () => {
    const boxId = randomUUID()
    await service.invalidateAndWait({ ...base(boxId), runnerId: 'runner-1', updatedAt: at('2026-12-08T00:00:10Z') })
    await service.invalidateAndWait({ ...base(boxId), runnerId: 'runner-2', updatedAt: at('2026-12-08T00:00:20Z') })

    await expect(service.getStartedExecSnapshot(boxId, 'org-1')).resolves.toMatchObject({ runnerId: 'runner-2' })
    expect(await redis.get(`box:exec-snapshot-wm:v1:${boxId}`)).toBe(String(Date.parse('2026-12-08T00:00:20Z')))
  })

  it('rejects a stale ready write-through that arrives after the projection expired (watermark fence)', async () => {
    const boxId = randomUUID()
    await service.invalidateAndWait({ ...base(boxId), updatedAt: at('2026-12-08T00:00:30Z') })
    // Simulate the projection's TTL expiry (or the fail-closed DEL): the
    // watermark must outlive it and fence off delayed stale write-throughs.
    await redis.del(`box:exec-snapshot:v1:${boxId}`)

    await service.invalidateAndWait({ ...base(boxId), updatedAt: at('2026-12-08T00:00:10Z') })

    expect(await storedSnapshot(boxId)).toBeNull()
    expect(await redis.get(`box:exec-snapshot-wm:v1:${boxId}`)).toBe(String(Date.parse('2026-12-08T00:00:30Z')))
    // A legitimately newer write still passes the fence.
    await service.invalidateAndWait({ ...base(boxId), runnerId: 'runner-2', updatedAt: at('2026-12-08T00:00:40Z') })
    await expect(service.getStartedExecSnapshot(boxId, 'org-1')).resolves.toMatchObject({ runnerId: 'runner-2' })
  })

  it('keeps the watermark across the fallback DEL so a later stale write is still fenced', async () => {
    const boxId = randomUUID()
    await service.invalidateAndWait({ ...base(boxId), updatedAt: at('2026-12-08T00:00:30Z') })
    // Simulate the fail-closed fallback DEL: only the projection is removed.
    await redis.del(`box:exec-snapshot:v1:${boxId}`)
    expect(await redis.get(`box:exec-snapshot-wm:v1:${boxId}`)).toBe(String(Date.parse('2026-12-08T00:00:30Z')))

    await service.invalidateAndWait(stopping(boxId, '2026-12-08T00:00:10Z'))

    expect(await storedSnapshot(boxId)).toBeNull()
    expect(await redis.get(`box:exec-snapshot-wm:v1:${boxId}`)).toBe(String(Date.parse('2026-12-08T00:00:30Z')))
  })

  it('keeps the non-ready projection on an equal timestamp', async () => {
    const boxId = randomUUID()
    await service.invalidateAndWait({ ...base(boxId), updatedAt: at('2026-12-08T00:00:10Z') })
    await service.invalidateAndWait({ ...base(boxId), pending: true, updatedAt: at('2026-12-08T00:00:10Z') })

    await expect(service.getStartedExecSnapshot(boxId, 'org-1')).resolves.toBeNull()
  })

  it('replaces a stale pending snapshot with the admission-commit write-through (read side passes)', async () => {
    const boxId = randomUUID()
    // The snapshot an earlier committed write stored while the box was still
    // PENDING admission: the read side rejects it until the TTL expires it.
    await service.invalidateAndWait({
      ...base(boxId),
      pending: true,
      creationAdmission: BoxCreationAdmission.PENDING,
      updatedAt: at('2026-12-08T00:00:00Z'),
    })
    await expect(service.getStartedExecSnapshot(boxId, 'org-1')).resolves.toBeNull()

    // The admission commit's write-through is strictly newer (the UPDATE
    // carries the DB-monotonic stamp) and admitted: it must replace the stale
    // snapshot so the admitted box's exec stops walking the slow path.
    await service.invalidateAndWait({
      ...base(boxId),
      creationAdmission: BoxCreationAdmission.ADMITTED,
      updatedAt: at('2026-12-08T00:00:01Z'),
    })

    await expect(service.getStartedExecSnapshot(boxId, 'org-1')).resolves.toMatchObject({
      creationAdmission: BoxCreationAdmission.ADMITTED,
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      pending: false,
      updatedAt: Date.parse('2026-12-08T00:00:01Z'),
    })
  })

  // The query-result cache client writes every cache id under its 'typeorm:'
  // key prefix (the datasource cache options in app.module.ts), so the
  // invalidation must DEL that prefixed key — a prefix mismatch would leave
  // stale entries serving reads until the TTL.
  it('deletes the TypeORM query-result cache entry under its key prefix', async () => {
    const boxId = randomUUID()
    const typeorm = redis.duplicate()
    typeorm.options.keyPrefix = 'typeorm:'
    try {
      const cacheId = boxLookupCacheKeyById({ organizationId: 'org-1', returnDestroyed: false, id: boxId })
      await typeorm.set(cacheId, 'cached-rows')
      expect(await typeorm.get(cacheId)).toBe('cached-rows')

      await service.invalidateAndWait({ id: boxId, organizationId: 'org-1', name: 'my-box' })

      expect(await typeorm.get(cacheId)).toBeNull()
    } finally {
      typeorm.disconnect()
    }
  })
})
