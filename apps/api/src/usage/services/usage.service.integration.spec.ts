/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID } from 'node:crypto'
import { createServer, Server } from 'node:http'
import { AddressInfo } from 'node:net'
import { Redis } from 'ioredis'
import { DataSource, IsNull, Not, Repository } from 'typeorm'
import { Box } from '../../box/entities/box.entity'
import { BoxLastActivity } from '../../box/entities/box-last-activity.entity'
import { BoxState } from '../../box/enums/box-state.enum'
import { BoxStateUpdatedEvent } from '../../box/events/box-state-updated.event'
import { BoxCreatedEvent } from '../../box/events/box-create.event'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../../box/constants/box.constants'
import { RedisLockProvider } from '../../box/common/redis-lock.provider'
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
import { AddBoxExtendedOutbound1797426000000 } from '../../migrations/pre-deploy/1797426000000-add-box-extended-outbound-migration'
import { CreateOrganizationProxies1798416000000 } from '../../migrations/pre-deploy/1798416000000-create-organization-proxies-migration'
import { AddBoxFailureCode1796860800000 } from '../../migrations/pre-deploy/1796860800000-add-box-failure-code-migration'
import { BoxService } from '../../box/services/box.service'
import { BoxUsagePeriod } from '../entities/box-usage-period.entity'
import { BoxUsagePeriodArchive } from '../entities/box-usage-period-archive.entity'
import { BoxUsageExportOutbox, UsageExportStatus } from '../entities/box-usage-export-outbox.entity'
import { UsageExportOutboxService } from './usage-export-outbox.service'
import { UsageExportPublisherService } from './usage-export-publisher.service'
import { UsageService } from './usage.service'
import { expectedOpenPeriod } from './expected-usage-period'
import { UsageConcurrencyService } from './usage-concurrency.service'
import { UsageConcurrencyGranularity } from '../dto/usage-concurrency.dto'

// The three cron jobs are a destructive archive transaction, a roll-over that
// rewrites resources, and a reconcile pass built on a left join from box to the
// ledger — none is observable without a real database, and the
// at-most-one-open-period invariant lives in a Postgres partial index whose
// WHERE clause no schema differ compares. The schema here is built by running
// the migrations, so these tests exercise the DDL that actually ships. Runs only
// when a Postgres and a Redis are reachable; skipped otherwise.
const describeIfDatabase = process.env.DB_HOST && process.env.REDIS_HOST ? describe : describe.skip

// Its own database, for the reason box.service.runner-assignment.integration
// already gives: this suite drops and recreates schema public wholesale, which
// takes uuid-ossp with it. Every sibling that isolates itself in a schema still
// defaults its ids to `uuid_generate_v4()`, a function living in that public —
// so CASCADE reaches out of the dropped schema and strips those defaults, and a
// suite running concurrently starts inserting NULL ids. A private database
// removes the coupling instead of ordering around it.
const databaseName = `usage_ledger_${process.pid}_${randomUUID().replaceAll('-', '')}`

const DAY_MS = 24 * 60 * 60 * 1000
// Cleared between tests. `box` is here because the reconcile pass reads it; the
// rest of the schema the initial migration builds is left in place untouched.
const TABLES = ['box_usage_periods', 'box_usage_periods_archive', 'box_usage_export_outbox', 'box']
// Older than the reconcile pass's grace window, so a box is eligible unless a
// test deliberately makes it fresh.
const SETTLED_AGO_MS = 10 * 60 * 1000

