/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID } from 'node:crypto'
import { setTimeout as delay } from 'node:timers/promises'
import { EventEmitter2 } from '@nestjs/event-emitter'
import Redis from 'ioredis'
import { DataSource, EntityManager, Repository } from 'typeorm'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { AddOrganizationActivationFacts1792490000000 } from '../../migrations/pre-deploy/1792490000000-add-organization-activation-facts-migration'
import { AddBoxCreationQuotaIndex1795478400000 } from '../../migrations/pre-deploy/1795478400000-add-box-creation-quota-index-migration'
import { BoxEvents } from '../constants/box-events.constants'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { Box } from '../entities/box.entity'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import { BoxCreationLimitExceededError } from '../errors/box-creation-limit.error'
import { BoxConflictError } from '../errors/box-conflict.error'
import { BoxRepository } from '../repositories/box.repository'
import { BoxCreationQuotaService } from './box-creation-quota.service'
import { LockOwnershipLostError, RedisLockProvider } from '../common/redis-lock.provider'

const describeIfServices = process.env.DB_HOST && process.env.REDIS_HOST ? describe : describe.skip
const schemaName = `redis_box_quota_${process.pid}_${randomUUID().replaceAll('-', '')}`
const organizationId = randomUUID()
const otherOrganizationId = randomUUID()
// The scheduled reconciliation scans `box:quota:{*}:ready` across the whole
// logical database it is connected to, and repairs every ready organization it
// finds against this schema: a key prefix cannot isolate the suite, because the
// pattern is not prefixed. A dedicated logical database keeps a local API on
// database 0 and its quota entries out of that scan. Each run picks its own
// database (1..15) from its pid, and the run lock below turns a pid collision
// into an explicit failure instead of one run flushing the other's quota state.
const redisDatabase = 1 + (process.pid % 15)
const runLockKey = `box:quota:integration-run-lock:db${redisDatabase}`

// Captured before any test spies on Date.now, so the count polling below
// keeps a real clock while a test drives the service's observation stamps
// through a mocked one.
const realNow = Date.now.bind(Date)

function keys(organizationId: string) {
  const prefix = `box:quota:{${encodeURIComponent(organizationId)}}`
  return { count: `${prefix}:count`, boxes: `${prefix}:boxes`, ready: `${prefix}:ready` }
}

function newBox(name: string, owner = organizationId): Box {
  const box = new Box('us', name)
  box.organizationId = owner
  box.osUser = 'boxlite'
  box.labels = {}
  box.pending = true
  return box
}

