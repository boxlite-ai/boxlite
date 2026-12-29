import { randomUUID } from 'node:crypto'
import { DataSource } from 'typeorm'
import { BoxRepository } from './box.repository'
import { BoxConflictError } from '../errors/box-conflict.error'
import { Box } from '../entities/box.entity'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { Migration1741087887225 } from '../../migrations/1741087887225-migration'
import { AddBoxLifecycleSeconds1784250000000 } from '../../migrations/pre-deploy/1784250000000-add-box-lifecycle-seconds-migration'
import { AddBoxUsagePeriods1785250000000 } from '../../migrations/pre-deploy/1785250000000-add-box-usage-periods-migration'
import { AddBoxUsageExportOutbox1786100000000 } from '../../migrations/pre-deploy/1786100000000-add-box-usage-export-outbox-migration'
import { AddUsageConcurrencyIndexes1786340000000 } from '../../migrations/pre-deploy/1786340000000-add-usage-concurrency-indexes-migration'
import { AddBoxContainerProcessOptions1786400000000 } from '../../migrations/pre-deploy/1786400000000-add-box-container-process-options-migration'
import { AddBoxSecrets1787000000000 } from '../../migrations/pre-deploy/1787000000000-add-box-secrets-migration'
import { AddImageCatalog1787100000000 } from '../../migrations/pre-deploy/1787100000000-add-image-catalog-migration'
import { ReplaceBoxNetworkFlags1791000000000 } from '../../migrations/pre-deploy/1791000000000-replace-box-network-flags-migration'
import { DropBoxNetworkFlags1791000000000 } from '../../migrations/post-deploy/1791000000000-drop-box-network-flags-migration'
import { AddGuestPrivileged1792540800000 } from '../../migrations/pre-deploy/1792540800000-add-guest-privileged-migration'
import { AddCloudAppPlatform1793780100000 } from '../../migrations/pre-deploy/1793780100000-add-cloud-app-platform-migration'
import { AddNestedVirtualizationAllowlist1793870400000 } from '../../migrations/pre-deploy/1793870400000-add-nested-virtualization-allowlist-migration'
import { AddCheckpoints1793923200000 } from '../../migrations/pre-deploy/1793923200000-add-checkpoints-migration'
import { FractionalBoxCpus1794405600000 } from '../../migrations/pre-deploy/1794405600000-fractional-box-cpus-migration'
import { AddBoxMemoryMib1794484800000 } from '../../migrations/pre-deploy/1794484800000-add-box-memory-mib-migration'
import { AddAppBoxOwnership1794500000000 } from '../../migrations/pre-deploy/1794500000000-add-app-box-ownership-migration'
import { AddBoxCreationAdmission1796083200000 } from '../../migrations/pre-deploy/1796083200000-add-box-creation-admission-migration'
import { AddBoxRunnerReported1796688000000 } from '../../migrations/pre-deploy/1796688000000-add-box-runner-reported-migration'
import { AddBoxFailureCode1796860800000 } from '../../migrations/pre-deploy/1796860800000-add-box-failure-code-migration'
import { AddBoxExtendedOutbound1797426000000 } from '../../migrations/pre-deploy/1797426000000-add-box-extended-outbound-migration'
import { CreateOrganizationProxies1798416000000 } from '../../migrations/pre-deploy/1798416000000-create-organization-proxies-migration'