describeIfDatabase('UsageService (integration, real Postgres + Redis)', () => {
  let dataSource: DataSource
  let redis: Redis
  let periods: Repository<BoxUsagePeriod>
  let archives: Repository<BoxUsagePeriodArchive>
  let outboxes: Repository<BoxUsageExportOutbox>
  let ownsDatabase = false

  // One spelling of the DB_* connection, shared by the admin connections that
  // create and drop this run's database.
  const adminConnection = {
    type: 'postgres' as const,
    host: process.env.DB_HOST,
    port: Number(process.env.DB_PORT || 5432),
    username: process.env.DB_USERNAME,
    password: process.env.DB_PASSWORD,
  }

  // organizationId is a uuid on the box table, so it has to be a real one here
  // even though the ledger stores it as text.
  const box = {
    id: 'box-int-1',
    organizationId: '5c2f6a48-8f2b-4a1e-9d31-2b7e6f0c1a45',
    region: 'us',
    cpu: 2,
    gpu: 1,
    mem: 4,
    disk: 10,
  }

  // The service's own lock keys — cleared individually so a parallel spec
  // sharing this Redis keeps its state.
  const lockKeys = [
    `usage-period-${box.id}`,
    'close-and-reopen-usage-periods',
    'archive-usage-periods',
    'publish-usage-exports',
    'reconcile-usage-periods',
  ]

  const openPeriod = (overrides: Partial<BoxUsagePeriod> = {}) =>
    periods.save(
      periods.create({
        boxId: box.id,
        organizationId: box.organizationId,
        region: box.region,
        cpu: box.cpu,
        gpu: box.gpu,
        mem: box.mem,
        disk: box.disk,
        startAt: new Date(),
        endAt: null,
        ...overrides,
      }),
    )

  // Export is off by default here, matching a stage that has not enabled it, so
  // the pre-existing ledger tests keep asserting ledger behaviour alone.
  const outboxService = (enabled = false) =>
    new UsageExportOutboxService(outboxes, {
      get: () => enabled,
    } as any)

  const openPeriods = () => periods.find({ where: { endAt: IsNull() } })

  /**
   * Inserts a real box row. The reconcile pass joins the box table, so these
   * cases cannot use the stub above.
   */
  const insertBox = (
    overrides: Partial<typeof box> & {
      state: BoxState
      runnerId?: string
      pending?: boolean
      updatedAtMsAgo?: number
      creationAdmission?: string
      desiredState?: string
    },
  ) => {
    const row = {
      ...box,
      runnerId: null as string | null,
      pending: false,
      updatedAtMsAgo: SETTLED_AGO_MS,
      creationAdmission: 'admitted',
      desiredState: 'started',
      ...overrides,
    }
    return dataSource.query(
      `INSERT INTO "box" ("id","organizationId","name","region","osUser","authToken","state","desiredState",
                          "cpu","gpu","mem","disk","runnerId","pending","updatedAt","creationAdmission")
       VALUES ($1,$2,$3,$4,'root',$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)`,
      [
        row.id,
        row.organizationId,
        `name-${row.id}`,
        row.region,
        `token-${row.id}`,
        row.state,
        row.desiredState,
        row.cpu,
        row.gpu,
        row.mem,
        row.disk,
        row.runnerId,
        row.pending,
        new Date(Date.now() - row.updatedAtMsAgo),
        row.creationAdmission,
      ],
    )
  }

  /**
   * Everything the control plane runs to keep the ledger in step with box state:
   * the roll-over settles periods that have grown too long, the reconcile pass
   * settles periods that disagree with the box they bill for. Reads boxes from
   * the real table — a plain TypeORM repository satisfies the two methods the
   * service uses (findOne and createQueryBuilder).
   *
   * @param runnerIds shards the reconcile pass will visit on top of the always
   *   scanned "no runner" shard.
   */
  const settleLedger = async (runnerIds: string[] = []) => {
    const service = new UsageService(
      periods,
      new RedisLockProvider(redis),
      dataSource.getRepository(Box) as any,
      outboxService(),
      { find: async () => runnerIds.map((id) => ({ id })) } as any,
    )
    await service.closeAndReopenUsagePeriods()
    await service.reconcileUsagePeriods()
  }

  const serviceForBoxState = (state: BoxState, exportEnabled = false, boxOverrides: Partial<typeof box> = {}) =>
    new UsageService(
      periods,
      new RedisLockProvider(redis),
      { findOne: async () => ({ ...box, state, ...boxOverrides }) } as any,
      outboxService(exportEnabled),
      { find: async () => [] } as any,
    )

  const serviceForPersistedBox = (exportEnabled = false) =>
    new UsageService(
      periods,
      new RedisLockProvider(redis),
      dataSource.getRepository(Box) as any,
      outboxService(exportEnabled),
      { find: async () => [] } as any,
    )

  const isBlockedBy = async (blockerPid: number): Promise<boolean> => {
    const deadline = Date.now() + 5_000
    while (Date.now() < deadline) {
      const [{ blocked }] = await dataSource.query(
        `SELECT EXISTS (
           SELECT 1
           FROM pg_stat_activity
           WHERE $1 = ANY(pg_blocking_pids(pid))
         ) AS blocked`,
        [blockerPid],
      )
      if (blocked) {
        return true
      }
      await new Promise<void>((resolve) => setTimeout(resolve, 25))
    }
    return false
  }

  const quoted = TABLES.map((table) => `"${table}"`).join(', ')
  // CASCADE because box_last_activity references box.
  const truncateTables = () => dataSource.query(`TRUNCATE ${quoted} CASCADE`)

  beforeAll(async () => {
    // Entity-free, so no uuid column makes TypeORM create the extension on this
    // connection; CREATE DATABASE cannot run inside a transaction, and
    // dataSource.query is autocommit.
    const admin = await new DataSource({ ...adminConnection, database: process.env.DB_DATABASE }).initialize()
    try {
      await admin.query(`CREATE DATABASE "${databaseName}"`)
      ownsDatabase = true
    } finally {
      await admin.destroy()
    }

    dataSource = await new DataSource({
      ...adminConnection,
      database: databaseName,
      entities: [BoxUsagePeriod, BoxUsagePeriodArchive, BoxUsageExportOutbox, Box, BoxLastActivity],
      namingStrategy: new CustomNamingStrategy(),
      synchronize: false,
      migrations: [AddCheckpoints1793923200000, CreateOrganizationProxies1798416000000],
    }).initialize()

    // Rebuild the schema from the migrations every run, so these tests exercise
    // the DDL that ships rather than whatever an earlier run happened to leave.
    // The whole schema, not just the ledger: the reconcile pass joins the box
    // table, and box only exists as part of the initial migration.
    // Safe to drop wholesale only because the database above is this run's
    // alone: CASCADE takes uuid-ossp with it, and in a shared database it
    // would reach into every sibling schema and strip the `uuid_generate_v4()`
    // defaults off their tables.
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
      // `Box` is in `entities` above, so its repository SELECTs every column the
      // entity declares. Any migration that adds one has to be listed here too,
      // or the reconcile pass queries a column this database does not have and
      // silently finds no boxes.
      await new AddBoxContainerProcessOptions1786400000000().up(queryRunner)
      await new AddBoxSecrets1787000000000().up(queryRunner)
      // Adds `box.imageIsOrgOwned` alongside the catalog tables.
      await new AddImageCatalog1787100000000().up(queryRunner)
      // Both halves: the entity reads the policy columns the first adds and no
      // longer declares the flag columns the second drops.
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
        // Adds `box.runnerReported` and `box.failureCode`, which the Box entity SELECTs.
        await new AddBoxRunnerReported1796688000000().up(queryRunner)
        await new AddBoxFailureCode1796860800000().up(queryRunner)
        await new AddBoxExtendedOutbound1797426000000().up(queryRunner)
        await queryRunner.commitTransaction()
      } catch (error) {
        await queryRunner.rollbackTransaction()
        throw error
      }
      // Adds the `creationAdmission` columns the Box entity SELECTs; its
      // CONCURRENTLY index build keeps it outside the transaction block above.
      await new AddBoxCreationAdmission1796083200000().up(queryRunner)
    } finally {
      await queryRunner.release()
    }
    // The proxy migration checks both checkpoint data and TypeORM's migration history.
    await dataSource.runMigrations()

    redis = new Redis({
      host: process.env.REDIS_HOST,
      port: Number(process.env.REDIS_PORT || 6379),
      username: process.env.REDIS_USERNAME || undefined,
      password: process.env.REDIS_PASSWORD || undefined,
      keyPrefix: `${databaseName}:`,
      maxRetriesPerRequest: 2,
    })
    periods = dataSource.getRepository(BoxUsagePeriod)
    archives = dataSource.getRepository(BoxUsagePeriodArchive)
    outboxes = dataSource.getRepository(BoxUsageExportOutbox)
  })

  // Setup can throw part-way, so nothing here may assume it ran to completion.
  // The database goes with the run that made it, and nothing sweeps leaked ones
  // by prefix — so the drop sits in a `finally` and every step before it is one
  // whose failure must not reach past it.
  afterAll(async () => {
    try {
      try {
        await redis?.del(...lockKeys)
      } catch {
        /* the keys carry their own expiry */
      }
      // Severed rather than quit: `quit` waits on a round trip that can reject.
      redis?.disconnect()
      if (dataSource?.isInitialized) {
        await dataSource.destroy()
      }
    } finally {
      if (ownsDatabase) {
        const admin = await new DataSource({ ...adminConnection, database: process.env.DB_DATABASE }).initialize()
        try {
          // A failed test can leave a connection attached, and DROP DATABASE
          // refuses while any session is — it would report that instead of the
          // assertion that actually failed.
          await admin.query(`SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1`, [databaseName])
          await admin.query(`DROP DATABASE IF EXISTS "${databaseName}"`)
        } finally {
          await admin.destroy()
        }
      }
    }
  })

  beforeEach(async () => {
    await truncateTables()
    await redis.del(...lockKeys)
  })

  it('archives closed periods and leaves the open one in place', async () => {
    await openPeriod({ startAt: new Date(Date.now() - 2 * DAY_MS), endAt: new Date(Date.now() - DAY_MS) })
    const stillOpen = await openPeriod()

    await serviceForBoxState(BoxState.STARTED).archiveUsagePeriods()

    expect(await periods.find()).toEqual([expect.objectContaining({ id: stillOpen.id })])
    expect(await archives.find()).toEqual([
      expect.objectContaining({ boxId: box.id, organizationId: box.organizationId, cpu: box.cpu }),
    ])
  })

  it('builds concurrency across hot and archived half-open compute periods', async () => {
    const from = new Date('2026-07-01T00:00:00.000Z')
    const to = new Date('2026-07-03T00:00:00.000Z')
    const base = {
      organizationId: box.organizationId,
      region: box.region,
      cpu: box.cpu,
      gpu: box.gpu,
      mem: box.mem,
      disk: box.disk,
    }

    await archives.save([
      archives.create({
        ...base,
        boxId: 'archived-ending-at-sample',
        startAt: new Date('2026-06-30T12:00:00.000Z'),
        endAt: new Date('2026-07-02T00:00:00.000Z'),
      }),
      archives.create({
        ...base,
        boxId: 'archived-starting-at-sample',
        startAt: new Date('2026-07-02T00:00:00.000Z'),
        endAt: to,
      }),
      archives.create({
        ...base,
        organizationId: '7f33c512-a431-4a21-9efc-ff6924f9724c',
        boxId: 'other-organization',
        startAt: from,
        endAt: to,
      }),
    ])
    await periods.save([
      periods.create({
        ...base,
        boxId: 'hot-running',
        startAt: new Date('2026-07-01T12:00:00.000Z'),
        endAt: null,
      }),
      periods.create({
        ...base,
        boxId: 'hot-disk-only',
        startAt: from,
        endAt: null,
        cpu: 0,
        gpu: 0,
        mem: 0,
      }),
    ])

    const result = await new UsageConcurrencyService(dataSource).getSeries(
      box.organizationId,
      from,
      to,
      UsageConcurrencyGranularity.DAY,
      new Date('2026-07-04T00:00:00.000Z'),
    )

    expect(result.current).toBe(1)
    expect(result.points).toEqual([
      { observedAt: from, runningBoxes: 1 },
      { observedAt: new Date('2026-07-02T00:00:00.000Z'), runningBoxes: 2 },
      { observedAt: to, runningBoxes: 1 },
    ])
  })

  it('rolls a day-old period over, carrying the resources of a running box', async () => {
    await insertBox({ state: BoxState.STARTED })
    await openPeriod({ startAt: new Date(Date.now() - DAY_MS - 60_000) })

    await serviceForPersistedBox().closeAndReopenUsagePeriods()

    const [closed, reopened] = await periods.find({ order: { startAt: 'ASC' } })
    expect(closed.endAt).toBeInstanceOf(Date)
    expect(reopened).toEqual(expect.objectContaining({ endAt: null, cpu: 2, gpu: 1, mem: 4, disk: 10 }))
  })

  it('stops charging compute when it rolls over a period whose box is already stopped', async () => {
    // a box that reached STOPPED without passing through STOPPING keeps a
    // full-resource period open; the roll-over must not re-bill its cpu forever
    await insertBox({ state: BoxState.STOPPED })
    await openPeriod({ startAt: new Date(Date.now() - DAY_MS - 60_000) })

    await serviceForPersistedBox().closeAndReopenUsagePeriods()

    const [, reopened] = await periods.find({ order: { startAt: 'ASC' } })
    expect(reopened).toEqual(expect.objectContaining({ endAt: null, cpu: 0, gpu: 0, mem: 0, disk: 10 }))
  })

  it('leaves a period younger than a day alone', async () => {
    const fresh = await openPeriod({ startAt: new Date(Date.now() - 60 * 60 * 1000) })

    await serviceForBoxState(BoxState.STARTED).closeAndReopenUsagePeriods()

    expect(await periods.find()).toEqual([expect.objectContaining({ id: fresh.id, endAt: null })])
  })

  it('leaves warm-pool periods alone, since no organization owns them yet', async () => {
    const warmPool = await openPeriod({
      organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
      startAt: new Date(Date.now() - DAY_MS - 60_000),
    })

    await serviceForBoxState(BoxState.STARTED).closeAndReopenUsagePeriods()

    expect(await periods.find()).toEqual([expect.objectContaining({ id: warmPool.id, endAt: null })])
  })

  it('closes a stray period on a commercially pending box and keeps admitted billing', async () => {
    // A pending Box must never bill, whatever transition reached STARTED
    // before admission committed; the reconcile pass voids the stray period.
    await insertBox({ id: 'usage-pend', state: BoxState.STARTED, creationAdmission: 'pending' })
    await insertBox({ state: BoxState.STARTED })
    await openPeriod({ boxId: 'usage-pend', startAt: new Date(Date.now() - SETTLED_AGO_MS) })

    await settleLedger()

    // The stray period is voided outright — closing would still archive and
    // enqueue it to the export outbox — so it can never bill.
    expect(await periods.count({ where: { boxId: 'usage-pend' } })).toBe(0)
    const open = await periods.find({ where: { endAt: IsNull() } })
    expect(open).toHaveLength(1)
    expect(open[0].boxId).toBe(box.id)
    expect(await outboxes.count()).toBe(0)
  })

  it('voids a stray period on an unadmitted Box at roll-over, before the archive can export it', async () => {
    // The drift pass only sees an unadmitted Box while its stray period is
    // still open; the roll-over closes anything older than a day and reopens
    // only what the Box bills for. Closing the stray would hand it to the
    // archive pass and the export outbox.
    await insertBox({ id: 'usage-void', state: BoxState.STARTED, creationAdmission: 'pending' })
    await openPeriod({ boxId: 'usage-void', startAt: new Date(Date.now() - DAY_MS - 60_000) })

    const service = serviceForPersistedBox(true)
    await service.closeAndReopenUsagePeriods()
    await service.archiveUsagePeriods()

    expect(await periods.count({ where: { boxId: 'usage-void' } })).toBe(0)
    expect(await outboxes.count()).toBe(0)
  })

  it('leaves the export outbox empty when export is on and the drift pass voids an unadmitted period', async () => {
    // Export on changes the archive transaction from delete to archive+enqueue;
    // a voided period never reaches it because its rows are gone, not closed.
    await insertBox({ id: 'void-export', state: BoxState.STARTED, creationAdmission: 'pending' })
    await openPeriod({ boxId: 'void-export', startAt: new Date(Date.now() - SETTLED_AGO_MS) })

    const service = serviceForPersistedBox(true)
    await service.reconcileUsagePeriods()
    await service.archiveUsagePeriods()

    expect(await periods.count({ where: { boxId: 'void-export' } })).toBe(0)
    expect(await outboxes.count()).toBe(0)
  })

  it('bills the STARTED transition of a box admitted while the job completion ran', async () => {
    // Finalize committed ADMITTED after the job completion took its snapshot:
    // the event still says pending, the live row is admitted, and billing must
    // open from the live row instead of skipping until the next transition.
    await insertBox({ id: 'usage-race', state: BoxState.STARTED, creationAdmission: 'admitted' })
    const live = await dataSource.getRepository(Box).findOneByOrFail({ id: 'usage-race' })
    const staleSnapshot = { ...live, creationAdmission: 'pending' } as Box

    await serviceForPersistedBox().handleBoxStateUpdate(
      new BoxStateUpdatedEvent(staleSnapshot, BoxState.CREATING, BoxState.STARTED),
    )

    const open = await periods.find({ where: { boxId: 'usage-race', endAt: IsNull() } })
    expect(open).toHaveLength(1)
    expect(open[0].cpu).toBe(live.cpu)
  })

  it.each([
    ['stopped', BoxState.STOPPED, 'stopped'],
    ['destroyed', BoxState.DESTROYED, 'destroyed'],
  ] as const)(
    'does not reopen billing for a Box that was %s before a delayed STARTED event',
    async (_name, state, desiredState) => {
      // The job completion emitted STARTED with a pending snapshot; finalize then
      // committed ADMITTED and the Box stopped or was destroyed before this
      // handler acquired the lock. The live row no longer runs, and a period
      // opened here would bill compute until the reconcile pass closes it.
      await insertBox({ id: 'usage-moved', state, desiredState })
      const live = await dataSource.getRepository(Box).findOneByOrFail({ id: 'usage-moved' })
      const staleSnapshot = { ...live, creationAdmission: 'pending' } as Box

      await serviceForPersistedBox().handleBoxStateUpdate(
        new BoxStateUpdatedEvent(staleSnapshot, BoxState.CREATING, BoxState.STARTED),
      )

      expect(await periods.count({ where: { boxId: 'usage-moved' } })).toBe(0)
    },
  )

  it('keeps the period the STARTED handler opened when the admitted event lands behind it', async () => {
    // The STARTED handler re-reads the live row and opens billing; the ADMITTED
    // event for the same transition is delivered after it. Its insert yields to
    // the period already open, which is the billing it would have opened.
    await insertBox({ id: 'usage-admit', state: BoxState.STARTED, creationAdmission: 'admitted' })
    const live = await dataSource.getRepository(Box).findOneByOrFail({ id: 'usage-admit' })
    const staleSnapshot = { ...live, creationAdmission: 'pending' } as Box
    const service = serviceForPersistedBox()

    await service.handleBoxStateUpdate(new BoxStateUpdatedEvent(staleSnapshot, BoxState.CREATING, BoxState.STARTED))
    const [openedByStarted] = await periods.find({ where: { boxId: 'usage-admit' } })
    await service.handleBoxAdmitted(new BoxCreatedEvent(live))

    expect(await periods.find({ where: { boxId: 'usage-admit' } })).toEqual([
      expect.objectContaining({ id: openedByStarted.id, endAt: null }),
    ])
  })

  it('opens billing when the admitted event arrives with no period open', async () => {
    await insertBox({ id: 'usage-admit', state: BoxState.STARTED, creationAdmission: 'admitted' })
    const live = await dataSource.getRepository(Box).findOneByOrFail({ id: 'usage-admit' })

    await serviceForPersistedBox().handleBoxAdmitted(new BoxCreatedEvent(live))

    const open = await periods.find({ where: { boxId: 'usage-admit', endAt: IsNull() } })
    expect(open).toHaveLength(1)
    expect(open[0].cpu).toBe(live.cpu)
  })

  it('closes a stray period whose box row was deleted outright', async () => {
    // cleanupDestroyedBoxes runs every second, so a box can vanish between the
    // reconcile candidate scan and the repair re-read. The open period left
    // behind must close (the period exists only because the box was admitted
    // when it opened), never crash the repair pass. Driven directly because
    // the box-side candidate scan cannot see a box that no longer exists.
    await insertBox({ id: 'usage-gone', state: BoxState.STARTED })
    await openPeriod({ boxId: 'usage-gone', startAt: new Date(Date.now() - SETTLED_AGO_MS) })
    await dataSource.query(`DELETE FROM "box" WHERE id = 'usage-gone'`)

    await (serviceForPersistedBox() as any).repairDrift({ box_id: 'usage-gone' })

    const closed = await periods.findOneByOrFail({ boxId: 'usage-gone' })
    expect(closed.endAt).not.toBeNull()
    expect(await outboxes.count()).toBe(0)
  })

  it('does not reopen compute billing for an admitted box whose destroy already started', async () => {
    // A late ADMITTED must not resurrect a period the destroy decided against.
    await insertBox({
      id: 'usage-dying',
      state: BoxState.STARTED,
      creationAdmission: 'admitted',
      desiredState: 'destroyed',
    })
    const dying = await dataSource.getRepository(Box).findOneByOrFail({ id: 'usage-dying' })

    await serviceForPersistedBox().handleBoxAdmitted(new BoxCreatedEvent(dying))

    expect(await periods.count({ where: { boxId: 'usage-dying' } })).toBe(0)
  })

  it('starts the reopened period exactly where the closed one ended, with the same attribution', async () => {
    await insertBox({ state: BoxState.STOPPING })
    await openPeriod({ startAt: new Date(Date.now() - DAY_MS - 60_000) })

    await serviceForPersistedBox().closeAndReopenUsagePeriods()

    const [closed, reopened] = await periods.find({ order: { startAt: 'ASC' } })
    // no gap and no overlap: an inherited startAt would bill the elapsed day twice
    expect(reopened.startAt).toEqual(closed.endAt)
    expect(reopened).toEqual(
      expect.objectContaining({ organizationId: box.organizationId, region: box.region, endAt: null }),
    )
  })

  it('rollover keeps historical attribution and opens from the current Box attribution', async () => {
    const previousOrganizationId = '7f33c512-a431-4a21-9efc-ff6924f9724c'
    const currentOrganizationId = '8746db21-0d5b-4f0d-b26d-5a385ba6ecf2'
    const currentShape = { region: 'eu', cpu: 6, gpu: 2, mem: 12, disk: 80 }
    await insertBox({
      state: BoxState.STARTED,
      organizationId: currentOrganizationId,
      ...currentShape,
    })
    const historical = await openPeriod({
      organizationId: previousOrganizationId,
      region: 'us',
      cpu: 1,
      gpu: 0,
      mem: 2,
      disk: 5,
      startAt: new Date(Date.now() - DAY_MS - 60_000),
    })

    await serviceForPersistedBox().closeAndReopenUsagePeriods()

    const closed = await periods.findOneByOrFail({ id: historical.id })
    const reopened = await periods.findOneByOrFail({ boxId: box.id, endAt: IsNull() })
    expect(closed).toEqual(
      expect.objectContaining({ organizationId: previousOrganizationId, region: 'us', cpu: 1, disk: 5 }),
    )
    expect(reopened).toEqual(
      expect.objectContaining({ organizationId: currentOrganizationId, ...currentShape, endAt: null }),
    )
    expect(reopened.startAt).toEqual(closed.endAt)
  })

  it('rollover waits for a concurrent Box update and uses the committed attribution', async () => {
    const previousOrganizationId = '7f33c512-a431-4a21-9efc-ff6924f9724c'
    const currentOrganizationId = '8746db21-0d5b-4f0d-b26d-5a385ba6ecf2'
    const currentShape = { region: 'eu', cpu: 6, gpu: 2, mem: 12, disk: 80 }
    await insertBox({ state: BoxState.STARTED, organizationId: previousOrganizationId })
    await openPeriod({
      organizationId: previousOrganizationId,
      startAt: new Date(Date.now() - DAY_MS - 60_000),
    })

    const writer = dataSource.createQueryRunner()
    await writer.connect()
    await writer.startTransaction()
    let rollover: Promise<void> | undefined
    try {
      const [{ pid }] = await writer.query(`SELECT pg_backend_pid()::int AS pid`)
      await writer.manager.update(Box, { id: box.id }, { organizationId: currentOrganizationId, ...currentShape })

      rollover = serviceForPersistedBox().closeAndReopenUsagePeriods()
      expect(await isBlockedBy(pid)).toBe(true)

      await writer.commitTransaction()
      await rollover
    } finally {
      if (writer.isTransactionActive) {
        await writer.rollbackTransaction()
      }
      if (rollover) {
        await Promise.allSettled([rollover])
      }
      await writer.release()
    }

    expect(await periods.findOneByOrFail({ boxId: box.id, endAt: IsNull() })).toEqual(
      expect.objectContaining({ organizationId: currentOrganizationId, ...currentShape }),
    )
  }, 10_000)

  it('rollover keeps the old period open when creating the replacement fails', async () => {
    await insertBox({ state: BoxState.STARTED })
    const historical = await openPeriod({ startAt: new Date(Date.now() - DAY_MS - 60_000) })
    const service = serviceForPersistedBox()
    const creationError = new Error('injected usage-period creation failure')
    const createUsagePeriod = jest.spyOn(service as any, 'createUsagePeriod').mockRejectedValueOnce(creationError)

    try {
      await service.closeAndReopenUsagePeriods()
    } finally {
      createUsagePeriod.mockRestore()
    }

    expect(await periods.find()).toEqual([expect.objectContaining({ id: historical.id, endAt: null })])
  })

  it('closes without reopening when the box row no longer exists', async () => {
    await openPeriod({ startAt: new Date(Date.now() - DAY_MS - 60_000) })

    await serviceForPersistedBox().closeAndReopenUsagePeriods()

    // a missing box must not throw inside the transaction — that would roll the
    // close back and leave the period accruing forever
    const remaining = await periods.find()
    expect(remaining).toHaveLength(1)
    expect(remaining[0].endAt).toBeInstanceOf(Date)
  })

  it('does not reopen a period for a box that is already gone', async () => {
    await insertBox({ state: BoxState.DESTROYED })
    await openPeriod({ startAt: new Date(Date.now() - DAY_MS - 60_000) })

    await serviceForPersistedBox().closeAndReopenUsagePeriods()

    const remaining = await periods.find()
    expect(remaining).toHaveLength(1)
    expect(remaining[0].endAt).toBeInstanceOf(Date)
  })

  // The ledger is maintained by in-process events, which are fire-and-forget: a
  // dropped one leaves the open period disagreeing with the box it bills for.
  // These four assert the invariant the control plane owes its tenants — the
  // open period matches the box's current state — after everything it runs to
  // settle the ledger has run. Nothing here reaches for an unwritten method;
  // each drives the shipped roll-over and states what the ledger should hold.
  describe('box state versus the open period', () => {
    it('meters exact MiB without repeated reconciliation drift', async () => {
      await insertBox({ state: BoxState.STARTED, mem: 1 })
      await dataSource.query('UPDATE box SET memory_mib=300 WHERE id=$1', [box.id])
      await settleLedger()
      expect(await openPeriods()).toEqual([expect.objectContaining({ mem: 300 / 1024 })])
      const service = serviceForPersistedBox()
      expect(await (service as any).findDriftCandidates(null, new Date())).toEqual([])
      await service.reconcileUsagePeriods()
      expect(await periods.count()).toBe(1)
      await dataSource.query('UPDATE box SET state=$1 WHERE id=$2', [BoxState.STOPPED, box.id])
      await service.reconcileUsagePeriods()
      expect(await openPeriods()).toEqual([expect.objectContaining({ mem: 0 })])
    })

    it('filters exact MiB and falls back for rows written by the previous version', async () => {
      await insertBox({ state: BoxState.STARTED, mem: 1 })
      const service = Object.create(BoxService.prototype) as BoxService
      Object.assign(service, { boxRepository: dataSource.getRepository(Box) })
      const list = (minMemoryGiB: number, maxMemoryGiB: number) =>
        service.findAll(box.organizationId, 1, 10, { minMemoryGiB, maxMemoryGiB })
      expect((await list(1, 1)).total).toBe(1)
      expect((await list(0.25, 0.5)).total).toBe(0)
      await dataSource.query('UPDATE box SET memory_mib=300 WHERE id=$1', [box.id])
      expect((await list(0.25, 0.5)).total).toBe(1)
      expect((await list(1, 1)).total).toBe(0)
    })

    it('opens a period for a running box that has none', async () => {
      // the STARTED event never reached the handler, so nothing was ever opened
      await insertBox({ state: BoxState.STARTED })

      await settleLedger()

      const open = await openPeriods()
      expect(open).toHaveLength(1)
      expect(open[0]).toEqual(
        expect.objectContaining({
          boxId: box.id,
          organizationId: box.organizationId,
          region: box.region,
          cpu: box.cpu,
          gpu: box.gpu,
          mem: box.mem,
          disk: box.disk,
        }),
      )
    })

    it('restores compute billing for a running box whose period charges no cpu', async () => {
      // the box was started again but the STARTED event was lost, so the period
      // left over from the stop is still open and still charging nothing
      await insertBox({ state: BoxState.STARTED })
      await openPeriod({ cpu: 0, gpu: 0, mem: 0 })

      await settleLedger()

      expect(await periods.findOne({ where: { endAt: IsNull() } })).toEqual(
        expect.objectContaining({ cpu: box.cpu, gpu: box.gpu, mem: box.mem }),
      )
    })

    it('follows a disk resize that landed while the box was stopped', async () => {
      // RESIZING -> STOPPED changed the box's disk; the stopped period's cpu is
      // already 0, so the STOPPED branch's safeguard never fires
      await insertBox({ state: BoxState.STOPPED, disk: 100 })
      await openPeriod({ cpu: 0, gpu: 0, mem: 0, disk: 10 })

      await settleLedger()

      expect(await periods.findOne({ where: { endAt: IsNull() } })).toEqual(expect.objectContaining({ disk: 100 }))
    })

    it('closes the open period of a box that already reached a terminal state', async () => {
      // destroyed an hour ago: the box stopped consuming anything, but the
      // period is younger than the roll-over's one-day cutoff
      await insertBox({ state: BoxState.DESTROYED })
      await openPeriod({ startAt: new Date(Date.now() - 60 * 60 * 1000) })

      await settleLedger()

      expect(await openPeriods()).toHaveLength(0)
    })

    it('reaches boxes assigned to a runner, not just unassigned ones', async () => {
      const runnerId = 'b41f1d0e-9c3a-4f77-8a2d-6e5b3c1d0af2'
      await insertBox({ state: BoxState.STARTED, runnerId })

      await settleLedger([runnerId])

      expect(await openPeriods()).toHaveLength(1)
    })

    it('leaves a box alone until its own event handler has had time to run', async () => {
      // inside the grace window the handler may still be waiting on the per-box
      // lock; opening a period here would race it and collide on the index
      await insertBox({ state: BoxState.STARTED, updatedAtMsAgo: 0 })

      await settleLedger()

      expect(await openPeriods()).toHaveLength(0)
    })

    it('leaves a box mid-transition alone', async () => {
      await insertBox({ state: BoxState.STARTING })

      await settleLedger()

      expect(await openPeriods()).toHaveLength(0)
    })

    it('keeps the period a box already holds while it is mid-transition', async () => {
      // A box on its way up from STOPPED still holds the disk-only period the
      // stop opened. expectedOpenPeriod answers null for STARTING exactly as it
      // does for a terminal box, so the only thing standing between that period
      // and a close is that STARTING is in neither of the two state lists the
      // drift predicate matches on. Adding it to BOX_STATES_WITHOUT_OPEN_PERIOD
      // stops billing disk for every box for the length of its startup.
      await insertBox({ state: BoxState.STARTING })
      const held = await openPeriod({ cpu: 0, gpu: 0, mem: 0 })

      await settleLedger()

      expect(await periods.find()).toEqual([expect.objectContaining({ id: held.id, endAt: null })])
    })

    it('leaves a box alone while a state change is in flight', async () => {
      await insertBox({ state: BoxState.STARTED, pending: true })

      await settleLedger()

      expect(await openPeriods()).toHaveLength(0)
    })

    it('does not touch a period that already agrees with its box', async () => {
      await insertBox({ state: BoxState.STARTED })
      const settled = await openPeriod()

      await settleLedger()
      await settleLedger()

      // a rewrite on every pass would shred the ledger into unbillable slivers
      expect(await periods.find()).toEqual([expect.objectContaining({ id: settled.id, endAt: null })])
    })

    // The reconcile pass filters candidates in SQL while the repair re-derives
    // the shape in TypeScript, so the state -> period rule exists twice. This
    // pins the two together: any state where they disagree is a rule that was
    // changed on one side only.
    it.each(Object.values(BoxState))('agrees with expectedOpenPeriod about %s', async (state) => {
      await insertBox({ state })
      const expected = expectedOpenPeriod({ ...box, state })

      await settleLedger()

      const open = await openPeriods()
      if (expected === null) {
        expect(open).toHaveLength(0)
        return
      }
      expect(open).toHaveLength(1)
      expect(open[0]).toEqual(expect.objectContaining(expected))
    })
  })

  // The roll-over runs on its own schedule and must leave a correct ledger by
  // itself. Driving it alone here matters: with the reconcile pass also running,
  // it would paper over a roll-over that carried the wrong figures forward, and
  // the ledger would still churn out a wrong period every single day.
  describe('the daily roll-over on its own', () => {
    const rollOver = async (state: BoxState, boxOverrides: Partial<typeof box> = {}) => {
      await insertBox({ state, ...boxOverrides })
      await serviceForPersistedBox().closeAndReopenUsagePeriods()
    }

    it('carries the resources the box has now, not the ones the closing period held', async () => {
      await openPeriod({ cpu: 0, gpu: 0, mem: 0, startAt: new Date(Date.now() - DAY_MS - 60_000) })

      await rollOver(BoxState.STARTED)

      expect(await periods.findOne({ where: { endAt: IsNull() } })).toEqual(
        expect.objectContaining({ cpu: box.cpu, gpu: box.gpu, mem: box.mem }),
      )
    })

    it('picks up a disk resize the ledger never heard about', async () => {
      await openPeriod({ cpu: 0, gpu: 0, mem: 0, disk: 10, startAt: new Date(Date.now() - DAY_MS - 60_000) })

      await rollOver(BoxState.STOPPED, { disk: 100 })

      expect(await periods.findOne({ where: { endAt: IsNull() } })).toEqual(expect.objectContaining({ disk: 100 }))
    })

    it('stops charging compute for a stopping box whose period still bills it', async () => {
      // STOPPING bills disk only, exactly like STOPPED — a period that still
      // charges cpu here has to be cut over, not copied forward
      await openPeriod({ startAt: new Date(Date.now() - DAY_MS - 60_000) })

      await rollOver(BoxState.STOPPING)

      expect(await periods.findOne({ where: { endAt: IsNull() } })).toEqual(
        expect.objectContaining({ cpu: 0, gpu: 0, mem: 0, disk: box.disk }),
      )
    })

    it('does not reopen a period for a state this repository never assigns', async () => {
      // ARCHIVING has no writer anywhere in the codebase, so it carries no
      // price and the roll-over must behave exactly as it did before: close the
      // over-long period and leave it closed, rather than invent a charge.
      await openPeriod({ cpu: 0, gpu: 0, mem: 0, startAt: new Date(Date.now() - DAY_MS - 60_000) })

      await rollOver(BoxState.ARCHIVING)

      expect(await openPeriods()).toHaveLength(0)
    })
  })

  it('declares the open-period invariant on the entity as well as in the migration', () => {
    const index = dataSource
      .getMetadata(BoxUsagePeriod)
      .indices.find((candidate) => candidate.name === 'box_usage_periods_one_open_period_per_box_idx')

    expect(index).toMatchObject({ isUnique: true, where: '"endAt" IS NULL' })
    expect(index?.columns.map((column) => column.propertyName)).toEqual(['boxId'])
  })

  it('refuses a second open period for the same box', async () => {
    await openPeriod()

    await expect(openPeriod()).rejects.toThrow(/box_usage_periods_one_open_period_per_box_idx/)
  })

  it.each([0.125, 1.001])('carries %s CPUs from the stored box through the ledger and export', async (cpu) => {
    await insertBox({ state: BoxState.STARTED, cpu })
    const service = serviceForPersistedBox(true)
    await service.reconcileUsagePeriods()
    const [opened] = await openPeriods()
    expect(opened.cpu).toBe(cpu)

    // Age the production-created period so the normal rollover/archive jobs settle it.
    await periods.update(opened.id, { startAt: new Date(Date.now() - 2 * DAY_MS) })
    await service.closeAndReopenUsagePeriods()
    expect((await openPeriods())[0].cpu).toBe(cpu)
    await periods.update(opened.id, { endAt: new Date(Date.now() - DAY_MS) })
    await service.archiveUsagePeriods()

    const [archived] = await archives.find()
    const [exported] = await outboxes.find()
    expect(archived.cpu).toBe(cpu)
    expect(exported.payload.cpu).toBe(String(cpu))
  })

  describe('usage export outbox', () => {
    const closedPeriod = (overrides: Partial<BoxUsagePeriod> = {}) =>
      openPeriod({
        startAt: new Date(Date.now() - 2 * DAY_MS),
        endAt: new Date(Date.now() - DAY_MS),
        ...overrides,
      })

    it('records an export intent for each archived period', async () => {
      await closedPeriod()

      await serviceForBoxState(BoxState.STARTED, true).archiveUsagePeriods()

      const [enqueued] = await outboxes.find()
      expect(enqueued).toEqual(
        expect.objectContaining({
          status: UsageExportStatus.PENDING,
          attempts: 0,
        }),
      )
      expect(enqueued.payload).toEqual(expect.objectContaining({ cpu: '2', gpu: '1', mem: '4', disk: '10' }))
      expect(enqueued.eventKey).toHaveLength(64)
    })

    it('writes no export intent while export is disabled', async () => {
      await closedPeriod()

      await serviceForBoxState(BoxState.STARTED).archiveUsagePeriods()

      expect(await archives.find()).toHaveLength(1)
      expect(await outboxes.find()).toHaveLength(0)
    })

    it('excludes warm-pool periods from export', async () => {
      await closedPeriod({ organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION })

      await serviceForBoxState(BoxState.STARTED, true).archiveUsagePeriods()

      expect(await archives.find()).toHaveLength(1)
      expect(await outboxes.find()).toHaveLength(0)
    })

    // The whole point of sharing the archive transaction: an export intent must
    // never outlive a rolled-back archive, and an archive must never commit
    // without one.
    it('archives nothing when recording the export intent fails', async () => {
      const period = await closedPeriod()
      const failing = new UsageService(
        periods,
        new RedisLockProvider(redis),
        { findOne: async () => ({ id: box.id, state: BoxState.STARTED }) } as any,
        new UsageExportOutboxService(outboxes, {
          get: () => {
            throw new Error('configuration unavailable')
          },
        } as any),
        { find: async () => [] } as any,
      )

      await expect(failing.archiveUsagePeriods()).rejects.toThrow('configuration unavailable')

      expect(await periods.find()).toEqual([expect.objectContaining({ id: period.id })])
      expect(await archives.find()).toHaveLength(0)
      expect(await outboxes.find()).toHaveLength(0)
    })

    // The unique event key is what makes the whole pipeline safe to retry, and
    // it has to be enforced by the shipped DDL rather than by anything in
    // memory.
    it('refuses a second intent for usage it has already recorded', async () => {
      const usagePeriod = await closedPeriod()
      const exporter = outboxService(true)

      await expect(exporter.enqueue(dataSource.manager, [usagePeriod])).resolves.toBe(1)
      await expect(exporter.enqueue(dataSource.manager, [usagePeriod])).resolves.toBe(0)

      expect(await outboxes.find()).toHaveLength(1)
    })

    // Two zero-duration periods for one box hash to the same key, so they reach
    // a single INSERT as duplicate rows. Nothing in the service de-duplicates
    // them any more — this pins that ON CONFLICT DO NOTHING tolerates a repeat
    // inside one statement, which is the behaviour that replaced it.
    it('collapses periods that share an event key inside one insert', async () => {
      const instant = new Date(Date.now() - DAY_MS)
      const first = await openPeriod({ startAt: instant, endAt: instant })
      await periods.delete({ id: first.id })
      const second = await openPeriod({ startAt: instant, endAt: instant })

      await expect(outboxService(true).enqueue(dataSource.manager, [first, second])).resolves.toBe(1)

      expect(await outboxes.find()).toHaveLength(1)
    })

    it('rejects a status the migration does not allow', async () => {
      await expect(
        dataSource.query(
          `INSERT INTO "box_usage_export_outbox" ("eventKey", "payload", "status")
           VALUES ('key-bogus', '{}'::jsonb, 'delivering')`,
        ),
      ).rejects.toThrow(/box_usage_export_outbox_status_ck/)
    })

    // NaN survives a NOT NULL double precision column, so this row is reachable.
    // Were it to throw, it would abort the archive transaction, sort early into
    // every subsequent batch, and wedge archiving permanently.
    it('archives a malformed period as a blocked row instead of wedging', async () => {
      await openPeriod({
        startAt: new Date(Date.now() - 2 * DAY_MS),
        endAt: new Date(Date.now() - DAY_MS),
        cpu: Number.NaN,
      })

      await serviceForBoxState(BoxState.STARTED, true).archiveUsagePeriods()

      expect(await periods.find()).toHaveLength(0)
      expect(await archives.find()).toHaveLength(1)
      const [blocked] = await outboxes.find()
      expect(blocked.status).toBe(UsageExportStatus.BLOCKED)
      expect(blocked.lastError).toMatch(/finite/)
      expect(blocked.payload).toEqual(expect.objectContaining({ cpu: 'NaN' }))
    })

    // The archive cron runs every closed period through one transaction ordered
    // by startAt, so a poison row that threw would be in every batch forever.
    it('keeps archiving the periods behind a malformed one', async () => {
      await openPeriod({
        startAt: new Date(Date.now() - 3 * DAY_MS),
        endAt: new Date(Date.now() - 2 * DAY_MS),
        cpu: Number.NaN,
      })
      await periods.save(
        periods.create({
          boxId: 'box-behind',
          organizationId: box.organizationId,
          region: box.region,
          cpu: box.cpu,
          gpu: box.gpu,
          mem: box.mem,
          disk: box.disk,
          startAt: new Date(Date.now() - 2 * DAY_MS),
          endAt: new Date(Date.now() - DAY_MS),
        }),
      )

      await serviceForBoxState(BoxState.STARTED, true).archiveUsagePeriods()

      expect(await archives.find()).toHaveLength(2)
      const statuses = (await outboxes.find()).map((entry) => entry.status).sort()
      expect(statuses).toEqual([UsageExportStatus.BLOCKED, UsageExportStatus.PENDING])
    })
  })

  describe('usage export delivery', () => {
    let server: Server
    let received: any[]
    let respondWith: { status: number } = { status: 200 }

    const sortedEvents = (events: any[]) =>
      [...events].sort((left, right) => left.eventKey.localeCompare(right.eventKey))

    // TypeORM refuses an empty update criteria, so match every row through the
    // primary key rather than through a status that the test may have moved.
    const allRows = { eventKey: Not(IsNull()) }

    const enqueueRows = async (count: number) => {
      const rows = Array.from({ length: count }, (_, index) => ({
        eventKey: `key-${index}`,
        payload: { eventKey: `key-${index}`, schemaVersion: 1, cpu: '2' },
        status: UsageExportStatus.PENDING,
        availableAt: new Date(Date.now() - 1_000),
      }))
      await outboxes.save(outboxes.create(rows))
    }

    const publisher = (overrides: Record<string, unknown> = {}) => {
      const settings: Record<string, unknown> = {
        'usageExport.enabled': true,
        'usageExport.url': `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
        'usageExport.token': 'tok-2',
        'usageExport.batchSize': 100,
        'usageExport.timeoutMs': 5_000,
        'usageExport.maxAttempts': 10,
        ...overrides,
      }
      return new UsageExportPublisherService(outboxes, outboxService(true), new RedisLockProvider(redis), {
        get: (key: string) => settings[key],
      } as any)
    }

    beforeAll(async () => {
      server = createServer((request, response) => {
        const chunks: Buffer[] = []
        request.on('data', (chunk) => chunks.push(chunk))
        request.on('end', () => {
          received.push({
            url: request.url,
            authorization: request.headers.authorization,
            body: JSON.parse(Buffer.concat(chunks).toString()),
          })
          response.writeHead(respondWith.status, { 'content-type': 'application/json' })
          response.end(JSON.stringify({ accepted: 0, duplicates: 0 }))
        })
      })
      await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    })

    afterAll(async () => {
      await new Promise<void>((resolve) => server.close(() => resolve()))
    })

    beforeEach(() => {
      received = []
      respondWith = { status: 200 }
    })

    it('delivers pending rows to the configured endpoint and retires them', async () => {
      await enqueueRows(2)

      await publisher().publishPendingExports()

      expect(received).toHaveLength(1)
      expect(received[0].url).toBe('/internal/usage-events')
      expect(received[0].authorization).toBe('Bearer tok-2')
      // Order within a batch carries no meaning — the receiving side keys off
      // eventKey — so asserting it would only pin an incidental sort.
      expect(sortedEvents(received[0].body.events)).toEqual([
        { eventKey: 'key-0', schemaVersion: 1, cpu: '2' },
        { eventKey: 'key-1', schemaVersion: 1, cpu: '2' },
      ])

      const stored = await outboxes.find()
      expect(stored.every((entry) => entry.status === UsageExportStatus.DELIVERED)).toBe(true)
      expect(stored.every((entry) => entry.deliveredAt instanceof Date)).toBe(true)
    })

    // At-least-once delivery is the contract, so a replay has to be both
    // possible and identical — the receiving side deduplicates on these keys.
    it('resends the very same event keys when a batch is replayed', async () => {
      await enqueueRows(2)
      await publisher().publishPendingExports()

      await outboxes.update(allRows, {
        status: UsageExportStatus.PENDING,
        availableAt: new Date(Date.now() - 1_000),
      })
      await publisher().publishPendingExports()

      expect(received).toHaveLength(2)
      expect(sortedEvents(received[1].body.events)).toEqual(sortedEvents(received[0].body.events))
    })

    // The visibility window is what replaces a lease. A claimed batch must be
    // invisible while in flight, and must come back on its own afterwards —
    // that is what keeps a crashed publisher from stranding usage forever.
    it('hides a claimed batch for the visibility window and releases it after', async () => {
      await enqueueRows(1)
      respondWith = { status: 503 }

      await publisher().publishPendingExports()
      expect(received).toHaveLength(1)

      await publisher().publishPendingExports()
      expect(received).toHaveLength(1)

      await outboxes.update(allRows, { availableAt: new Date(Date.now() - 1_000) })
      respondWith = { status: 200 }
      await publisher().publishPendingExports()

      expect(received).toHaveLength(2)
      expect((await outboxes.find())[0].status).toBe(UsageExportStatus.DELIVERED)
    })

    // Claims are exercised directly rather than through publishPendingExports:
    // that takes a Redis lock first, so three concurrent publishers would
    // serialise and exactly one would ever claim, leaving this property untested.
    it('never hands one row to two concurrent claimers', async () => {
      await enqueueRows(20)

      const batches = await Promise.all([
        publisher({ 'usageExport.batchSize': 8 }).claimBatch(),
        publisher({ 'usageExport.batchSize': 8 }).claimBatch(),
        publisher({ 'usageExport.batchSize': 8 }).claimBatch(),
      ])

      const claimed = batches.flat().map((entry) => entry.eventKey)
      expect(claimed.length).toBeGreaterThan(8)
      expect(new Set(claimed).size).toBe(claimed.length)
    })

    // A claim that did not move the row out of the selection window would let
    // the next claimer take it straight back. Sequential on purpose: this pins
    // the visibility bump itself, which the race above cannot isolate.
    it('leaves nothing claimable that an earlier claimer already took', async () => {
      await enqueueRows(5)

      const first = await publisher({ 'usageExport.batchSize': 5 }).claimBatch()
      const second = await publisher({ 'usageExport.batchSize': 5 }).claimBatch()

      expect(first).toHaveLength(5)
      expect(second).toHaveLength(0)
    })

    it('keeps history only for the retention window', async () => {
      await enqueueRows(2)
      await publisher().publishPendingExports()
      await outboxes.update({ eventKey: 'key-0' }, { deliveredAt: new Date(Date.now() - 40 * DAY_MS) })

      await publisher().publishPendingExports()

      expect((await outboxes.find()).map((entry) => entry.eventKey)).toEqual(['key-1'])
    })

    it('never prunes a row that has not been delivered', async () => {
      await enqueueRows(1)
      // Old enough to be swept on age alone, and parked beyond the claim window
      // so the cycle reaches the sweep instead of delivering it. Without both,
      // the row is claimed and the assertion holds for any implementation.
      await outboxes.update(allRows, {
        deliveredAt: new Date(Date.now() - 90 * DAY_MS),
        availableAt: new Date(Date.now() + DAY_MS),
      })

      await publisher().publishPendingExports()

      expect(received).toHaveLength(0)
      expect(await outboxes.find()).toEqual([expect.objectContaining({ status: UsageExportStatus.PENDING })])
    })

    // recordFailure charges the blocked path through a raw SQL fragment that no
    // other test compiles against a database.
    it('blocks a rejected row and charges it one attempt', async () => {
      await enqueueRows(1)
      respondWith = { status: 400 }

      await publisher().publishPendingExports()

      expect(await outboxes.find()).toEqual([
        expect.objectContaining({ status: UsageExportStatus.BLOCKED, attempts: 1 }),
      ])
    })
  })
})