describeIfServices('Redis Box creation quota (real PostgreSQL and Redis)', () => {
  let dataSource: DataSource
  let boxes: Repository<Box>
  let repository: BoxRepository
  let quota: BoxCreationQuotaService
  let redis: Redis
  let lockRedis: Redis
  let events: EventEmitter2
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
      entities: [Box, BoxLastActivity],
      namingStrategy: new CustomNamingStrategy(),
      entitySkipConstructor: true,
      synchronize: false,
      migrations: [AddOrganizationActivationFacts1792490000000, AddBoxCreationQuotaIndex1795478400000],
      migrationsTransactionMode: 'each',
      extra: { max: 10, options: `-c search_path=${schemaName},public` },
    }).initialize()
    await dataSource.query(`CREATE SCHEMA "${schemaName}"`)
    ownsSchema = true
    await dataSource.synchronize()
    await dataSource.query('CREATE TABLE organization (id uuid PRIMARY KEY)')
    await dataSource.query('INSERT INTO organization (id) VALUES ($1), ($2)', [organizationId, otherOrganizationId])
    await dataSource.runMigrations()
    boxes = dataSource.getRepository(Box)

    redis = new Redis({
      host: process.env.REDIS_HOST,
      port: Number(process.env.REDIS_PORT || 6379),
      username: process.env.REDIS_USERNAME || undefined,
      password: process.env.REDIS_PASSWORD || undefined,
      db: redisDatabase,
      lazyConnect: true,
      connectTimeout: 2_000,
      maxRetriesPerRequest: 1,
      retryStrategy: null,
    })
    await redis.connect()
    // Two parallel runs can still land on the same logical database (pid % 15
    // collides): a run lock on database 0, keyed by that database, turns the
    // collision into an explicit failure instead of one run's flushdb deleting
    // the other's quota state mid-suite.
    lockRedis = new Redis({
      host: process.env.REDIS_HOST,
      port: Number(process.env.REDIS_PORT || 6379),
      username: process.env.REDIS_USERNAME || undefined,
      password: process.env.REDIS_PASSWORD || undefined,
      db: 0,
      lazyConnect: true,
      connectTimeout: 2_000,
      maxRetriesPerRequest: 1,
      retryStrategy: null,
    })
    await lockRedis.connect()
    let locked = false
    const lockDeadline = Date.now() + 10_000
    while (!locked) {
      locked = (await lockRedis.set(runLockKey, String(process.pid), 'EX', 30, 'NX')) === 'OK'
      if (!locked && Date.now() > lockDeadline) {
        throw new Error(
          `Redis quota integration run lock ${runLockKey} is still held: another run owns logical database ${redisDatabase}`,
        )
      }
      if (!locked) await delay(500)
    }
    // A run that died mid-suite leaves ready markers behind, and each one is
    // repaired by the scheduled pass.
    await redis.flushdb()
    const config = {
      get: jest.fn((key: string) => {
        if (key === 'boxCreationQuota.redisEnabled') return true
        if (key === 'boxSync.organizationActivityAsync') return false
        return undefined
      }),
    }
    quota = new BoxCreationQuotaService(redis, dataSource, config as never, new RedisLockProvider(redis))
    events = new EventEmitter2()
    events.on(BoxEvents.STATE_UPDATED, (event: BoxStateUpdatedEvent) => {
      void quota.handleBoxStateUpdated(event)
    })
    repository = new BoxRepository(
      dataSource,
      events,
      { invalidate: jest.fn(), invalidateOrgId: jest.fn() } as never,
      config as never,
    )
    Object.assign(repository, { creationQuota: quota })
  }, 30_000)

  beforeEach(async () => {
    await dataSource.query(`DELETE FROM "${schemaName}"."organization_activation_facts"`)
    await dataSource.query(`DELETE FROM "${schemaName}"."box_last_activity"`)
    await dataSource.query(`DELETE FROM "${schemaName}"."box"`)
    const orgKeys = [organizationId, otherOrganizationId].flatMap((id) => Object.values(keys(id)))
    await redis.del(...orgKeys)
    // Release tombstones outlive the row cleanup and must not fence a later
    // test's tracks: sweep them by pattern (same logical database, same slot).
    let cursor = '0'
    do {
      const [next, found] = await redis.scan(cursor, 'MATCH', 'box:quota:{*}:released:*', 'COUNT', 100)
      cursor = next
      if (found.length > 0) await redis.del(...found)
    } while (cursor !== '0')
  })

  afterAll(async () => {
    try {
      if (redis) {
        const orgKeys = [organizationId, otherOrganizationId].flatMap((id) => Object.values(keys(id)))
        if (redis.status === 'ready') await redis.del(...orgKeys).catch(() => undefined)
      }
      if (lockRedis) {
        await lockRedis.del(runLockKey).catch(() => undefined)
      }
      if (dataSource?.isInitialized) {
        if (ownsSchema) await dataSource.query(`DROP SCHEMA IF EXISTS "${schemaName}" CASCADE`)
      }
    } finally {
      // A failed cleanup step must not strand the connections, the run lock,
      // or the schema: every teardown releases in the finally block.
      redis?.disconnect()
      lockRedis?.disconnect()
      if (dataSource?.isInitialized) {
        await dataSource.destroy().catch(() => undefined)
      }
    }
  })

  async function expectRedisCount(owner: string, expected: number): Promise<void> {
    let actual: string | null = null
    const deadline = realNow() + 2_000
    while (realNow() < deadline) {
      actual = await redis.get(keys(owner).count)
      if (actual === String(expected)) return
      await delay(10)
    }
    expect(actual).toBe(String(expected))
  }

  async function postgresBoxCount(): Promise<number> {
    const [row] = await dataSource.query(`SELECT count(*)::int AS count FROM "${schemaName}"."box"`)
    return row.count
  }

  it('backfills existing Boxes and never calls PostgreSQL COUNT on the Redis path', async () => {
    await boxes.insert(newBox('existing'))
    const count = jest.spyOn(EntityManager.prototype, 'count')
    try {
      await repository.insert(newBox('new'), 2)
      expect(count).not.toHaveBeenCalled()
    } finally {
      count.mockRestore()
    }

    expect(await postgresBoxCount()).toBe(2)
    expect(await dataSource.getRepository(BoxLastActivity).count()).toBe(1)
    await expectRedisCount(organizationId, 2)
    for (const key of Object.values(keys(organizationId))) expect(await redis.ttl(key)).toBe(-1)

    await expect(repository.insert(newBox('over-limit'), 2)).rejects.toBeInstanceOf(BoxCreationLimitExceededError)
    expect(await postgresBoxCount()).toBe(2)
    await expectRedisCount(organizationId, 2)
  }, 20_000)

  it('allows exactly one of two creates competing for the final slot', async () => {
    const results = await Promise.allSettled([
      repository.insert(newBox('final-a'), 1),
      repository.insert(newBox('final-b'), 1),
    ])

    expect(results.filter((result) => result.status === 'fulfilled')).toHaveLength(1)
    const failures = results.filter((result): result is PromiseRejectedResult => result.status === 'rejected')
    expect(failures).toHaveLength(1)
    expect(failures[0].reason).toBeInstanceOf(BoxCreationLimitExceededError)
    expect(await postgresBoxCount()).toBe(1)
    await expectRedisCount(organizationId, 1)
  }, 20_000)

  it('admits a same-organization burst up to the limit without contention failures', async () => {
    const results = await Promise.allSettled(
      Array.from({ length: 20 }, (_, index) => repository.insert(newBox(`burst-${index}`), 20)),
    )

    expect(results.filter((result) => result.status === 'rejected')).toEqual([])
    expect(await postgresBoxCount()).toBe(20)
    await expectRedisCount(organizationId, 20)
    await expect(repository.insert(newBox('one-too-many'), 20)).rejects.toBeInstanceOf(BoxCreationLimitExceededError)
    expect(await postgresBoxCount()).toBe(20)
  }, 30_000)

  it('does not let a duplicate Box ID failure release the existing reservation', async () => {
    const original = newBox('owned-box')
    await repository.insert(original, 2)

    await expect(repository.insert(original, 2)).rejects.toBeInstanceOf(BoxConflictError)
    expect(await postgresBoxCount()).toBe(1)
    await expectRedisCount(organizationId, 1)

    await repository.insert(newBox('next-box'), 2)
    await expectRedisCount(organizationId, 2)
  }, 20_000)

  it('rebuilds a missing Box hash before admitting another create', async () => {
    await boxes.insert(newBox('existing'))
    await quota.reconcileOrganization(organizationId)
    await redis.del(keys(organizationId).boxes)
    const reconcile = jest.spyOn(quota, 'reconcileOrganization')

    try {
      await repository.insert(newBox('after-loss'), 2)
      expect(reconcile).toHaveBeenCalled()
    } finally {
      reconcile.mockRestore()
    }

    expect(await postgresBoxCount()).toBe(2)
    await expectRedisCount(organizationId, 2)
    expect(await redis.hlen(keys(organizationId).boxes)).toBe(2)
  }, 20_000)

  it('releases a failed insertion so a different name can use the reservation', async () => {
    await repository.insert(newBox('same-name'), 2)
    await expect(repository.insert(newBox('same-name'), 2)).rejects.toMatchObject({ code: '23505' })
    await expectRedisCount(organizationId, 1)

    await repository.insert(newBox('different-name'), 2)
    expect(await postgresBoxCount()).toBe(2)
    await expectRedisCount(organizationId, 2)
  }, 20_000)

  it('releases on an excluded state and counts ERROR recovery without deleting excess Boxes', async () => {
    const first = newBox('first')
    await repository.insert(first, 1)
    first.state = BoxState.ERROR
    await boxes.update(first.id, { state: BoxState.ERROR })
    events.emit(BoxEvents.STATE_UPDATED, new BoxStateUpdatedEvent(first, BoxState.STARTED, BoxState.ERROR))
    await expectRedisCount(organizationId, 0)

    await repository.insert(newBox('second'), 1)
    first.state = BoxState.STOPPED
    await boxes.update(first.id, { state: BoxState.STOPPED })
    events.emit(BoxEvents.STATE_UPDATED, new BoxStateUpdatedEvent(first, BoxState.ERROR, BoxState.STOPPED))
    await expectRedisCount(organizationId, 2)

    await expect(repository.insert(newBox('third'), 1)).rejects.toBeInstanceOf(BoxCreationLimitExceededError)
    expect(await postgresBoxCount()).toBe(2)
  }, 20_000)

  // RELEASE fences the resurrection race: a track whose observation predates
  // the release but whose eval lands after it must not re-add the entry the
  // release removed (a destroyed Box would keep its slot until reconciliation).
  // A track observed after the release — the ERROR -> STARTED recovery of the
  // same Box — still counts.
  it('fences a stale track behind a concurrent release and counts a track observed after it', async () => {
    const box = newBox('fenced-track')
    box.state = BoxState.STARTED
    await boxes.insert(box)
    await quota.reconcileOrganization(organizationId)
    await expectRedisCount(organizationId, 1)

    const clock = jest.spyOn(Date, 'now')
    try {
      // The release commits at t1 and leaves its tombstone.
      clock.mockReturnValue(2_000)
      await quota.handleBoxStateUpdated(
        new BoxStateUpdatedEvent({ ...box, state: BoxState.ERROR } as Box, BoxState.STARTED, BoxState.ERROR),
      )
      await expectRedisCount(organizationId, 0)

      // A stale track observed before the release (t0 < t1) is fenced: no
      // resurrection, and the undercount is marked dirty for reconciliation.
      clock.mockReturnValue(1_000)
      await quota.trackCommitted(organizationId, box.id)
      await expectRedisCount(organizationId, 0)
      expect(await redis.hexists(keys(organizationId).boxes, box.id)).toBe(0)
      expect((quota as any).dirtyOrganizations.has(organizationId)).toBe(true)
      ;(quota as any).dirtyOrganizations.delete(organizationId)

      // A track observed after the release is the recovery path and counts.
      clock.mockReturnValue(3_000)
      await quota.trackCommitted(organizationId, box.id)
      await expectRedisCount(organizationId, 1)
      expect(await redis.hexists(keys(organizationId).boxes, box.id)).toBe(1)
    } finally {
      clock.mockRestore()
    }
  }, 20_000)

  // The reconciliation pass reads its PG snapshot at t0; a release committing
  // after that read (t1 > t0) must not be undone by ENSURE_ACTIVE re-adding
  // the Box the snapshot still contained.
  it('does not resurrect a Box released after the reconciliation snapshot was read', async () => {
    const box = newBox('released-after-snapshot')
    box.state = BoxState.STARTED
    await boxes.insert(box)
    await quota.reconcileOrganization(organizationId)
    await expectRedisCount(organizationId, 1)

    const clock = jest.spyOn(Date, 'now')
    const findSpy = jest.spyOn(Repository.prototype, 'find')
    try {
      // The pass captures startedAt at t0, then reaches its PG snapshot read;
      // the release commits while that read is in flight.
      clock.mockReturnValue(1_000)
      const reconciling = quota.reconcileOrganization(organizationId)
      findSpy.mockImplementationOnce(async function (this: Repository<Box>, ...args: any[]) {
        clock.mockReturnValue(2_000)
        await quota.handleBoxStateUpdated(
          new BoxStateUpdatedEvent({ ...box, state: BoxState.ERROR } as Box, BoxState.STARTED, BoxState.ERROR),
        )
        // The once-implementation is consumed, so this re-entrant call runs
        // the spied-over original snapshot read.
        return (Repository.prototype.find as unknown as (...a: unknown[]) => Promise<unknown>).apply(this, args)
      })

      await reconciling

      // The release answered before ENSURE_ACTIVE ran, and the fence keeps
      // ENSURE_ACTIVE from resurrecting the entry the release removed.
      await expectRedisCount(organizationId, 0)
      expect(await redis.hexists(keys(organizationId).boxes, box.id)).toBe(0)
    } finally {
      findSpy.mockRestore()
      clock.mockRestore()
    }
  }, 20_000)

  it('reconciles missing active records, stale reservations, and counter/hash drift', async () => {
    const active = newBox('active')
    await boxes.insert(active)
    await quota.reconcileOrganization(organizationId)
    await expectRedisCount(organizationId, 1)

    await redis.hdel(keys(organizationId).boxes, active.id)
    await quota.reconcileOrganization(organizationId)
    await expectRedisCount(organizationId, 1)

    await redis.hset(keys(organizationId).boxes, 'stale-box', 'reserved:1')
    await redis.incr(keys(organizationId).count)
    await quota.reconcileOrganization(organizationId)
    await expectRedisCount(organizationId, 1)

    await redis.hset(keys(organizationId).boxes, 'recent-box', `reserved:${Date.now()}`)
    await redis.incr(keys(organizationId).count)
    await quota.reconcileOrganization(organizationId)
    await expectRedisCount(organizationId, 2)
    expect(await postgresBoxCount()).toBe(1)
  }, 20_000)

  it('keeps concurrent replica reconciliation idempotent', async () => {
    await boxes.insert(Array.from({ length: 5 }, (_, index) => newBox(`replica-${index}`)))
    const otherReplica = new BoxCreationQuotaService(
      redis,
      dataSource,
      { get: () => true } as never,
      new RedisLockProvider(redis),
    )

    await Promise.all([quota.reconcileOrganization(organizationId), otherReplica.reconcileOrganization(organizationId)])

    await expectRedisCount(organizationId, 5)
    expect(await redis.hlen(keys(organizationId).boxes)).toBe(5)
  }, 20_000)

  it('repairs a completely missed state event during scheduled reconciliation', async () => {
    const active = newBox('missed-event')
    await repository.insert(active, 1)
    await boxes.update(active.id, { state: BoxState.DESTROYING })

    await quota.reconcileDirty()

    await expectRedisCount(organizationId, 0)
    expect(await postgresBoxCount()).toBe(1)
  }, 20_000)

  it('tracks an unlimited warm-pool ownership claim', async () => {
    const warm = newBox('warm', BOX_WARM_POOL_UNASSIGNED_ORGANIZATION)
    warm.state = BoxState.STARTED
    warm.pending = false
    await boxes.insert(warm)

    await repository.update(warm.id, {
      updateData: { organizationId, name: 'claimed-warm' },
      entity: warm,
    })
    // The repository tracks asynchronously. The same call awaited here makes
    // sure the dirty mark is set before the scheduled pass snapshots it.
    await quota.trackCommitted(organizationId, warm.id)
    await quota.reconcileDirty()

    await expectRedisCount(organizationId, 1)
    expect(await postgresBoxCount()).toBe(1)
  }, 20_000)

  it('tracks an unlimited create through best-effort reconciliation', async () => {
    const created = newBox('unlimited')
    await repository.insert(created)
    // The repository tracks asynchronously. The same call awaited here makes
    // sure the dirty mark is set before the scheduled pass snapshots it.
    await quota.trackCommitted(organizationId, created.id)
    await quota.reconcileDirty()

    await expectRedisCount(organizationId, 1)
    expect(await postgresBoxCount()).toBe(1)
  }, 20_000)

  it('does not scan a ready organization while another replica owns its lease', async () => {
    await quota.reconcileOrganization(organizationId)
    const locks = new RedisLockProvider(redis)
    const lease = await locks.acquireLease(`box:quota:{${encodeURIComponent(organizationId)}}:reconcile`, 60)
    expect(lease).not.toBeNull()
    const reconcile = jest.spyOn(quota, 'reconcileOrganization')
    try {
      await quota.reconcileDirty()
      expect(reconcile).not.toHaveBeenCalled()
    } finally {
      await lease?.release()
      reconcile.mockRestore()
    }
  }, 20_000)

  it('fences mutations from a superseded reconciliation owner', async () => {
    const locks = new RedisLockProvider(redis)
    const key = `box:quota:{${encodeURIComponent(organizationId)}}:reconcile`
    const first = await locks.acquireLease(key, 60)
    expect(first).not.toBeNull()
    await redis.del(key)
    const successor = await locks.acquireLease(key, 60)
    expect(successor).not.toBeNull()
    try {
      await expect(quota.reconcileOrganization(organizationId, undefined, first!.fencingToken)).rejects.toBeInstanceOf(
        LockOwnershipLostError,
      )
    } finally {
      await first?.release()
      await successor?.release()
    }
  }, 20_000)

  it('does not release an active Box admitted after the PG snapshot', async () => {
    await quota.reconcileOrganization(organizationId)
    const find = boxes.find.bind(boxes)
    let releaseSnapshot!: () => void
    let snapshotReady!: () => void
    const ready = new Promise<void>((resolve) => (snapshotReady = resolve))
    const release = new Promise<void>((resolve) => (releaseSnapshot = resolve))
    const spy = jest.spyOn(boxes, 'find').mockImplementation(async (options?: any) => {
      const snapshot = await find(options)
      snapshotReady()
      await release
      return snapshot
    })
    try {
      const reconciling = quota.reconcileOrganization(organizationId)
      await ready
      const admitted = newBox('admitted-during-reconcile')
      await boxes.insert(admitted)
      await quota.trackCommitted(organizationId, admitted.id)
      releaseSnapshot()
      await reconciling
    } finally {
      releaseSnapshot()
      spy.mockRestore()
    }

    await expectRedisCount(organizationId, 1)
  }, 20_000)

  it('does not release a reservation that becomes active after the Redis snapshot', async () => {
    await quota.reconcileOrganization(organizationId)
    const boxId = 'activated-during-reconcile'
    await redis.hset(keys(organizationId).boxes, boxId, 'reserved:1')
    await redis.incr(keys(organizationId).count)

    const readHash = redis.hgetall.bind(redis)
    let releaseSnapshot!: () => void
    let snapshotReady!: () => void
    const ready = new Promise<void>((resolve) => (snapshotReady = resolve))
    const release = new Promise<void>((resolve) => (releaseSnapshot = resolve))
    const spy = jest.spyOn(redis, 'hgetall').mockImplementation(async (key: string) => {
      const snapshot = await readHash(key)
      snapshotReady()
      await release
      return snapshot
    })
    try {
      const reconciling = quota.reconcileOrganization(organizationId)
      await ready
      await quota.trackCommitted(organizationId, boxId)
      releaseSnapshot()
      await reconciling
    } finally {
      releaseSnapshot()
      spy.mockRestore()
    }

    await expectRedisCount(organizationId, 1)
    expect((await redis.hget(keys(organizationId).boxes, boxId))?.startsWith('active:')).toBe(true)
  }, 20_000)

  it('does not release a same-ID reservation recreated with the same timestamp', async () => {
    await quota.reconcileOrganization(organizationId)
    const boxId = 'recreated-reservation'
    const now = jest.spyOn(Date, 'now').mockReturnValue(1)
    await quota.reserveExisting(organizationId, boxId, 10)

    const readHash = redis.hgetall.bind(redis)
    let releaseSnapshot!: () => void
    let snapshotReady!: () => void
    const ready = new Promise<void>((resolve) => (snapshotReady = resolve))
    const release = new Promise<void>((resolve) => (releaseSnapshot = resolve))
    const hashSpy = jest.spyOn(redis, 'hgetall').mockImplementation(async (key: string) => {
      const snapshot = await readHash(key)
      snapshotReady()
      await release
      return snapshot
    })
    try {
      now.mockReturnValue(2_000_000_000_000)
      const reconciling = quota.reconcileOrganization(organizationId)
      await ready
      await quota.releaseExisting(organizationId, boxId)
      now.mockReturnValue(1)
      await quota.reserveExisting(organizationId, boxId, 10)
      now.mockReturnValue(2_000_000_000_000)
      releaseSnapshot()
      await reconciling
    } finally {
      releaseSnapshot()
      hashSpy.mockRestore()
      now.mockRestore()
    }

    await expectRedisCount(organizationId, 1)
    expect(await redis.hexists(keys(organizationId).boxes, boxId)).toBe(1)
  }, 20_000)

  it('isolates quota counters by organization', async () => {
    await repository.insert(newBox('first-org'), 1)
    await repository.insert(newBox('second-org', otherOrganizationId), 1)

    await expectRedisCount(organizationId, 1)
    await expectRedisCount(otherOrganizationId, 1)
    await expect(repository.insert(newBox('first-org-over'), 1)).rejects.toBeInstanceOf(BoxCreationLimitExceededError)
    expect(await postgresBoxCount()).toBe(2)
  }, 20_000)
})