describe('BoxRepository creation admission', () => {
  function makeRepository(rows: Record<string, unknown>[]) {
    const query = jest.fn().mockResolvedValue([rows, rows.length])
    const repository = Object.create(BoxRepository.prototype) as BoxRepository
    const create = jest.fn((_entity, value) => value)
    const manager: Record<string, any> = { query, create }
    // set_config and the UPDATE must share one transaction/connection for the
    // lock_timeout to apply; the production code wraps them in one.
    manager.transaction = (callback: (transactionalManager: any) => unknown) => callback(manager)
    const cacheInvalidation = {
      invalidate: jest.fn(),
      invalidateAndWait: jest.fn().mockResolvedValue(undefined),
    }
    const logger = { warn: jest.fn(), log: jest.fn(), error: jest.fn(), debug: jest.fn() }
    Object.assign(repository as any, {
      repository: { manager },
      boxLookupCacheInvalidationService: cacheInvalidation,
      logger,
    })
    return { repository, query, cacheInvalidation, logger }
  }

  it('changes only admission columns under an expected-state guard', async () => {
    const row = {
      id: 'box-1',
      organizationId: 'org-1',
      name: 'my-box',
      runnerId: 'runner-1',
      state: 'started',
      desiredState: 'started',
      pending: false,
      autoResume: true,
      autoStop: 0,
      creationAdmission: 'admitted',
      updatedAt: new Date('2026-12-10T00:00:01Z'),
    }
    const { repository, query, cacheInvalidation } = makeRepository([row])

    const updated = await repository.transitionCreationAdmission('box-1', 'pending' as any, 'admitted' as any)

    expect(updated).toMatchObject({ id: 'box-1', creationAdmission: 'admitted' })
    const [lockSql, lockParameters] = query.mock.calls[0]
    expect(lockSql).toContain('set_config')
    expect(lockParameters).toEqual(['5000ms'])
    const [sql, parameters] = query.mock.calls[1]
    expect(sql).toContain('WHERE box.id = $1 AND "creationAdmission" = $2')
    // The ADMITTED commit refuses Boxes a concurrent delete or failure already
    // moved past recovery.
    expect(sql).toContain(`AND state NOT IN ('error', 'destroying', 'destroyed', 'archiving', 'archived')`)
    expect(sql).toContain(`AND "desiredState" <> 'destroyed'`)
    expect(sql).not.toContain('"state" =')
    expect(sql).toContain('FOR NO KEY UPDATE')
    expect(sql).toContain('"creationAdmissionUpdatedAt" = stamp.stamp')
    expect(sql).toContain('"updatedAt" = stamp.stamp')
    expect(sql).toContain('AND box."updatedAt" < stamp.stamp')
    expect(sql).toContain(
      `SELECT GREATEST(clock_timestamp(), "updatedAt" + interval '1 millisecond') AS stamp FROM eligible`,
    )
    expect(parameters).toEqual(['box-1', 'pending', 'admitted', null])
    // The cache invalidation runs after the commit, awaited, and carries the
    // full exec projection of the committed row so the write-through replaces
    // the stale pending snapshot with the admitted one.
    expect(cacheInvalidation.invalidateAndWait).toHaveBeenCalledWith({
      id: 'box-1',
      organizationId: 'org-1',
      name: 'my-box',
      runnerId: 'runner-1',
      state: 'started',
      desiredState: 'started',
      pending: false,
      autoResume: true,
      autoStop: 0,
      creationAdmission: 'admitted',
      updatedAt: new Date('2026-12-10T00:00:01Z'),
    })
  })

  it('leaves the rejection transition unguarded by terminal states', async () => {
    const { repository, query } = makeRepository([{ id: 'box-1', creationAdmission: 'rejected' }])

    await repository.transitionCreationAdmission('box-1', 'pending' as any, 'rejected' as any, 'quota')

    const [sql] = query.mock.calls[1]
    expect(sql).not.toContain('archived')
  })

  // The admission commit already happened; a failed or timed-out cache
  // invalidation must not fail the transition — the caller answers 409 on the
  // stale entry until the cache TTL expires it.
  it('returns the transitioned Box and warns when the cache invalidation rejects', async () => {
    const { repository, cacheInvalidation, logger } = makeRepository([{ id: 'box-1', creationAdmission: 'admitted' }])
    cacheInvalidation.invalidateAndWait.mockRejectedValue(new Error('redis down'))

    const updated = await repository.transitionCreationAdmission('box-1', 'pending' as any, 'admitted' as any)

    expect(updated).toMatchObject({ id: 'box-1', creationAdmission: 'admitted' })
    expect(logger.warn).toHaveBeenCalledWith(
      expect.stringContaining('Post-commit cache invalidation incomplete for box box-1'),
    )
  })

  // A connected-but-silent Redis never rejects the invalidation pipeline; the
  // deadline answers the same logged incomplete invalidation and the committed
  // admission still returns.
  it('returns the transitioned Box when a silent Redis stalls the cache invalidation', async () => {
    jest.useFakeTimers()
    try {
      const { repository, cacheInvalidation, logger } = makeRepository([{ id: 'box-1', creationAdmission: 'admitted' }])
      cacheInvalidation.invalidateAndWait.mockReturnValue(new Promise(() => undefined))

      const updated = repository.transitionCreationAdmission('box-1', 'pending' as any, 'admitted' as any)
      await jest.advanceTimersByTimeAsync(1_000)

      await expect(updated).resolves.toMatchObject({ id: 'box-1', creationAdmission: 'admitted' })
      expect(logger.warn).toHaveBeenCalledWith(
        expect.stringContaining('Post-commit cache invalidation incomplete for box box-1'),
      )
    } finally {
      jest.useRealTimers()
    }
  })

  it('rejects a stale or duplicate admission transition', async () => {
    const { repository } = makeRepository([])

    await expect(
      repository.transitionCreationAdmission('box-1', 'pending' as any, 'rejected' as any, 'quota'),
    ).rejects.toBeInstanceOf(BoxConflictError)
  })

  it('excludes destroyed Boxes from the rejected compensation scan', async () => {
    const { repository } = makeRepository([])
    const getRawAndEntities = jest.fn().mockResolvedValue({ entities: [], raw: [] })
    const queryBuilder: Record<string, any> = {}
    for (const method of ['where', 'andWhere', 'orderBy', 'addOrderBy', 'take', 'addSelect']) {
      queryBuilder[method] = jest.fn().mockReturnValue(queryBuilder)
    }
    queryBuilder.getRawAndEntities = getRawAndEntities
    ;(repository as any).repository.createQueryBuilder = jest.fn(() => queryBuilder)

    const { boxes, cursor } = await repository.findRejectedForCompensation()

    expect(boxes).toEqual([])
    expect(cursor).toBeUndefined()
    expect(queryBuilder.where).toHaveBeenCalledWith('box.creationAdmission = :admission', {
      admission: 'rejected',
    })
    expect(queryBuilder.andWhere).toHaveBeenCalledWith('box.state != :destroyed', { destroyed: 'destroyed' })
    expect(queryBuilder.take).toHaveBeenCalledWith(100)
    expect(queryBuilder.andWhere).not.toHaveBeenCalledWith(
      '(box."creationAdmissionUpdatedAt", box.id) > (:afterUpdatedAt::timestamptz, :afterId)',
      expect.anything(),
    )
  })

  it('adds a raw microsecond tuple cursor when rotating the rejected scan', async () => {
    const { repository } = makeRepository([])
    const getRawAndEntities = jest.fn().mockResolvedValue({ entities: [], raw: [] })
    const queryBuilder: Record<string, any> = {}
    for (const method of ['where', 'andWhere', 'orderBy', 'addOrderBy', 'take', 'addSelect']) {
      queryBuilder[method] = jest.fn().mockReturnValue(queryBuilder)
    }
    queryBuilder.getRawAndEntities = getRawAndEntities
    ;(repository as any).repository.createQueryBuilder = jest.fn(() => queryBuilder)

    const { boxes, cursor } = await repository.findRejectedForCompensation(50, {
      updatedAtMicros: '2026-01-01T00:00:00.123456Z',
      id: 'box-a',
    })

    expect(boxes).toEqual([])
    expect(cursor).toBeUndefined()
    // The cursor binds as a raw timestamp string with an explicit cast: a JS
    // Date would truncate microseconds and replay the same page.
    expect(queryBuilder.andWhere).toHaveBeenCalledWith(
      '(box."creationAdmissionUpdatedAt", box.id) > (:afterUpdatedAt::timestamptz, :afterId)',
      { afterUpdatedAt: '2026-01-01T00:00:00.123456Z', afterId: 'box-a' },
    )
    expect(queryBuilder.addSelect).toHaveBeenCalledWith(
      expect.stringContaining('HH24:MI:SS.US"Z"'),
      'cursor_updated_at',
    )
    expect(queryBuilder.take).toHaveBeenCalledWith(50)
  })

  it('returns the last row as the microsecond cursor for the next page', async () => {
    const { repository } = makeRepository([])
    const entity = { id: 'box-b', creationAdmissionUpdatedAt: new Date('2026-01-01T00:00:00.123Z') }
    const getRawAndEntities = jest.fn().mockResolvedValue({
      entities: [{ id: 'box-a' }, entity],
      raw: [{ cursor_updated_at: '2026-01-01T00:00:00.123001Z' }, { cursor_updated_at: '2026-01-01T00:00:00.123456Z' }],
    })
    const queryBuilder: Record<string, any> = {}
    for (const method of ['where', 'andWhere', 'orderBy', 'addOrderBy', 'take', 'addSelect']) {
      queryBuilder[method] = jest.fn().mockReturnValue(queryBuilder)
    }
    queryBuilder.getRawAndEntities = getRawAndEntities
    ;(repository as any).repository.createQueryBuilder = jest.fn(() => queryBuilder)

    const { boxes, cursor } = await repository.findRejectedForCompensation()

    expect(boxes).toHaveLength(2)
    // The cursor must carry the raw six-digit timestamp, never the hydrated
    // millisecond Date the entity carries (which is what replayed pages).
    expect(cursor).toEqual({ updatedAtMicros: '2026-01-01T00:00:00.123456Z', id: 'box-b' })
  })
})

// The cursor's whole point is precision a JS Date cannot hold, so the rotation
// contract only proves out against a real PostgreSQL: same-millisecond
// rejections must not replay a page. Same private-database bootstrap as the
// usage ledger suite, which the box table needs for the same reason.
const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const databaseName = `admission_scan_${process.pid}_${randomUUID().replaceAll('-', '')}`

describeIfDatabase('BoxRepository findRejectedForCompensation (real PostgreSQL)', () => {
  let dataSource: DataSource

  beforeAll(async () => {
    const admin = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
    }).initialize()
    try {
      await admin.query(`CREATE DATABASE "${databaseName}"`)
    } finally {
      await admin.destroy()
    }

    dataSource = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: databaseName,
      entities: [Box, BoxLastActivity],
      namingStrategy: new CustomNamingStrategy(),
      synchronize: false,
      migrations: [AddCheckpoints1793923200000, CreateOrganizationProxies1798416000000],
    }).initialize()
    await dataSource.query(`DROP SCHEMA public CASCADE`)
    await dataSource.query(`CREATE SCHEMA public`)
    await dataSource.query(`CREATE EXTENSION IF NOT EXISTS "uuid-ossp"`)
    const queryRunner = dataSource.createQueryRunner()
    try {
      await new Migration1741087887225().up(queryRunner)
      await new AddBoxLifecycleSeconds1784250000000().up(queryRunner)
      await new AddBoxUsagePeriods1785250000000().up(queryRunner)
      await new AddBoxUsageExportOutbox1786100000000().up(queryRunner)
      await new AddUsageConcurrencyIndexes1786340000000().up(queryRunner)
      await new AddBoxContainerProcessOptions1786400000000().up(queryRunner)
      await new AddBoxSecrets1787000000000().up(queryRunner)
      await new AddImageCatalog1787100000000().up(queryRunner)
      await new ReplaceBoxNetworkFlags1791000000000().up(queryRunner)
      await new DropBoxNetworkFlags1791000000000().up(queryRunner)
      await new AddGuestPrivileged1792540800000().up(queryRunner)
      await new AddCloudAppPlatform1793780100000().up(queryRunner)
      await new AddNestedVirtualizationAllowlist1793870400000().up(queryRunner)
      await queryRunner.startTransaction()
      try {
        await new FractionalBoxCpus1794405600000().up(queryRunner)
        await new AddBoxMemoryMib1794484800000().up(queryRunner)
        await new AddAppBoxOwnership1794500000000().up(queryRunner)
        await queryRunner.commitTransaction()
      } catch (error) {
        await queryRunner.rollbackTransaction()
        throw error
      }
      // Its CONCURRENTLY index build cannot run inside the transaction above.
      await new AddBoxCreationAdmission1796083200000().up(queryRunner)
      await new AddBoxRunnerReported1796688000000().up(queryRunner)
      await new AddBoxFailureCode1796860800000().up(queryRunner)
      await queryRunner.startTransaction()
      await new AddBoxExtendedOutbound1797426000000().up(queryRunner)
      await queryRunner.commitTransaction()
    } finally {
      await queryRunner.release()
    }
    // The proxy migration checks both checkpoint data and TypeORM's migration history.
    await dataSource.runMigrations()
  }, 30_000)

  afterAll(async () => {
    if (!dataSource?.isInitialized) return
    await dataSource.destroy()
    const admin = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
    }).initialize()
    try {
      await admin.query(`DROP DATABASE IF EXISTS "${databaseName}"`)
    } finally {
      await admin.destroy()
    }
  })

  const insertRejected = (id: string, updatedAtMicros: string) =>
    dataSource.query(
      `INSERT INTO "box" ("id","organizationId","name","region","osUser","authToken","state","desiredState",
                          "cpu","gpu","mem","disk","pending","creationAdmission","creationAdmissionUpdatedAt")
       VALUES ($1,$2,$3,'us','root',$4,'started','started',2,0,4,10,false,'rejected',$5::timestamptz)`,
      [id, '5c2f6a48-8f2b-4a1e-9d31-2b7e6f0c1a45', `name-${id}`, `token-${id}`, updatedAtMicros],
    )

  it('pages past same-millisecond rejections at full microsecond precision', async () => {
    await dataSource.query(`DELETE FROM "box"`)
    // Three rejected rows inside one millisecond, microseconds 1, 2 and 3.
    await insertRejected('scan-a', '2026-06-01T12:00:00.000001Z')
    await insertRejected('scan-b', '2026-06-01T12:00:00.000002Z')
    await insertRejected('scan-c', '2026-06-01T12:00:00.000003Z')

    const repository = new BoxRepository(
      dataSource,
      { emit: () => undefined } as any,
      { invalidate: () => undefined } as any,
    )
    const ids: string[] = []
    let after: { updatedAtMicros: string; id: string } | undefined
    for (;;) {
      const { boxes, cursor } = await repository.findRejectedForCompensation(1, after)
      if (boxes.length === 0 || !cursor) break
      ids.push(...boxes.map((box: Box) => box.id))
      after = cursor
      if (ids.length >= 3) break
    }

    // Every row exactly once, oldest first: a millisecond-truncated cursor
    // would replay scan-a forever and starve scan-b and scan-c.
    expect(ids).toEqual(['scan-a', 'scan-b', 'scan-c'])
  }, 15_000)
})
