/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { RunnerContext } from '../../common/interfaces/runner-context.interface'
import { JobController } from '../controllers/job.controller'
import { createProxySchema, seedProxyJob, readProxyOwner } from '../tests/proxy-schema'
import { BOX_CREATE_TIMEOUT_ERROR_REASON, BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { randomUUID } from 'node:crypto'
import { DataSource, Repository } from 'typeorm'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { Box } from '../entities/box.entity'
import { Volume } from '../entities/volume.entity'
import { VolumeState } from '../enums/volume-state.enum'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { BoxMigration } from '../entities/box-migration.entity'
import { Runner } from '../entities/runner.entity'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { BoxEvents } from '../constants/box-events.constants'
import { BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import { RunnerState } from '../enums/runner-state.enum'
import { JobStatus } from '../enums/job-status.enum'
import { BoxMigrationJobReceiver } from '../services/box-migration-job-receiver.service'
import { BoxRepository } from '../repositories/box.repository'
import { BoxMigrationService } from '../services/box-migration.service'
import { BoxService } from '../services/box.service'
import { UsageService } from '../../usage/services/usage.service'
import { BoxUsagePeriod } from '../../usage/entities/box-usage-period.entity'
import { BoxUsagePeriodArchive } from '../../usage/entities/box-usage-period-archive.entity'
import { expectedOpenPeriod } from '../../usage/services/expected-usage-period'
import { RunnerService } from '../services/runner.service'
import { JobService } from '../services/job.service'
import { SecretCredentialService } from '../services/secret-credential.service'
import { AddSecretCredential1794873600000 } from '../../migrations/pre-deploy/1794873600000-add-secret-credential-migration'
import { JobStateHandlerService } from '../services/job-state-handler.service'
import { Job } from '../entities/job.entity'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxMigrationState } from '../enums/box-migration-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { JobType } from '../enums/job-type.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { expireMigrationProbes } from '../utils/runner-migration'
import { BoxMigrationManager } from './box-migration.manager'
import { BoxManager } from './box.manager'
import { DONT_SYNC_AGAIN } from './box-actions/box.action'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schemaName = `box_migrate_pool_${process.pid}_${randomUUID().replaceAll('-', '')}`
const drainingRunnerId = '00000000-0000-4000-8000-00000000000a'
const targetRunnerId = '00000000-0000-4000-8000-00000000000b'
const organizationId = '00000000-0000-4000-8000-0000000000ff'
const SUBMIT_BUDGET_MS = 10_000

/**
 * The import leg of a migration used to resolve its target runner *inside* the
 * transaction that already holds a pool connection, so submitting needed two
 * connections at once. With one connection in the pool that is unsatisfiable by
 * construction — the same shape that deadlocked the production pool once ten
 * imports were pending at the same time (pool max defaults to 10).
 *
 * A single connection is the whole point of this suite: it turns "needs a second
 * connection" from a load-dependent race into a deterministic hang.
 */
describeIfDatabase('BoxMigrationManager import submission (integration, single-connection pool)', () => {
  let dataSource: DataSource
  let boxes: Repository<Box>
  let migrations: Repository<BoxMigration>
  let jobs: Repository<Job>
  let ownsSchema = false
  let observer: DataSource
  const notifications: boolean[] = []

  beforeAll(async () => {
    dataSource = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema: schemaName,
      entities: [
        Box,
        Volume,
        BoxLastActivity,
        BoxMigration,
        Job,
        Runner,
        BoxCheckpointState,
        BoxUsagePeriod,
        BoxUsagePeriodArchive,
      ],
      namingStrategy: new CustomNamingStrategy(),
      entitySkipConstructor: true,
      synchronize: false,
      // max: 1 is the reproducer. connectionTimeoutMillis mirrors production's
      // default (0 = wait forever) so the failure is the real one — a hang —
      // rather than an acquire error this test invented.
      extra: {
        max: 1,
        connectionTimeoutMillis: 0,
        options: `-c search_path=${schemaName},public`,
      },
    }).initialize()

    await dataSource.query(`CREATE SCHEMA "${schemaName}"`)
    ownsSchema = true
    await dataSource.synchronize()
    await dataSource.query('CREATE TABLE agent_terminal (box_id varchar PRIMARY KEY)')
    await createProxySchema(dataSource)
    const runner = dataSource.createQueryRunner()
    try {
      await new AddSecretCredential1794873600000().up(runner)
    } finally {
      await runner.release()
    }
    boxes = dataSource.getRepository(Box)
    migrations = dataSource.getRepository(BoxMigration)
    jobs = dataSource.getRepository(Job)
    observer = await new DataSource(dataSource.options).initialize()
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
      await observer?.destroy()
      await dataSource.destroy()
    }
  })

  beforeEach(async () => {
    notifications.length = 0
    await dataSource.getRepository(Runner).createQueryBuilder().delete().execute()
    for (const id of [drainingRunnerId, targetRunnerId]) {
      const runner = new Runner({
        region: 'us',
        name: id,
        apiKey: id,
        apiVersion: '2',
        cpu: 8,
        memoryGiB: 32,
        diskGiB: 100,
      })
      Object.assign(runner, {
        id,
        draining: id === drainingRunnerId,
        state: RunnerState.READY,
        capabilities: ['checkpoint-migration-v2', 'volume-mount-options', 'filestore'],
      })
      await dataSource.getRepository(Runner).insert(runner)
    }
    await dataSource.getRepository(Job).createQueryBuilder().delete().execute()
    await dataSource.query(`DELETE FROM "${schemaName}"."box_migration"`)
    await dataSource.query(`DELETE FROM "${schemaName}"."box_last_activity"`)
    await dataSource.query(`DELETE FROM "${schemaName}"."box"`)
  })

  function repository(emit = jest.fn()) {
    return new BoxRepository(dataSource, { emit } as any, { invalidateAndWait: jest.fn() } as any)
  }

  async function running(name = 'drain-test') {
    const box = new Box('us', name)
    Object.assign(box, { organizationId, osUser: 'boxlite', runnerId: drainingRunnerId, state: BoxState.STARTED })
    await boxes.insert(box)
    return boxes.findOneByOrFail({ id: box.id })
  }

  it.each(['receipt', 'exit'])('commits a normal stop from %s in one write without a Runner lock', async (path) => {
    const box = await running()
    await dataSource.getRepository(Runner).update(drainingRunnerId, { draining: false })
    if (path === 'receipt') {
      await boxes.update(box.id, { state: BoxState.STOPPING, desiredState: BoxDesiredState.STOPPED, pending: true })
    }
    const snapshot = await boxes.findOneByOrFail({ id: box.id })
    const repo = repository()
    const service = Object.assign(Object.create(BoxService.prototype), { boxRepository: repo }) as BoxService
    const queries = jest.spyOn(dataSource.logger, 'logQuery')
    try {
      if (path === 'receipt') {
        await repo.update(box.id, { entity: snapshot, updateData: { state: BoxState.STOPPED } })
      } else {
        await service.updateState(box.id, BoxState.STOPPED, false, undefined, undefined, snapshot)
      }
      expect(queries.mock.calls.map(([sql]) => sql)).toEqual([expect.stringContaining('box_last_activity')])
      expect(queries.mock.calls[0][0]).not.toMatch(/FOR SHARE|FOR UPDATE/i)
    } finally {
      queries.mockRestore()
    }
    const stopped = await boxes.findOneByOrFail({ id: box.id })
    expect(stopped).toMatchObject({ state: BoxState.STOPPED, pending: false })
    expect(await dataSource.getRepository(BoxLastActivity).findOneByOrFail({ boxId: box.id })).toMatchObject({
      lastActivityAt: stopped.updatedAt,
    })
    expect(await migrations.count()).toBe(0)
  })

  it('rejects a stop receipt that still names the old owner', async () => {
    const box = await running()
    await boxes.update(box.id, { state: BoxState.STOPPING, desiredState: BoxDesiredState.STOPPED, pending: true })
    const snapshot = await boxes.findOneByOrFail({ id: box.id })
    await boxes.update(box.id, { runnerId: targetRunnerId })
    await expect(
      repository().update(box.id, { entity: snapshot, updateData: { state: BoxState.STOPPED } }),
    ).rejects.toMatchObject({ status: 409 })
    expect((await boxes.findOneByOrFail({ id: box.id })).state).toBe(BoxState.STOPPING)
    expect(await migrations.count()).toBe(0)
  })

  it('opens migration with stop completion, before the sweep or another start', async () => {
    const box = await running()
    await boxes.update(box.id, { state: BoxState.STOPPING, desiredState: BoxDesiredState.STOPPED, pending: true })
    const emit = jest.fn()
    const stopped = await repository(emit).update(box.id, { updateData: { state: BoxState.STOPPED } })
    expect(emit).toHaveBeenCalledWith(BoxEvents.MIGRATION_OPENED, box.id)
    expect(await migrations.findOneBy({ boxId: box.id })).toMatchObject({
      sourceRunnerId: drainingRunnerId,
      state: BoxMigrationState.PENDING_EXPORT,
      updatedAt: stopped.updatedAt,
    })
    expect(await repository().markParkedBoxesForExport([drainingRunnerId])).toBe(0)
  })

  it.each(['manual', 'proxy'])('lets a %s start supersede a queued drain without a migration lookup', async (mode) => {
    const box = await parked()
    const repo = repository()
    const start = startReconciler()
    const queries = jest.spyOn(dataSource.logger, 'logQuery')
    try {
      const intent =
        mode === 'manual'
          ? await repo.updateWhere(box.id, {
              updateData: { pending: true, desiredState: BoxDesiredState.STARTED },
              whereCondition: { state: BoxState.STOPPED, pending: false },
            })
          : await repo.conditionalStartForProxy(box.id, organizationId)
      expect(intent).toMatchObject({ runnerId: drainingRunnerId, pending: true, desiredState: BoxDesiredState.STARTED })
      await start.sync(box.id)
      expect(start.run).toHaveBeenCalledTimes(1)
      expect(queries.mock.calls.map(([sql]) => sql).join('\n')).not.toMatch(/\b(?:box_migration|runner)\b/i)
    } finally {
      queries.mockRestore()
    }
    await makeManager().submitMigrationJobs()
    expect(await jobs.countBy({ type: JobType.EXPORT_BOX })).toBe(0)
    expect(await migrations.findOneBy({ boxId: box.id })).toBeNull()
  })

  it('opens migration for a spontaneous exit only while draining', async () => {
    const box = await running()
    const exit = () =>
      repository().updateWhere(box.id, {
        updateData: { state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED },
        whereCondition: { state: BoxState.STARTED, pending: false },
      })
    await dataSource.getRepository(Runner).update(drainingRunnerId, { draining: false })
    await exit()
    expect(await migrations.count()).toBe(0)
    await boxes.update(box.id, { state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED })
    await dataSource.getRepository(Runner).update(drainingRunnerId, { draining: true })
    await exit()
    expect(await migrations.count()).toBe(1)
  })

  /** A parked box with a migration already waiting to be imported. */
  async function parked(name = 'pool-import', options: Partial<Box> = {}): Promise<Box> {
    const box = new Box('us', name)
    box.organizationId = organizationId
    box.osUser = 'boxlite'
    box.runnerId = drainingRunnerId
    box.state = BoxState.STOPPED
    box.desiredState = BoxDesiredState.STOPPED
    box.pending = false
    Object.assign(box, options)
    await boxes.insert(box)

    const repo = new BoxRepository(dataSource, {} as any, {} as any)
    await repo.markParkedBoxesForExport([drainingRunnerId])
    return boxes.findOneByOrFail({ id: box.id })
  }

  /**
   * The manager with real Postgres and stubs that keep the connection behaviour
   * honest: the scheduler stub queries through the same DataSource (as
   * `RunnerService.getRandomAvailableRunner` does), and the real JobService writes
   * through that transaction. An independent observer checks notification visibility.
   */
  function makeManager(settings: Record<string, unknown> = {}, db = dataSource): BoxMigrationManager {
    const runnerService = {
      findAvailableRunners: async () =>
        db.getRepository(Runner).find({ where: { draining: false }, order: { id: 'ASC' } }),
    } as any
    const jobService = makeJobService()
    const configService = {
      get: (key: string) => {
        if (key === 'checkpoint.archivePrefix') return 'gs://test-bucket/checkpoints/'
        if (key === 'maxConcurrentMigrationsPerRunner') return settings[key] ?? 2
        return settings[key]
      },
    } as any
    const receiver = new BoxMigrationJobReceiver(db, { invalidateAndWait: jest.fn() } as any)
    return new BoxMigrationManager(db, runnerService, jobService, receiver, configService, {
      resolve: async () => ({ server: '10.0.0.7', export: '/vol1' }),
    } as any)
  }

  function makeJobService() {
    return new JobService(
      jobs,
      { find: async () => [] } as any,
      {
        del: jest.fn(),
        lpush: async (_queue: string, id: string) => {
          const [row] = await observer.query('SELECT EXISTS (SELECT 1 FROM job WHERE id=$1) AS visible', [id])
          notifications.push(row.visible)
        },
      } as any,
      {} as any,
    )
  }

  function drainService(prefix = 'gs://test-bucket/checkpoints/') {
    const configService = {
      get: (key: string) =>
        key === 'checkpoint.archivePrefix' ? prefix : key === 'volume.storageBackend' ? 'gcs' : undefined,
      getOrThrow: () => 0,
    }
    const runnerRepository = dataSource.getRepository(Runner)
    const runnerService = Object.assign(Object.create(RunnerService.prototype), {
      configService,
      dataSource,
      runnerRepository,
      findOneOrFail: (id: string) => runnerRepository.findOneByOrFail({ id }),
      findAvailableRunners: () => runnerRepository.find({ where: { draining: false } }),
    })
    return Object.assign(Object.create(BoxMigrationService.prototype), {
      logger: {
        log: jest.fn(),
        error: (msg: string, err: Error) => {
          throw err
        },
      },
      redisLockProvider: { lock: async () => true, unlock: jest.fn() },
      runnerRepository,
      boxRepository: repository(),
      jobService: makeJobService(),
      runnerService,
      configService,
    })
  }

  async function recordRun(box: Box, hours: number, gapMs = 0) {
    const start = new Date(Date.now() - hours * 3600000)
    const split = new Date(Date.now() - 24 * 3600000)
    const usage = {
      boxId: box.id,
      organizationId,
      region: box.region,
      cpu: box.cpu,
      gpu: 0,
      mem: box.mem,
      disk: box.disk,
    }
    await dataSource.getRepository(BoxUsagePeriodArchive).insert({ ...usage, startAt: start, endAt: split })
    await dataSource
      .getRepository(BoxUsagePeriod)
      .insert({ ...usage, startAt: new Date(split.getTime() + gapMs), endAt: null })
  }

  it.each([
    [71, 0],
    [96, 1],
  ])('skips %i hours with a %i ms break', async (hours, gap) => {
    const box = await running()
    await recordRun(box, hours, gap)
    await drainService().markBoxesOnDrainingRunners()
    expect(await jobs.count()).toBe(0)
  })

  it('isolates an inverted compute period without bridging a gap or losing other Boxes', async () => {
    const broken = await running()
    await recordRun(broken, 95, 1)
    const periods = dataSource.getRepository(BoxUsagePeriodArchive)
    const row = await periods.findOneByOrFail({ boxId: broken.id })
    await periods.insert({ ...row, id: randomUUID(), startAt: new Date(row.endAt.getTime() + 1) })
    await boxes.update(broken.id, { name: 'interrupted' })
    const valid = await running()
    await recordRun(valid, 95)
    await drainService().markBoxesOnDrainingRunners()
    expect((await jobs.find()).map((job) => job.resourceId)).toEqual([valid.id])
    await confirmImage(valid)
    await drainService().markBoxesOnDrainingRunners()
    const stop = await jobs.findOneByOrFail({ type: JobType.STOP_BOX })
    expect(stop.resourceId).toBe(valid.id)
    expect(await boxes.findOneByOrFail({ id: broken.id })).toMatchObject({ state: BoxState.STARTED, pending: false })
  })

  it('keeps an unpinnable source running and exposes the failed preflight, without repeatedly stopping it', async () => {
    const box = await running()
    await recordRun(box, 90)
    const service = drainService()
    await service.markBoxesOnDrainingRunners()
    expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      pending: false,
    })
    const job = await jobs.findOneByOrFail({ type: JobType.EXPORT_BOX, resourceId: box.id })
    expect(job.getPayload()).toMatchObject({ checkImageAt: box.updatedAt.toISOString() })
    await jobs.update(job.id, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify({ pinnedImage: '' }),
    })
    expect((await service.runnerService.drainStatus(drainingRunnerId)).boxes[0].reason).toMatch(/image digest/i)
    await service.markBoxesOnDrainingRunners()
    expect(await jobs.count()).toBe(1)
    expect(await migrations.count()).toBe(0)
    expect((await boxes.findOneByOrFail({ id: box.id })).state).toBe(BoxState.STARTED)
  })

  it('rechecks a changed source before accepting a successful image check', async () => {
    const box = await running()
    await recordRun(box, 90)
    const service = drainService()
    await service.markBoxesOnDrainingRunners()
    expect(await jobs.countBy({ type: JobType.STOP_BOX })).toBe(0)
    const old = await confirmImage(box, 'none')
    await boxes.update(box.id, { labels: { updated: 'yes' } })
    const changed = await boxes.findOneByOrFail({ id: box.id })
    await service.markBoxesOnDrainingRunners()
    expect(await jobs.countBy({ type: JobType.STOP_BOX })).toBe(0)
    const next = await jobs.findOneByOrFail({ type: JobType.EXPORT_BOX, status: JobStatus.PENDING })
    expect(next.id).not.toBe(old.id)
    expect(next.getPayload()?.checkImageAt).toBe(changed.updatedAt.toISOString())
    expect(await jobs.findOneBy({ id: old.id })).toBeNull()
  })

  it('never migrates unassigned stock on stop or in the parked sweep', async () => {
    const box = await running()
    await boxes.update(box.id, {
      organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
      state: BoxState.STOPPING,
      desiredState: BoxDesiredState.STOPPED,
      pending: true,
    })
    const repo = repository()
    await repo.update(box.id, { updateData: { state: BoxState.STOPPED } })
    await repo.markParkedBoxesForExport([drainingRunnerId])
    expect(await migrations.count()).toBe(0)
  })

  it('never forces a 72 hour migration stop for unassigned stock', async () => {
    const box = await running()
    await recordRun(box, 90)
    await boxes.update(box.id, { organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION })
    for (const table of [BoxUsagePeriod, BoxUsagePeriodArchive]) {
      await dataSource
        .getRepository(table)
        .update({ boxId: box.id }, { organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION })
    }
    const status = await drainService().runnerService.drainStatus(drainingRunnerId)
    expect(status.boxes[0].reason).toMatch(/warm pool cleanup/i)
    await drainService().markBoxesOnDrainingRunners()
    expect(await jobs.count()).toBe(0)
  })

  async function confirmImage(box: Box, agentMounts: string | null = 'none', requiresImage = false) {
    const check = await jobs.findOneByOrFail({ type: JobType.EXPORT_BOX, resourceId: box.id })
    expect(check.getPayload()?.checkImageAt).toBeTruthy()
    await jobs.update(check.id, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify({
        pinnedImage: 'alpine@sha256:' + 'b'.repeat(64),
        agentMounts,
        requiresImage,
        sourceNativeId: 'running-disk',
      }),
    })
    return check
  }

  it.each(['unsupported', null])('keeps the source running with mount classification %s', async (mounts) => {
    const box = await running()
    await recordRun(box, 72)
    const service = drainService()
    await service.markBoxesOnDrainingRunners()
    await confirmImage(box, mounts)
    await service.markBoxesOnDrainingRunners()
    expect((await boxes.findOneByOrFail({ id: box.id })).state).toBe(BoxState.STARTED)
    expect(await jobs.countBy({ type: JobType.STOP_BOX })).toBe(0)
    if (mounts) {
      expect(await jobs.count()).toBe(1)
      expect((await service.runnerService.drainStatus(drainingRunnerId)).boxes[0].reason).toMatch(/mount/i)
    }
  })

  it('tries another candidate when a pending probe belongs to a runner that left the pool', async () => {
    const box = await running()
    await recordRun(box, 72)
    const service = drainService()
    const scan = () => service.markBoxesOnDrainingRunners()
    await scan()
    await confirmImage(box, 'required')
    await scan()
    const pending = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    const runners = dataSource.getRepository(Runner)
    const target = await runners.findOneByOrFail({ id: pending.runnerId })
    const alternative = randomUUID()
    await runners.insert({ ...target, id: alternative, name: alternative, apiKey: alternative })
    await runners.update(target.id, { draining: true })
    service.runnerService.findAvailableRunners = async () => [await runners.findOneByOrFail({ id: alternative })]
    await scan()
    const next = await jobs.findOneBy({ type: JobType.IMPORT_BOX, runnerId: alternative })
    expect(next?.getPayload()).toEqual(pending.getPayload())
    expect(await jobs.countBy({ type: JobType.STOP_BOX })).toBe(0)
  })

  it('tries another candidate after a negative probe even if the next scan runs late', async () => {
    const box = await running()
    await recordRun(box, 72)
    const service = drainService()
    const scan = () => service.markBoxesOnDrainingRunners()
    await scan()
    await confirmImage(box, 'required')
    await scan()
    expect(await jobs.countBy({ type: JobType.STOP_BOX })).toBe(0)
    const probe = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX })
    await jobs.update(probe.id, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(Date.now() - 75_000),
      resultMetadata: JSON.stringify({ agentsReady: false }),
    })
    const alternative = randomUUID()
    const runners = dataSource.getRepository(Runner)
    const target = await runners.findOneByOrFail({ id: targetRunnerId })
    await runners.insert({ ...target, id: alternative, name: alternative, apiKey: alternative })
    service.runnerService.findAvailableRunners = async () => [
      target,
      await runners.findOneByOrFail({ id: alternative }),
    ]
    await scan()
    const next = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    expect(next.runnerId).toBe(alternative)
    await jobs.update(next.id, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify({ agentsReady: true }),
    })
    await runners.update(alternative, { draining: true })
    service.runnerService.findAvailableRunners = async () => [target]
    await scan()
    expect(await jobs.countBy({ type: JobType.STOP_BOX })).toBe(0)
  })

  it('requires a recent target probe for the exact source check before forcing stop', async () => {
    const box = await running()
    await recordRun(box, 72)
    const service = drainService()
    const scan = () => service.markBoxesOnDrainingRunners()
    await scan()
    const source = await confirmImage(box, 'required')
    await scan()
    expect(await jobs.countBy({ type: JobType.STOP_BOX })).toBe(0)
    const probe = () => jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    const first = await probe()
    expect(first.runnerId).toBe(targetRunnerId)
    expect(first.getPayload()).toEqual({ checkAgentsFor: source.id, requiresAgents: true })
    await scan()
    expect(await jobs.count()).toBe(2)
    const complete = (job: Job, ready: boolean, completedAt = new Date()) =>
      jobs.update(job.id, {
        status: JobStatus.COMPLETED,
        completedAt,
        resultMetadata: JSON.stringify({ agentsReady: ready }),
      })
    await complete(first, false)
    await scan()
    expect((await service.runnerService.drainStatus(drainingRunnerId)).boxes[0].reason).toMatch(/agent/i)
    expect(await jobs.countBy({ type: JobType.STOP_BOX })).toBe(0)
    await complete(first, true, new Date(Date.now() - 240_000))
    await scan()
    const second = await probe()
    await complete(second, true)
    await jobs.update(second.id, { payload: JSON.stringify({ checkAgentsFor: randomUUID() }) })
    await scan()
    expect(await jobs.countBy({ type: JobType.STOP_BOX })).toBe(0)
    await complete(await probe(), true)
    await scan()
    expect(await jobs.countBy({ type: JobType.STOP_BOX, runnerId: drainingRunnerId })).toBe(1)
  })

  it('stops once at 72 hours across usage rollovers even after a label update', async () => {
    const box = await running()
    await recordRun(box, 72)
    const service = drainService()
    await boxes.update(box.id, { labels: { reviewed: 'yes' } })
    await service.markBoxesOnDrainingRunners()
    expect(await jobs.count()).toBe(1)
    await service.markBoxesOnDrainingRunners()
    expect(await jobs.count()).toBe(1)
    await confirmImage(box)
    await service.markBoxesOnDrainingRunners()
    await service.markBoxesOnDrainingRunners()
    expect(await jobs.countBy({ type: JobType.STOP_BOX })).toBe(1)
    const job = await jobs.findOneByOrFail({ type: JobType.STOP_BOX, resourceId: box.id })
    expect(job.getPayload()).toMatchObject({
      force: true,
      source: { sourceNativeId: 'running-disk', pinnedImage: 'alpine@sha256:' + 'b'.repeat(64) },
    })
    expect(notifications).toEqual([true, true])
    const stopping = await boxes.findOneByOrFail({ id: box.id })
    expect(stopping).toMatchObject({ state: BoxState.STOPPING, desiredState: BoxDesiredState.STOPPED, pending: true })
    const manager = makeManager()
    const deliveries: Promise<void>[] = []
    const emit = jest.fn((event, id) => {
      if (event === BoxEvents.MIGRATION_OPENED) deliveries.push(manager.submitStoppedBox(id))
    })
    const unlock = jest.fn().mockResolvedValue(undefined)
    const handler = new JobStateHandlerService(repository(emit), { unlock } as any, {} as any, {} as any, {} as any)
    job.status = JobStatus.COMPLETED
    await handler.handleJobCompletion(job)
    expect(unlock).not.toHaveBeenCalled()
    await Promise.all(deliveries)
    const exports = () => jobs.countBy({ type: JobType.EXPORT_BOX, status: JobStatus.PENDING })
    expect(await exports()).toBe(1)
    await manager.submitMigrationJobs()
    expect(await exports()).toBe(1)
  })

  it.each(['skipped', 'repeated stopping', 'delayed stopping', 'rollover first', 'archived', 'superseded', 'stopped'])(
    'accounts for a drain stop when %s',
    async (outcome) => {
      const box = await running()
      await recordRun(box, 90)
      const service = drainService()
      const events: BoxStateUpdatedEvent[] = []
      const repo = repository(
        jest.fn((name, event) => {
          if (name === BoxEvents.STATE_UPDATED) events.push(event)
        }),
      )
      service.boxRepository = repo
      const periods = dataSource.getRepository(BoxUsagePeriod)
      const lease = async () => ({ signal: new AbortController().signal, release: async () => {} })
      const usage = new UsageService(
        periods,
        { waitForLease: lease, acquireLease: lease } as any,
        repo,
        { enqueue: jest.fn() } as any,
        dataSource.getRepository(Runner),
      )
      const ledger = () => periods.find({ where: { boxId: box.id }, order: { startAt: 'ASC' } })
      await service.markBoxesOnDrainingRunners()
      await confirmImage(box)
      await service.markBoxesOnDrainingRunners()
      const stop = await jobs.findOneByOrFail({ type: JobType.STOP_BOX })
      const [stopping] = events
      expect(stopping.newState).toBe(BoxState.STOPPING)
      if (outcome === 'rollover first') await usage.closeAndReopenUsagePeriods()
      if (outcome !== 'delayed stopping') {
        await usage.handleBoxStateUpdate(stopping)
        if (outcome === 'repeated stopping') {
          await usage.handleBoxStateUpdate(stopping)
          expect(await ledger()).toHaveLength(2)
        }
        expect((await ledger()).at(-1)).toMatchObject({ cpu: 0, endAt: null })
      }
      stop.status = outcome === 'stopped' ? JobStatus.COMPLETED : JobStatus.FAILED
      stop.completedAt = new Date()
      if (stop.status === JobStatus.FAILED) stop.resultMetadata = JSON.stringify({ drainSkipped: true })
      await jobs.save(stop)
      const handler = new JobStateHandlerService(repo, {} as any, {} as any, {} as any, {} as any)
      await handler.handleJobCompletion(stop)
      const completed = events[1]
      if (outcome === 'superseded') {
        await boxes.update(box.id, { state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED })
      }
      await usage.handleBoxStateUpdate(completed)
      if (outcome === 'stopped' || outcome === 'superseded') {
        expect((await ledger()).at(-1)).toMatchObject({ cpu: 0, endAt: null })
        return
      }
      if (outcome === 'delayed stopping') await usage.handleBoxStateUpdate(stopping)
      expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({
        state: BoxState.STARTED,
        desiredState: BoxDesiredState.STARTED,
        pending: false,
        runnerId: drainingRunnerId,
      })
      const rows = await ledger()
      expect(rows.at(-1)).toMatchObject({ cpu: box.cpu, endAt: null })
      if (outcome === 'archived') {
        await usage.archiveUsagePeriods()
        expect(await ledger()).toHaveLength(1)
      } else {
        for (const [i, row] of rows.slice(1).entries()) {
          expect(row.startAt).toEqual(rows[i].endAt)
          expect(row).toMatchObject({ cpu: box.cpu, mem: box.mem, disk: box.disk })
        }
      }
      await service.markBoxesOnDrainingRunners()
      expect(await jobs.countBy({ type: JobType.EXPORT_BOX, status: JobStatus.PENDING })).toBe(1)
      expect(await migrations.count()).toBe(0)
    },
  )

  it('rechecks a target that starts draining after selection and retries after it returns', async () => {
    const box = await running()
    await recordRun(box, 90)
    const service = drainService()
    const runners = dataSource.getRepository(Runner)
    await service.markBoxesOnDrainingRunners()
    await confirmImage(box)
    const choose = service.runnerService.findAvailableRunners
    service.runnerService.findAvailableRunners = async () => {
      const candidates = await choose()
      await runners.update(targetRunnerId, { draining: true })
      return candidates
    }
    await service.markBoxesOnDrainingRunners()
    expect(await jobs.countBy({ type: JobType.STOP_BOX })).toBe(0)
    expect((await boxes.findOneByOrFail({ id: box.id })).state).toBe(BoxState.STARTED)
    await runners.update(targetRunnerId, { draining: false })
    service.runnerService.findAvailableRunners = choose
    await service.markBoxesOnDrainingRunners()
    expect(await jobs.countBy({ type: JobType.STOP_BOX })).toBe(1)
  })

  it('leaves both the intent and job uncommitted if the queue write fails', async () => {
    const box = await running()
    await recordRun(box, 75)
    const service = drainService()
    await service.markBoxesOnDrainingRunners()
    await confirmImage(box)
    notifications.length = 0
    const create = service.jobService.createJob.bind(service.jobService)
    service.jobService.createJob = async (...args) => {
      await create(...args)
      throw new Error('queue write failure')
    }
    await expect(service.markBoxesOnDrainingRunners()).rejects.toThrow('queue write failure')
    expect(await jobs.countBy({ type: JobType.STOP_BOX })).toBe(0)
    expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({ state: BoxState.STARTED, pending: false })
    expect(notifications).toEqual([])
  })

  it.each(['volume', 'secret', 'storage', 'target', 'source', 'cancelled', 'checkpoint'])(
    'leaves a running Box alone when blocked by %s',
    async (cause) => {
      const box = await running()
      const runners = dataSource.getRepository(Runner)
      if (cause === 'volume') await boxes.update(box.id, { volumes: [{ volumeId: 'data', mountPath: '/data' }] })
      if (cause === 'secret')
        await boxes.update(box.id, { secrets: [{ name: 'key', hosts: ['example.test'], value: 'private' }] })
      if (cause === 'checkpoint')
        await dataSource.getRepository(BoxCheckpointState).insert({ boxId: box.id, activeJobId: randomUUID() })
      if (cause === 'target') await runners.update(targetRunnerId, { unschedulable: true })
      if (cause === 'source') await runners.update(drainingRunnerId, { capabilities: [] })
      if (cause === 'cancelled') await runners.update(drainingRunnerId, { draining: false })
      await recordRun(box, 90)
      const service = drainService(cause === 'storage' ? '' : undefined)
      await service.markBoxesOnDrainingRunners()
      expect(await jobs.count()).toBe(0)
      expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({ state: BoxState.STARTED, pending: false })
      if (cause !== 'cancelled') {
        const status = await service.runnerService.drainStatus(drainingRunnerId)
        expect(status.boxes[0].reason.toLowerCase()).toContain(cause)
        expect(JSON.stringify(status)).not.toContain('private')
      }
    },
  )

  describe('migration transfer capacity', () => {
    it('bounds claimed and queued exports across events and scans while ordinary jobs and cleanup proceed', async () => {
      const manager = makeManager()
      const service = makeJobService()
      const first = await parked('claimed')
      await manager.submitStoppedBox(first.id)
      const [claimed] = await service.pollJobs(drainingRunnerId, 1, 1, undefined, ['checkpoint-migration-v2'])
      expect(claimed.type).toBe(JobType.EXPORT_BOX)
      await manager.submitStoppedBox((await parked('queued')).id)
      const waiting = await parked('waiting')
      await manager.submitStoppedBox(waiting.id)
      await manager.submitMigrationJobs()
      expect(await migrations.findOneBy({ boxId: waiting.id })).toMatchObject({
        state: BoxMigrationState.PENDING_EXPORT,
        arcPath: '',
        activeJobId: null,
        exportJobId: null,
      })
      expect(await jobs.count()).toBe(2)
      const normal = await service.createJob(null, JobType.STOP_BOX, drainingRunnerId, ResourceType.BOX, randomUUID())
      expect(await service.pollJobs(drainingRunnerId, 1, 1)).toMatchObject([{ id: normal.id }])

      await jobs.update(claimed.id, { status: JobStatus.FAILED, completedAt: new Date() })
      await manager.submitMigrationJobs()
      expect(await jobs.countBy({ type: JobType.EXPORT_BOX, status: JobStatus.PENDING })).toBe(2)
      expect(await jobs.findOneBy({ resourceId: waiting.id })).toMatchObject({ type: JobType.EXPORT_BOX })
      await manager.submitRollbackJobs()
      expect(await jobs.countBy({ type: JobType.ROLLBACK_EXPORT_BOX })).toBe(1)
    })

    it(
      'defers a second dispatcher while the last slot is uncommitted',
      async () => {
        const first = await parked('first')
        const second = await parked('second')
        const settings = { maxConcurrentMigrationsPerRunner: 1 }
        const competing = makeManager(settings, observer)
        const beforeInsert = jest.fn(() => competing.submitStoppedBox(second.id))
        dataSource.subscribers.push({ listenTo: () => Job, beforeInsert })
        try {
          await makeManager(settings).submitStoppedBox(first.id)
        } finally {
          dataSource.subscribers.pop()
        }
        expect(beforeInsert).toHaveBeenCalledTimes(1)
        expect((await jobs.find()).map((job) => job.resourceId)).toEqual([first.id])
        await dataSource.getRepository(Runner).update(drainingRunnerId, { draining: false })
        await competing.submitMigrationJobs()
        expect(await migrations.count()).toBe(0)
      },
      SUBMIT_BUDGET_MS,
    )

    it('shares capacity with a claimed import when the destination starts draining', async () => {
      const manager = makeManager({ maxConcurrentMigrationsPerRunner: 1 })
      await exportBox(manager, await parked('inbound'))
      await manager.submitMigrationJobs()
      const [claimed] = await makeJobService().pollJobs(targetRunnerId, 1, 1, undefined, ['checkpoint-migration-v2'])
      expect(claimed.type).toBe(JobType.IMPORT_BOX)
      await dataSource.getRepository(Runner).update(targetRunnerId, { draining: true })
      const local = await parked('outbound', { runnerId: targetRunnerId })
      await repository().markParkedBoxesForExport([targetRunnerId])
      await manager.submitStoppedBox(local.id)
      expect(await migrations.findOneByOrFail({ boxId: local.id })).toMatchObject({ activeJobId: null, arcPath: '' })
      await jobs.update(claimed.id, { status: JobStatus.FAILED, completedAt: new Date() })
      await manager.submitMigrationJobs()
      expect(await jobs.findOneBy({ resourceId: local.id })).toMatchObject({ type: JobType.EXPORT_BOX })
    })

    it('waits before assigning the target sequence and can select another free target', async () => {
      const manager = makeManager({ maxConcurrentMigrationsPerRunner: 1 })
      await exportBox(manager, await parked('one'))
      await manager.submitMigrationJobs()
      const second = await parked('two')
      await exportBox(manager, second)
      await manager.submitMigrationJobs()
      expect(await migrations.findOneBy({ boxId: second.id })).toMatchObject({
        state: BoxMigrationState.PENDING_IMPORT,
        runnerId: null,
        targetSequence: 0,
        activeJobId: null,
      })
      expect(await dataSource.getRepository(BoxCheckpointState).findOneBy({ boxId: second.id })).toBeNull()
      const runners = dataSource.getRepository(Runner)
      const target = await runners.findOneByOrFail({ id: targetRunnerId })
      const alternative = '00000000-0000-4000-8000-00000000000c'
      await runners.insert({ ...target, id: alternative, name: alternative, apiKey: alternative })
      await manager.submitMigrationJobs()
      expect(await migrations.findOneBy({ boxId: second.id })).toMatchObject({
        runnerId: alternative,
        targetSequence: 1,
      })
    })

    it('probes a full target when the free target failed its readiness check', async () => {
      const manager = makeManager({ maxConcurrentMigrationsPerRunner: 1 })
      await exportBox(manager, await parked('busy'))
      await manager.submitMigrationJobs()
      const runners = dataSource.getRepository(Runner)
      const target = await runners.findOneByOrFail({ id: targetRunnerId })
      const alternative = '00000000-0000-4000-8000-00000000000c'
      await runners.insert({ ...target, id: alternative, name: alternative, apiKey: alternative })
      const box = await parked('checks')
      await exportBox(manager, box, true)
      await manager.submitMigrationJobs()
      const probe = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, resourceId: box.id })
      expect(probe.runnerId).toBe(alternative)
      await jobs.update(probe.id, { status: JobStatus.FAILED, completedAt: new Date() })
      await manager.submitMigrationJobs()
      const next = await jobs.findOneBy({ resourceId: box.id, status: JobStatus.PENDING })
      expect(next?.runnerId).toBe(targetRunnerId)
      expect(next?.getPayload().checkAgentsFor).toBeTruthy()
      expect(await migrations.findOneBy({ boxId: box.id })).toMatchObject({ runnerId: null, targetSequence: 0 })
    })

    it('keeps a retry pinned while another import uses its slot and still dispatches probes', async () => {
      const manager = makeManager({ maxConcurrentMigrationsPerRunner: 1 })
      const runningBox = await running()
      await recordRun(runningBox, 90)
      await drainService().markBoxesOnDrainingRunners()
      expect(await jobs.findOneBy({ resourceId: runningBox.id })).toMatchObject({ type: JobType.EXPORT_BOX })
      const first = await parked('retry')
      await exportBox(manager, first)
      await manager.submitMigrationJobs()
      const original = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, resourceId: first.id })
      const other = await parked('other')
      await exportBox(manager, other)
      await jobs.update(original.id, { status: JobStatus.FAILED, completedAt: new Date() })
      await manager.submitMigrationJobs()
      const active = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, resourceId: other.id })
      const probe = await parked('probe')
      await exportBox(manager, probe, true)
      await manager.submitMigrationJobs()
      expect(
        (await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, resourceId: probe.id })).getPayload().checkAgentsFor,
      ).toBeTruthy()
      expect(await migrations.findOneBy({ boxId: first.id })).toMatchObject({
        runnerId: original.runnerId,
        targetSequence: original.getPayload().targetSequence,
        activeJobId: null,
      })
      await jobs.update(active.id, { status: JobStatus.FAILED, completedAt: new Date() })
      await manager.submitMigrationJobs()
      const retry = await jobs.findOneByOrFail({
        type: JobType.IMPORT_BOX,
        resourceId: first.id,
        status: JobStatus.PENDING,
      })
      expect(retry.getPayload()).toEqual(original.getPayload())
    })
  })

  async function exportBox(manager: BoxMigrationManager, box: Box, requiresAgents = false, requiresImage = false) {
    await manager.submitMigrationJobs()
    const job = await jobs.findOneByOrFail({ resourceId: box.id, type: JobType.EXPORT_BOX, status: JobStatus.PENDING })
    const ref = job.getPayload()
    expect(ref.arcPath).toBe(
      `gs://test-bucket/checkpoints/migrations/${organizationId}/${ref.checkpointId}/archive.boxlite`,
    )
    await jobs.update(job.id, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify({
        ...ref,
        exportJobId: job.id,
        sizeBytes: 17,
        sha256: 'a'.repeat(64),
        pinnedImage: 'alpine@sha256:' + 'b'.repeat(64),
        sourceNativeId: 'captured-native',
        requiresAgents,
        requiresImage,
      }),
    })
    await manager.submitMigrationJobs()
  }

  it.each([true, false])(
    'moves a stopped binding only with a verified target, target eligible=%s',
    async (eligible) => {
      const box = await parked()
      const manager = makeManager()
      const registration = randomUUID()
      const source = drainingRunnerId
      const capabilities = ['checkpoint-migration-v2', 'outbound-proxy-v2']
      await dataSource.getRepository(Runner).update(source, { capabilities })
      await dataSource.query('INSERT INTO organization VALUES ($1) ON CONFLICT DO NOTHING', [organizationId])
      await dataSource.transaction(async (tx) => {
        const key = {
          runner: source,
          organization: organizationId,
          gate: { epoch: 'epoch', generation: 'first' },
          attempt: randomUUID(),
          udp: 'proxy',
          binding: { registration_id: registration, epoch: 'epoch' },
        }
        await seedProxyJob(tx, box.id, registration, key, 'stopped')
      })
      await exportBox(manager, box)
      await manager.submitMigrationJobs()
      expect(await jobs.countBy({ type: JobType.IMPORT_BOX })).toBe(0)
      await dataSource.getRepository(Runner).update(targetRunnerId, { capabilities, lastChecked: new Date() })
      await migrations.update(box.id, { checkedAt: new Date(Date.now() - 60000) })
      await manager.submitMigrationJobs()
      const job = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX })
      const { operationId, targetSequence } = job.getPayload()
      expect(JSON.stringify(job.getPayload())).not.toContain(registration)
      if (!eligible)
        await dataSource.getRepository(Runner).update(targetRunnerId, { capabilities: ['checkpoint-migration-v2'] })
      await jobs.update(job.id, {
        status: JobStatus.COMPLETED,
        completedAt: new Date(),
        resultMetadata: JSON.stringify({ operationId, targetSequence, nativeId: 'disk-b' }),
      })
      await manager.submitMigrationJobs()
      const latest = await boxes.findOneByOrFail({ id: box.id })
      expect(latest.runnerId).toBe(eligible ? targetRunnerId : source)
      const row = await readProxyOwner(dataSource, box.id)
      expect(row).toMatchObject({
        runner_id: latest.runnerId,
        registration_id: registration,
        udp: 'proxy',
      })
      if (eligible)
        expect(row.intent.disk).toEqual({
          nativeId: 'disk-b',
          restoreKey: box.id + '/' + targetSequence + '/' + operationId,
        })
      else {
        expect(row.intent.disk).toBeUndefined()
        expect((await migrations.findOneByOrFail({ boxId: box.id })).state).toBe(BoxMigrationState.PENDING_ROLLBACK)
      }
    },
  )

  it.each([BoxDesiredState.STARTED, BoxDesiredState.STOPPED])(
    'moves an idle error Box with desired state %s without opening a usage period',
    async (desiredState) => {
      const diagnosis = {
        state: BoxState.ERROR,
        desiredState,
        errorReason: 'Guest did not start',
        failureCode: 'startup_failed',
        runnerReported: true,
        recoverable: desiredState === BoxDesiredState.STARTED,
      }
      const box = await parked('failed-start', diagnosis)
      expect(await migrations.countBy({ boxId: box.id })).toBe(1)
      const manager = makeManager()
      await exportBox(manager, box)
      await manager.submitMigrationJobs()
      const job = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX })
      const { operationId, targetSequence } = job.getPayload()
      const resultMetadata = JSON.stringify({ operationId, targetSequence, nativeId: 'target-native' })
      if (desiredState === BoxDesiredState.STOPPED)
        await dataSource.getRepository(Runner).update(drainingRunnerId, { draining: false })
      await jobs.update(job.id, { status: JobStatus.COMPLETED, completedAt: new Date(), resultMetadata })
      await manager.submitMigrationJobs()
      const moved = await boxes.findOneByOrFail({ id: box.id })
      expect(moved).toMatchObject({ ...diagnosis, runnerId: targetRunnerId, pending: false })
      expect(expectedOpenPeriod(moved)).toBeNull()
      const invalidateAndWait = jest.fn()
      await new BoxMigrationJobReceiver(dataSource, { invalidateAndWait } as any).handleJobCompletion(
        await jobs.findOneByOrFail({ id: job.id }),
      )
      expect(invalidateAndWait).not.toHaveBeenCalled()
      expect((await boxes.findOneByOrFail({ id: box.id })).updatedAt).toEqual(moved.updatedAt)
      await manager.submitRollbackJobs()
      const discard = await jobs.findOneByOrFail({ type: JobType.DISCARD_EXPORTED_BOX })
      expect(discard.runnerId).toBe(drainingRunnerId)
      expect(discard.getPayload()).toMatchObject({ sourceBoxId: box.id, checkpointId: operationId })
      expect(await jobs.countBy({ resourceType: ResourceType.BOX })).toBe(0)
    },
  )

  it('leaves busy, unadmitted, deleting and warm error Boxes to their lifecycle owners', async () => {
    const scenarios: Partial<Box>[] = [
      { creationAdmission: BoxCreationAdmission.PENDING },
      { creationAdmission: BoxCreationAdmission.REJECTED },
      { pending: true },
      { desiredState: BoxDesiredState.DESTROYED },
      { desiredState: BoxDesiredState.RESIZED },
      { organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION },
    ]
    for (const [index, fields] of scenarios.entries())
      await parked('excluded-' + index, { state: BoxState.ERROR, ...fields })
    const waiting = await running('waiting-on-create')
    const checkpoint = await running('checkpoint')
    await jobs.insert(
      new Job({
        type: JobType.CREATE_BOX,
        runnerId: drainingRunnerId,
        resourceId: waiting.id,
        resourceType: ResourceType.BOX,
      }),
    )
    const checkpoints = dataSource.getRepository(BoxCheckpointState)
    await checkpoints.insert({ boxId: checkpoint.id, activeJobId: randomUUID() })
    await boxes.update([waiting.id, checkpoint.id], { state: BoxState.ERROR, pending: false })
    const repo = repository()
    expect(await repo.markParkedBoxesForExport([drainingRunnerId])).toBe(0)
    expect(await migrations.count()).toBe(0)
    const status = await drainService().runnerService.drainStatus(drainingRunnerId)
    expect(status.boxes).toContainEqual(
      expect.objectContaining({ boxId: waiting.id, reason: expect.stringMatching(/job/i) }),
    )
    expect(status.boxes).toContainEqual(
      expect.objectContaining({ boxId: checkpoint.id, reason: expect.stringMatching(/checkpoint/i) }),
    )
    await jobs.update({ resourceId: waiting.id }, { status: JobStatus.FAILED, completedAt: new Date() })
    await checkpoints.update({ boxId: checkpoint.id }, { activeJobId: null })
    expect(await repo.markParkedBoxesForExport([drainingRunnerId])).toBe(2)
    expect(await repo.markParkedBoxesForExport([drainingRunnerId])).toBe(0)
    expect((await migrations.find()).map((m) => m.boxId).sort()).toEqual([waiting.id, checkpoint.id].sort())
  })

  it.each(['timeout', 'reconciliation'])(
    'guards late %s recovery when ownership changes after the API read',
    async (cause) => {
      const errorReason = cause === 'timeout' ? BOX_CREATE_TIMEOUT_ERROR_REASON : 'Could not contact Runner'
      const box = await parked('late-create', {
        state: BoxState.ERROR,
        desiredState: BoxDesiredState.STARTED,
        errorReason,
      })
      const repo = repository()
      const read = repo.findOne.bind(repo)
      const changed = jest.spyOn(repo, 'findOne').mockImplementationOnce(async (options) => {
        const before = await read(options)
        await boxes.update(box.id, { runnerId: targetRunnerId })
        return before
      })
      const unlock = jest.fn().mockResolvedValue(true)
      const handler = new JobStateHandlerService(repo, { unlock } as any, {} as any, {} as any, {} as any)
      const receipt = new Job({
        type: JobType.CREATE_BOX,
        runnerId: drainingRunnerId,
        resourceId: box.id,
        resourceType: ResourceType.BOX,
        status: JobStatus.COMPLETED,
      })
      await handler.handleJobCompletion(receipt)
      expect(changed).toHaveBeenCalled()
      expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({
        state: BoxState.ERROR,
        errorReason,
        runnerId: targetRunnerId,
      })
      expect(unlock).not.toHaveBeenCalled()
    },
  )

  it.each([
    [JobType.START_BOX, BoxDesiredState.STARTED],
    [JobType.STOP_BOX, BoxDesiredState.STOPPED],
    [JobType.DESTROY_BOX, BoxDesiredState.DESTROYED],
  ] as const)('ignores %s replay from a former owner', async (type, desiredState) => {
    const box = await parked('late-lifecycle', {
      state: BoxState.ERROR,
      desiredState,
      runnerId: targetRunnerId,
      errorReason: 'Boot failed',
    })
    const unlock = jest.fn().mockResolvedValue(true)
    const handler = new JobStateHandlerService(repository(), { unlock } as any, {} as any, {} as any, {} as any)
    const receipt = new Job({
      type,
      runnerId: drainingRunnerId,
      resourceId: box.id,
      resourceType: ResourceType.BOX,
      status: JobStatus.COMPLETED,
    })
    await handler.handleJobCompletion(receipt)
    expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({
      state: BoxState.ERROR,
      errorReason: 'Boot failed',
      runnerId: targetRunnerId,
    })
    expect(unlock).not.toHaveBeenCalled()
  })

  it('ignores late CREATE_BOX metadata from a former owner after a successful restart', async () => {
    const box = await parked('late-version', {
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      runnerId: targetRunnerId,
      daemonVersion: '2.4.1',
    })
    const handler = new JobStateHandlerService(repository(), {} as any, {} as any, {} as any, {} as any)
    const receipt = new Job({
      type: JobType.CREATE_BOX,
      status: JobStatus.COMPLETED,
      runnerId: drainingRunnerId,
      resourceId: box.id,
      resourceType: ResourceType.BOX,
    })
    receipt.resultMetadata = JSON.stringify({ daemonVersion: '1.0.0' })
    await handler.handleJobCompletion(receipt)
    expect((await boxes.findOneByOrFail({ id: box.id })).daemonVersion).toBe('2.4.1')
  })

  it.each([JobStatus.COMPLETED, JobStatus.FAILED])(
    'fences a %s start write racing an error Box handoff',
    async (status) => {
      const box = await parked('concurrent-start', {
        state: BoxState.ERROR,
        desiredState: BoxDesiredState.STARTED,
        errorReason: 'Original failure',
      })
      const repo = repository()
      const update = repo.update.bind(repo)
      const attempted = jest.spyOn(repo, 'update').mockImplementationOnce(async (id, params) => {
        await boxes.update(box.id, { runnerId: targetRunnerId })
        return update(id, params)
      })
      const handler = new JobStateHandlerService(
        repo,
        { unlock: async () => true } as any,
        {} as any,
        { reasonFor: (_box: Box, reason: string) => reason } as any,
        {} as any,
      )
      await handler.handleJobCompletion(
        new Job({
          type: JobType.START_BOX,
          status,
          errorMessage: 'Another failure',
          runnerId: drainingRunnerId,
          resourceId: box.id,
          resourceType: ResourceType.BOX,
        }),
      )
      expect(attempted).toHaveBeenCalled()
      expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({
        state: BoxState.ERROR,
        errorReason: 'Original failure',
        runnerId: targetRunnerId,
      })
    },
  )

  it.each(['recovery', 'late work', 'deletion', 'missing receipt'])(
    'keeps the source of an error Box on %s during transfer',
    async (cause) => {
      const box = await parked('changed', {
        state: BoxState.ERROR,
        desiredState: BoxDesiredState.STARTED,
        errorReason: BOX_CREATE_TIMEOUT_ERROR_REASON,
      })
      const manager = makeManager()
      await exportBox(manager, box)
      await manager.submitMigrationJobs()
      const job = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX })
      const { operationId, targetSequence } = job.getPayload()
      if (cause === 'recovery') {
        const handler = new JobStateHandlerService(
          repository(),
          { unlock: async () => true } as any,
          {} as any,
          {} as any,
          {} as any,
        )
        await handler.handleJobCompletion(
          new Job({
            type: JobType.CREATE_BOX,
            runnerId: drainingRunnerId,
            resourceId: box.id,
            resourceType: ResourceType.BOX,
            status: JobStatus.COMPLETED,
          }),
        )
      }
      if (cause === 'late work')
        await jobs.insert(
          new Job({
            type: JobType.START_BOX,
            runnerId: drainingRunnerId,
            resourceId: box.id,
            resourceType: ResourceType.BOX,
          }),
        )
      if (cause === 'deletion') await boxes.update(box.id, { desiredState: BoxDesiredState.DESTROYED, pending: true })
      if (cause === 'missing receipt')
        await dataSource.query(`UPDATE box_migration SET archive = archive - 'sourceNativeId' WHERE "boxId" = $1`, [
          box.id,
        ])
      await jobs.update(job.id, {
        status: JobStatus.COMPLETED,
        completedAt: new Date(),
        resultMetadata: JSON.stringify({ operationId, targetSequence, nativeId: 'target-native' }),
      })
      await manager.submitMigrationJobs()
      const current = await boxes.findOneByOrFail({ id: box.id })
      expect(current).toMatchObject({
        runnerId: drainingRunnerId,
        state: cause === 'recovery' ? BoxState.STARTED : BoxState.ERROR,
      })
      expect(await migrations.findOneByOrFail({ boxId: box.id })).toMatchObject({
        state: BoxMigrationState.PENDING_ROLLBACK,
      })
      await manager.submitRollbackJobs()
      expect(await jobs.countBy({ type: JobType.ROLLBACK_IMPORT_BOX, runnerId: targetRunnerId })).toBe(1)
      expect(await jobs.countBy({ type: JobType.DISCARD_EXPORTED_BOX })).toBe(0)
    },
  )

  it.each([
    'migration source must be stopped (got running)',
    'migration source failed: unverified shim record',
    'source disk could not be read',
    'migration source changed during capture',
    'Invalid migration export receipt',
  ])('retains the original error Box after a refused export (%s)', async (reason) => {
    const box = await parked('blocked', { state: BoxState.ERROR, errorReason: 'original diagnosis' })
    const manager = makeManager()
    await manager.submitMigrationJobs()
    const capture = await jobs.findOneByOrFail({ type: JobType.EXPORT_BOX })
    const invalidReceipt = reason === 'Invalid migration export receipt'
    await jobs.update(capture.id, {
      status: invalidReceipt ? JobStatus.COMPLETED : JobStatus.FAILED,
      errorMessage: invalidReceipt ? null : reason,
      completedAt: new Date(),
    })
    await manager.submitMigrationJobs()
    await manager.submitRollbackJobs()
    const cleanup = await jobs.findOneByOrFail({ type: JobType.ROLLBACK_EXPORT_BOX })
    await jobs.update(cleanup.id, { status: JobStatus.COMPLETED, completedAt: new Date() })
    await manager.submitRollbackJobs()
    await manager.submitRollbackJobs()
    await manager.submitMigrationJobs()
    const status = await drainService().runnerService.drainStatus(drainingRunnerId)
    expect(status.boxes).toContainEqual(expect.objectContaining({ boxId: box.id, reason }))
    expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({
      state: BoxState.ERROR,
      errorReason: 'original diagnosis',
      runnerId: drainingRunnerId,
    })
    expect(await jobs.count()).toBe(2)
    await jobs.update(capture.id, { completedAt: new Date(Date.now() - 360_000) })
    await manager.submitMigrationJobs()
    const retry = await jobs.findOneByOrFail({ type: JobType.EXPORT_BOX, status: JobStatus.PENDING })
    expect(retry.getPayload().checkpointId).not.toEqual(capture.getPayload().checkpointId)
  })

  it.each(['https://collector.example/v1', undefined])(
    'freezes the migration environment with endpoint %s',
    async (url) => {
      const box = await parked()
      const settings = { 'boxOtel.endpointUrl': url }
      const manager = makeManager(settings)
      await exportBox(manager, box)
      await manager.submitMigrationJobs()
      const first = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX })
      expect(first.getPayload().platformEnv).toStrictEqual({
        BOXLITE_BOX_ID: box.id,
        BOXLITE_ORGANIZATION_ID: organizationId,
        BOXLITE_REGION_ID: box.region,
        ...(url ? { BOXLITE_OTEL_ENDPOINT: url } : {}),
      })
      settings['boxOtel.endpointUrl'] = 'https://changed.example'
      await jobs.update(first.id, { status: JobStatus.FAILED, completedAt: new Date() })
      await manager.submitMigrationJobs()
      await manager.submitMigrationJobs()
      const retry = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
      expect(retry.getPayload().platformEnv).toEqual(first.getPayload().platformEnv)
    },
  )

  it.each(['wrong organization', 'wrong app', 'wrong instance', 'pending delete', 'name collision'])(
    'requires the authorized volume ID before exporting a stopped Box (%s)',
    async (reason) => {
      const volumeId = randomUUID()
      await dataSource.getRepository(Volume).insert({
        id: reason === 'name collision' ? randomUUID() : volumeId,
        name: volumeId,
        state: reason === 'pending delete' ? VolumeState.PENDING_DELETE : VolumeState.READY,
        organizationId: reason === 'wrong organization' ? randomUUID() : organizationId,
        ...(reason === 'wrong app' ? { targetType: 'app', appId: 'app', environmentId: 'env' } : {}),
        ...(reason === 'wrong instance' ? { instance: 'other' } : {}),
      })
      const box = await parked('refused', { volumes: [{ volumeId, mountPath: '/data' }] })
      await makeManager({ 'volume.storageBackend': 'gcs' }).submitMigrationJobs()
      expect(await jobs.countBy({ resourceId: box.id })).toBe(0)
      expect((await migrations.findOneByOrFail({ boxId: box.id })).blockReason).toMatch(/volume/i)
    },
  )

  it('resolves Filestore from its instance and refuses cutover after volume revocation', async () => {
    const volumeId = randomUUID()
    const volumes = dataSource.getRepository(Volume)
    await volumes.insert({ id: volumeId, name: volumeId, organizationId, instance: 'models', state: VolumeState.READY })
    const box = await parked('filestore', {
      volumes: [{ volumeId, mountPath: '/models', filestore: { instance: 'models', server: 'stale', export: '/old' } }],
    })
    const manager = makeManager()
    await exportBox(manager, box)
    await manager.submitMigrationJobs()
    const [probe] = await claimImport()
    expect(JSON.parse(probe.payload ?? '').bindings.volumes[0].filestore).toEqual({
      instance: 'models',
      server: '10.0.0.7',
      export: '/vol1',
    })
    await jobs.update(probe.id, {
      completedAt: new Date(),
      status: JobStatus.COMPLETED,
      resultMetadata: JSON.stringify({ agentsReady: true }),
    })
    await manager.submitMigrationJobs()
    expect(await claimImport(targetRunnerId, ['checkpoint-migration-v2'])).toHaveLength(0)
    const [restore] = await claimImport()
    const { operationId, targetSequence } = JSON.parse(restore.payload ?? '')
    await volumes.update(volumeId, { state: VolumeState.PENDING_DELETE })
    await jobs.update(restore.id, {
      completedAt: new Date(),
      status: JobStatus.COMPLETED,
      resultMetadata: JSON.stringify({ operationId, targetSequence, nativeId: 'dest' }),
    })
    await manager.submitMigrationJobs()
    expect((await boxes.findOneByOrFail({ id: box.id })).runnerId).toBe(drainingRunnerId)
    expect(await migrations.findOneByOrFail({ boxId: box.id })).toMatchObject({
      state: BoxMigrationState.PENDING_ROLLBACK,
      blockReason: 'Box volume is missing, unavailable or unauthorized',
    })
    await manager.submitRollbackJobs()
    expect(await jobs.countBy({ type: JobType.ROLLBACK_IMPORT_BOX })).toBe(1)
  })

  it.each([
    ['gcs', BoxState.STOPPED],
    ['s3', BoxState.STOPPED],
    ['gcs', BoxState.ERROR],
    ['s3', BoxState.ERROR],
  ] as const)('migrates a %s volume and inline secret on a Box in %s', async (backend, state) => {
    const volumeId = randomUUID()
    await dataSource
      .getRepository(Volume)
      .insert({ id: volumeId, name: volumeId, organizationId, state: VolumeState.READY })
    const volumes = [{ volumeId, mountPath: '/models', subpath: 'team/models', readOnly: true }]
    const secrets = [
      { name: 'key', hosts: ['example.test'], headers: { Authorization: 'Bearer {value}' }, value: randomUUID() },
    ]
    const box = await parked('attached', { volumes, secrets, state })
    const manager = makeManager({ 'volume.storageBackend': backend })
    await manager.submitMigrationJobs()
    expect(await jobs.countBy({ type: JobType.EXPORT_BOX })).toBe(1)
    await exportBox(manager, box)
    await manager.submitMigrationJobs()
    const probe = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    expect(probe.getPayload()).toMatchObject({ checkAgentsFor: expect.any(String) })
    await jobs.update(probe.id, {
      completedAt: new Date(),
      status: JobStatus.COMPLETED,
      resultMetadata: JSON.stringify({ agentsReady: true }),
    })
    await manager.submitMigrationJobs()
    const restore = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    expect(restore.getPayload()).toMatchObject({ targetBoxId: box.id, targetSequence: 1 })
    for (const job of await jobs.findBy({ resourceId: box.id })) {
      expect(job.payload).not.toContain(secrets[0].value)
      expect(job.payload).toContain(volumeId)
    }
    const [claimed] = await claimImport()
    expect(JSON.parse(claimed.payload ?? '')).toMatchObject({ secrets })
    expect((await jobs.findOneByOrFail({ id: restore.id })).payload).not.toContain(secrets[0].value)
    const { operationId, targetSequence } = restore.getPayload()
    await jobs.update(restore.id, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify({ operationId, targetSequence, nativeId: 'dest-native' }),
    })
    await manager.submitMigrationJobs()
    expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({
      state,
      runnerId: targetRunnerId,
      volumes,
      secrets,
    })
  })

  it('keeps inline secrets out of a claimed job after the import loses authorization', async () => {
    const secrets = [
      { name: 'token', hosts: ['api.example.test'], headers: { Authorization: 'Bearer {value}' }, value: randomUUID() },
    ]
    const box = await parked('revoked', { secrets })
    const manager = makeManager()
    await exportBox(manager, box)
    await manager.submitMigrationJobs()
    const [probe] = await claimImport()
    expect(JSON.parse(probe.payload ?? '')).toMatchObject({ checkAgentsFor: expect.any(String) })
    expect(probe.payload).not.toContain(secrets[0].value)
    await jobs.update(probe.id, {
      completedAt: new Date(),
      status: JobStatus.COMPLETED,
      resultMetadata: JSON.stringify({ agentsReady: true }),
    })
    await manager.submitMigrationJobs()
    const pending = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    await migrations.update(box.id, { activeJobId: null })
    const [claimed] = await claimImport()
    expect(claimed.id).toBe(pending.id)
    expect(claimed.payload).toBe(pending.payload)
    expect(claimed.payload).not.toContain(secrets[0].value)
  })

  function claimImport(
    runner = targetRunnerId,
    capabilities = ['checkpoint-migration-v2', 'volume-mount-options', 'filestore'],
  ) {
    return makeJobService()['claimPendingJobs'](runner, 1, capabilities)
  }

  it.each([
    'active',
    'active error',
    'error work before issue',
    'error lost evidence before issue',
    'error checkpoint after issue',
    'error recovery after issue',
    'error work after issue',
    'error lost evidence after issue',
    'stale box',
    'stale job',
    'wrong target',
    'wrong sequence',
    'cancel after issue',
    'retarget after issue',
    'finish after issue',
    'change box after issue',
    'replace job after issue',
    'change sequence after issue',
    'change operation after issue',
    'disable target after issue',
    'change target box after issue',
  ])('limits Secret Server delivery to the winning claim of the active import (%s)', async (scenario) => {
    const secretId = randomUUID()
    const box = await parked('server', {
      ...(scenario.includes('error') && { state: BoxState.ERROR, desiredState: BoxDesiredState.STARTED }),
      secrets: [{ name: 'token', hosts: ['api.example.test'], headers: { Authorization: 'Bearer {value}' }, secretId }],
    })
    const manager = makeManager({ 'secretServer.enabled': true })
    await exportBox(manager, box)
    await manager.submitMigrationJobs()
    const [probe] = await claimImport()
    expect(JSON.parse(probe.payload ?? '')).toMatchObject({
      checkAgentsFor: expect.any(String),
      bindings: { secretServer: true },
    })
    expect(probe.payload).not.toMatch(/secretCredential|bxsc_/)
    await jobs.update(probe.id, {
      completedAt: new Date(),
      status: JobStatus.COMPLETED,
      resultMetadata: JSON.stringify({ agentsReady: true }),
    })
    await manager.submitMigrationJobs()
    const restore = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    expect(await claimImport(drainingRunnerId)).toHaveLength(0)
    expect(await claimImport(targetRunnerId, ['checkpoint-migration'])).toHaveLength(0)
    if (scenario === 'stale box') await boxes.update(box.id, { name: 'changed' })
    if (scenario === 'stale job') await migrations.update(box.id, { activeJobId: randomUUID() })
    if (scenario === 'wrong target') await migrations.update(box.id, { runnerId: randomUUID() })
    if (scenario === 'wrong sequence') await migrations.update(box.id, { targetSequence: 2 })
    if (scenario === 'error work before issue')
      await jobs.insert(
        new Job({
          type: JobType.STOP_BOX,
          runnerId: drainingRunnerId,
          resourceId: box.id,
          resourceType: ResourceType.BOX,
        }),
      )
    if (scenario === 'error lost evidence before issue') await migrations.update(box.id, { exportJobId: randomUUID() })
    const claims = (await Promise.all([claimImport(), claimImport()])).flat()
    expect(claims).toHaveLength(1)
    expect((await jobs.findOneByOrFail({ id: restore.id })).payload).toEqual(restore.payload)
    expect(restore.payload).not.toContain(secretId)
    const { secretCredential, secrets } = JSON.parse(claims[0].payload ?? '')
    expect(secrets).toBeUndefined()
    if (!scenario.startsWith('active') && !scenario.endsWith('after issue')) {
      expect(secretCredential).toBeUndefined()
      expect(await dataSource.query('SELECT id FROM secret_credential')).toHaveLength(0)
      return
    }
    expect(secretCredential?.token).toMatch(/^bxsc_/)
    const credentials = new SecretCredentialService(dataSource)
    const consume = (runnerId: string) => credentials.consume(secretCredential.token, runnerId)
    expect(await consume(drainingRunnerId)).toEqual({ active: false })
    if (scenario === 'error checkpoint after issue')
      await dataSource.getRepository(BoxCheckpointState).update({ boxId: box.id }, { activeJobId: randomUUID() })
    if (scenario === 'error recovery after issue') await boxes.update(box.id, { state: BoxState.STARTED })
    if (scenario === 'error work after issue')
      await jobs.insert(
        new Job({
          type: JobType.START_BOX,
          runnerId: drainingRunnerId,
          resourceId: box.id,
          resourceType: ResourceType.BOX,
        }),
      )
    if (scenario === 'error lost evidence after issue') await migrations.update(box.id, { exportJobId: randomUUID() })
    if (scenario === 'cancel after issue')
      await dataSource.getRepository(Runner).update(drainingRunnerId, { draining: false })
    if (scenario === 'retarget after issue') await migrations.update(box.id, { runnerId: randomUUID() })
    if (scenario === 'finish after issue')
      await jobs.update(restore.id, { status: JobStatus.COMPLETED, completedAt: new Date() })
    if (scenario === 'change box after issue') await boxes.update(box.id, { pending: true })
    if (scenario === 'replace job after issue') await migrations.update(box.id, { activeJobId: randomUUID() })
    if (scenario === 'change sequence after issue') await migrations.update(box.id, { targetSequence: 2 })
    if (scenario === 'change operation after issue') await migrations.update(box.id, { operationId: randomUUID() })
    if (scenario === 'disable target after issue')
      await dataSource.getRepository(Runner).update(targetRunnerId, { state: RunnerState.DISABLED })
    if (scenario === 'change target box after issue')
      await jobs.update(restore.id, { payload: JSON.stringify({ ...restore.getPayload(), targetBoxId: randomUUID() }) })
    const attempts = await Promise.all([
      consume(targetRunnerId),
      new SecretCredentialService(observer).consume(secretCredential.token, targetRunnerId),
    ])
    if (!scenario.startsWith('active')) {
      expect(attempts.map((result) => result.active)).toEqual([false, false])
      return
    }
    expect(attempts.flatMap((r) => (r.active ? r.grants : []))).toEqual([{ secret_id: secretId }])
    expect(attempts.filter((r) => r.active)).toMatchObject([
      {
        runner_id: targetRunnerId,
        organization_id: organizationId,
        box_id: box.id,
        grants: [{ secret_id: secretId }],
      },
    ])
  })

  it('preflights the destination volume before stopping a running Box', async () => {
    const box = await running()
    await recordRun(box, 90)
    const volumeId = randomUUID()
    await dataSource
      .getRepository(Volume)
      .insert({ id: volumeId, name: volumeId, organizationId, state: VolumeState.READY })
    await boxes.update(box.id, { volumes: [{ volumeId, mountPath: '/data' }] })
    const service = drainService()
    await service.markBoxesOnDrainingRunners()
    expect(await jobs.countBy({ type: JobType.EXPORT_BOX })).toBe(1)
    const source = await jobs.findOneByOrFail({ type: JobType.EXPORT_BOX })
    await jobs.update(source.id, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify({
        pinnedImage: 'alpine@sha256:' + 'a'.repeat(64),
        agentMounts: 'none',
        sourceNativeId: 'running-disk',
      }),
    })
    await service.markBoxesOnDrainingRunners()
    const probe = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX })
    expect(probe.payload).toContain(volumeId)
    await jobs.update(probe.id, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify({ agentsReady: false }),
    })
    await service.markBoxesOnDrainingRunners()
    expect(await jobs.countBy({ type: JobType.STOP_BOX })).toBe(0)
    expect((await boxes.findOneByOrFail({ id: box.id })).state).toBe(BoxState.STARTED)
  })

  it('rechecks an old digest refusal once after the source upgrades', async () => {
    const box = await parked()
    const manager = makeManager()
    await manager.submitMigrationJobs()
    const capture = await jobs.findOneByOrFail({ type: JobType.EXPORT_BOX })
    const { checkpointId, arcPath, kind, sourceBoxId } = capture.getPayload()
    await jobs.update(capture.id, {
      payload: JSON.stringify({ checkpointId, arcPath, kind, sourceBoxId }),
      status: JobStatus.FAILED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify({ operationId: checkpointId, sourceBlock: 'image' }),
    })
    await manager.submitMigrationJobs()
    await manager.submitRollbackJobs()
    const cleanup = await jobs.findOneByOrFail({ type: JobType.ROLLBACK_EXPORT_BOX })
    await jobs.update(cleanup.id, { status: JobStatus.COMPLETED, completedAt: new Date() })
    await manager.submitRollbackJobs()
    await manager.submitMigrationJobs()
    await manager.submitMigrationJobs()
    expect(await jobs.countBy({ type: JobType.EXPORT_BOX })).toBe(2)
    const retry = await jobs.findOneByOrFail({ type: JobType.EXPORT_BOX, status: JobStatus.PENDING })
    expect(retry.getPayload().checkpointId).not.toBe(checkpointId)
    expect((await boxes.findOneByOrFail({ id: box.id })).runnerId).toBe(drainingRunnerId)
  })

  it('checks the original digest before stopping a source without local defaults', async () => {
    const box = await running()
    await recordRun(box, 72)
    const service = drainService()
    await service.markBoxesOnDrainingRunners()
    const source = await confirmImage(box, 'none', true)
    await service.markBoxesOnDrainingRunners()
    expect(await jobs.countBy({ type: JobType.STOP_BOX })).toBe(0)
    const probe = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX })
    expect(probe.getPayload()).toMatchObject({
      checkAgentsFor: source.id,
      restartPin: 'alpine@sha256:' + 'b'.repeat(64),
    })
  })

  it('probes the destination for a captured disk without local defaults', async () => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box, false, true)
    await manager.submitMigrationJobs()
    const probe = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX })
    const row = await migrations.findOneByOrFail({ boxId: box.id })
    expect(probe.getPayload()).toMatchObject({
      checkAgentsFor: row.exportJobId,
      restartPin: 'alpine@sha256:' + 'b'.repeat(64),
    })
    expect(row).toMatchObject({ runnerId: null, targetSequence: 0 })
  })

  it('checks the destination before assigning an Agent archive and never repeats the export while blocked', async () => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box, true)
    await manager.submitMigrationJobs()
    const probe = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX })
    const row = await migrations.findOneByOrFail({ boxId: box.id })
    expect(probe.getPayload()).toEqual({ checkAgentsFor: row.exportJobId, requiresAgents: true })
    expect(row).toMatchObject({ activeJobId: null, runnerId: null, targetSequence: 0 })
    await jobs.update(probe.id, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify({ agentsReady: false }),
    })
    await manager.submitMigrationJobs()
    expect((await migrations.findOneByOrFail({ boxId: box.id })).blockReason).toMatch(/agent/i)
    expect(await jobs.count()).toBe(2)
    await jobs.update(probe.id, { completedAt: new Date(Date.now() - 600_000) })
    await migrations.update(box.id, { checkedAt: new Date(Date.now() - 60_000) })
    await manager.submitMigrationJobs()
    const next = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    await jobs.update(next.id, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify({ agentsReady: true }),
    })
    await manager.submitMigrationJobs()
    expect(
      (await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })).getPayload(),
    ).toMatchObject({ targetSequence: 1, targetBoxId: box.id })
    expect(await jobs.countBy({ type: JobType.EXPORT_BOX })).toBe(1)
  })

  it.each([
    ['cancel', 'mounts', /mount/i],
    ['change', 'image', /digest/i],
  ] as const)('holds a rejected source after rollback until %s', async (release, sourceBlock, reason) => {
    const box = await parked()
    const manager = makeManager()
    await manager.submitMigrationJobs()
    const capture = await jobs.findOneByOrFail({ type: JobType.EXPORT_BOX })
    await jobs.update(capture.id, {
      status: JobStatus.FAILED,
      resultMetadata: JSON.stringify({ sourceBlock, operationId: capture.getPayload().checkpointId }),
      completedAt: new Date(),
    })
    await manager.submitMigrationJobs()
    for (const status of [JobStatus.FAILED, JobStatus.COMPLETED]) {
      await manager.submitRollbackJobs()
      const cleanup = await jobs.findOneByOrFail({ type: JobType.ROLLBACK_EXPORT_BOX, status: JobStatus.PENDING })
      await jobs.update(cleanup.id, { status, completedAt: new Date() })
      await manager.submitRollbackJobs()
    }
    await manager.submitRollbackJobs()
    await repository().markParkedBoxesForExport([drainingRunnerId])
    await manager.submitMigrationJobs()
    expect(await jobs.countBy({ type: JobType.EXPORT_BOX })).toBe(1)
    expect((await migrations.findOneByOrFail({ boxId: box.id })).blockReason).toMatch(reason)
    if (release === 'cancel') await dataSource.getRepository(Runner).update(drainingRunnerId, { draining: false })
    else await boxes.update(box.id, { labels: { changed: 'true' } })
    await manager.submitMigrationJobs()
    await manager.submitRollbackJobs()
    expect(await migrations.count()).toBe(0)
  })

  it(
    'submits IMPORT_BOX with only one pool connection and completes an already-dispatched import after drain cancellation',
    async () => {
      const box = await parked()
      const manager = makeManager()
      await exportBox(manager, box)
      await manager.submitMigrationJobs()
      expect(notifications).toEqual([true, true])
      const job = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX })
      expect(job.runnerId).toBe(targetRunnerId)
      const req = job.getPayload()
      expect(req).toMatchObject({
        targetBoxId: box.id,
        targetSequence: 1,
        mode: 'create',
        archive: { sourceNativeId: 'captured-native' },
      })
      await dataSource.getRepository(Runner).update(drainingRunnerId, { draining: false })
      await jobs.update(job.id, {
        status: JobStatus.COMPLETED,
        completedAt: new Date(),
        resultMetadata: JSON.stringify({
          operationId: req.operationId,
          targetSequence: req.targetSequence,
          nativeId: 'restored-native',
        }),
      })
      await makeManager().submitMigrationJobs()
      expect((await boxes.findOneByOrFail({ id: box.id })).runnerId).toBe(targetRunnerId)
      await repository().conditionalStartForProxy(box.id, organizationId)
      const start = startReconciler()
      await start.sync(box.id)
      expect(start.run).toHaveBeenCalledTimes(1)
      expect(start.run.mock.calls[0][0].runnerId).toBe(targetRunnerId)
      await manager.submitRollbackJobs()
      const discard = await jobs.findOneByOrFail({ type: JobType.DISCARD_EXPORTED_BOX })
      expect(discard.runnerId).toBe(drainingRunnerId)
      expect(discard.getPayload()).toMatchObject({ checkpointId: req.operationId, sourceBoxId: box.id })
      await jobs.update(discard.id, { status: JobStatus.COMPLETED, completedAt: new Date() })
      await makeManager().submitRollbackJobs()
      expect((await migrations.findOneByOrFail({ boxId: box.id })).state).toBe(BoxMigrationState.COMPLETED)
    },
    SUBMIT_BUDGET_MS,
  )

  it('leaves the target unclaimed while a checkpoint owns its sequence', async () => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box)
    const checkpoints = dataSource.getRepository(BoxCheckpointState)
    await checkpoints.insert({ boxId: box.id, activeJobId: randomUUID(), sequence: 7 })
    await manager.submitMigrationJobs()
    expect(await jobs.countBy({ type: JobType.IMPORT_BOX })).toBe(0)
    expect(await migrations.findOneByOrFail({ boxId: box.id })).toMatchObject({
      runnerId: null,
      blockReason: 'Box has an active checkpoint job',
    })
    await checkpoints.update(box.id, { activeJobId: null })
    await manager.submitMigrationJobs()
    const job = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX })
    expect(job.getPayload().targetSequence).toBe(8)
  })

  it('pins retry to the same target, archive and sequence and rolls back after a user deletes the source', async () => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box)
    await manager.submitMigrationJobs()
    const first = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX })
    await jobs.update(first.id, { status: JobStatus.FAILED, completedAt: new Date() })
    await manager.submitMigrationJobs()
    await makeManager().submitMigrationJobs()
    const retry = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    expect(retry.runnerId).toBe(first.runnerId)
    expect(retry.getPayload()).toEqual(first.getPayload())
    await boxes.update(box.id, { runnerId: null, desiredState: BoxDesiredState.DESTROYED, state: BoxState.DESTROYED })
    const req = retry.getPayload()
    await jobs.update(retry.id, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify({
        operationId: req.operationId,
        targetSequence: req.targetSequence,
        nativeId: 'native',
      }),
    })
    await makeManager().submitMigrationJobs()
    expect((await boxes.findOneByOrFail({ id: box.id })).runnerId).toBeNull()
    await manager.submitRollbackJobs()
    const rollback = await jobs.findOneByOrFail({ type: JobType.ROLLBACK_IMPORT_BOX })
    expect(rollback.getPayload()).toEqual(req)
    await jobs.update(rollback.id, { status: JobStatus.COMPLETED, completedAt: new Date() })
    await manager.submitRollbackJobs()
    await manager.submitRollbackJobs()
    const cleanup = await jobs.findOneByOrFail({ type: JobType.ROLLBACK_EXPORT_BOX })
    expect(cleanup.runnerId).toBe(drainingRunnerId)
    expect(cleanup.getPayload().arcPath).toBe(req.archive.arcPath)
    await jobs.update(cleanup.id, { status: JobStatus.COMPLETED, completedAt: new Date() })
    await manager.submitRollbackJobs()
    await manager.submitRollbackJobs()
    expect(await migrations.findOneBy({ boxId: box.id })).toBeNull()
  })

  it('reclaims a persistently failing target before a fresh operation can select another runner', async () => {
    const box = await parked()
    const repo = new BoxRepository(dataSource, {} as any, {} as any)
    const runners = dataSource.getRepository(Runner)
    const alternative = '00000000-0000-4000-8000-00000000000c'
    const target = await runners.findOneByOrFail({ id: targetRunnerId })
    await runners.insert({ ...target, id: alternative, name: alternative, apiKey: alternative })
    const manager = makeManager()
    await exportBox(manager, box)
    const original = await migrations.findOneByOrFail({ boxId: box.id })
    // The stale-job timer has no Runner result. The next attempt must reconcile on B.
    const failedRestore = JSON.stringify({ operationId: original.operationId, targetSequence: 1, nativeId: '' })
    for (const resultMetadata of [failedRestore, failedRestore, null, failedRestore, failedRestore, failedRestore]) {
      await makeManager().submitMigrationJobs()
      const job = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
      expect(job.runnerId).toBe(targetRunnerId)
      expect(job.getPayload()).toMatchObject({ operationId: original.operationId, targetSequence: 1 })
      await jobs.update(job.id, {
        status: JobStatus.FAILED,
        completedAt: new Date(),
        errorMessage: resultMetadata ? 'no space left on device' : 'Job timed out',
        resultMetadata,
      })
      await manager.submitMigrationJobs()
    }
    expect(await migrations.findOneByOrFail({ boxId: box.id })).toMatchObject({
      state: BoxMigrationState.PENDING_ROLLBACK,
      runnerId: targetRunnerId,
    })
    for (const [type, runnerId] of [
      [JobType.ROLLBACK_IMPORT_BOX, targetRunnerId],
      [JobType.ROLLBACK_EXPORT_BOX, drainingRunnerId],
    ] as const) {
      await manager.submitRollbackJobs()
      const cleanup = await jobs.findOneByOrFail({ type, status: JobStatus.PENDING })
      expect(cleanup.runnerId).toBe(runnerId)
      expect(await repo.markParkedBoxesForExport([drainingRunnerId])).toBe(0)
      await jobs.update(cleanup.id, { status: JobStatus.COMPLETED, completedAt: new Date() })
      await manager.submitRollbackJobs()
    }
    await manager.submitRollbackJobs()
    expect((await boxes.findOneByOrFail({ id: box.id })).runnerId).toBe(drainingRunnerId)
    expect(await repo.markParkedBoxesForExport([drainingRunnerId])).toBe(1)
    await exportBox(manager, box)
    await makeManager().submitMigrationJobs()
    const next = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    expect(next.runnerId).toBe(alternative)
    expect(next.getPayload().operationId).not.toBe(original.operationId)
    expect(next.getPayload().targetSequence).toBe(2)
  })

  it('rolls back instead of retrying on a pinned runner that becomes unavailable', async () => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box)
    await manager.submitMigrationJobs()
    const first = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX })
    await jobs.update(first.id, { status: JobStatus.FAILED, completedAt: new Date() })
    await manager.submitMigrationJobs()
    await dataSource.getRepository(Runner).update(targetRunnerId, { unschedulable: true })
    await manager.submitMigrationJobs()
    expect(await jobs.countBy({ type: JobType.IMPORT_BOX })).toBe(1)
    expect(await migrations.findOneByOrFail({ boxId: box.id })).toMatchObject({
      state: BoxMigrationState.PENDING_ROLLBACK,
      runnerId: targetRunnerId,
    })
    await manager.submitRollbackJobs()
    expect((await jobs.findOneByOrFail({ type: JobType.ROLLBACK_IMPORT_BOX })).runnerId).toBe(targetRunnerId)
  })

  it('reclaims the pinned target when an import fails after drain cancellation', async () => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box)
    await manager.submitMigrationJobs()
    const first = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX })
    await dataSource.getRepository(Runner).update(drainingRunnerId, { draining: false })
    await jobs.update(first.id, { status: JobStatus.FAILED, completedAt: new Date() })
    await makeManager().submitMigrationJobs()
    await makeManager().submitMigrationJobs()
    expect(await jobs.countBy({ type: JobType.IMPORT_BOX })).toBe(1)
    expect((await boxes.findOneByOrFail({ id: box.id })).runnerId).toBe(drainingRunnerId)
    await manager.submitRollbackJobs()
    expect((await jobs.findOneByOrFail({ type: JobType.ROLLBACK_IMPORT_BOX })).runnerId).toBe(targetRunnerId)
  })

  it('keeps the import rejection visible while the candidate is being rolled back', async () => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box)
    await manager.submitMigrationJobs()
    const job = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX })
    const { operationId, targetSequence } = job.getPayload()
    await jobs.update(job.id, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify({ operationId, targetSequence: targetSequence + 1, nativeId: 'stale' }),
    })
    await manager.submitMigrationJobs()
    await manager.submitRollbackJobs()
    const rollback = await jobs.findOneByOrFail({ type: JobType.ROLLBACK_IMPORT_BOX })
    const status = await drainService().runnerService.drainStatus(drainingRunnerId)
    expect(status.boxes).toContainEqual({
      boxId: box.id,
      state: BoxMigrationState.PENDING_ROLLBACK,
      reason: 'Invalid migration import receipt',
    })
    await jobs.update(rollback.id, { status: JobStatus.COMPLETED, completedAt: new Date() })
    await manager.submitRollbackJobs()
    expect((await migrations.findOneByOrFail({ boxId: box.id })).blockReason).toBe('Invalid migration import receipt')
  })

  it.each(['pending', 'claimed'])('cancels drain with a %s export on a downgraded source', async (state) => {
    const box = await parked()
    const manager = makeManager()
    await manager.submitMigrationJobs()
    const job = await jobs.findOneByOrFail({ resourceId: box.id, type: JobType.EXPORT_BOX })
    if (state === 'claimed') await jobs.update(job.id, { status: JobStatus.IN_PROGRESS, startedAt: new Date() })
    await dataSource.getRepository(Runner).update(drainingRunnerId, { capabilities: [], draining: false })
    await manager.submitMigrationJobs()
    await manager.submitRollbackJobs()
    if (state === 'claimed') {
      expect((await jobs.findOneByOrFail({ id: job.id })).status).toBe(JobStatus.IN_PROGRESS)
      expect((await migrations.findOneByOrFail({ boxId: box.id })).activeJobId).toBe(job.id)
      return
    }
    expect(await jobs.findOneByOrFail({ id: job.id })).toMatchObject({ status: JobStatus.FAILED, startedAt: null })
    expect(await migrations.countBy({ boxId: box.id })).toBe(0)
    expect(await jobs.countBy({ type: JobType.ROLLBACK_EXPORT_BOX })).toBe(0)
    expect((await boxes.findOneByOrFail({ id: box.id })).runnerId).toBe(drainingRunnerId)
  })

  it('does not pin an Agent target whose approval expired while acquiring the Runner row', async () => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box, true)
    await manager.submitMigrationJobs()
    const probe = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX })
    await jobs.update(probe.id, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify({ agentsReady: true }),
    })
    const afterExpiry = Date.now() + 181_000
    const clock = jest.spyOn(Date, 'now')
    const listener = {
      listenTo: () => Runner,
      afterLoad: (runner: Runner, event: { queryRunner: { isTransactionActive: boolean } }) => {
        if (runner.id === targetRunnerId && event.queryRunner.isTransactionActive) clock.mockReturnValue(afterExpiry)
      },
    }
    dataSource.subscribers.push(listener)
    try {
      await manager.submitMigrationJobs()
      expect(Date.now()).toBe(afterExpiry)
    } finally {
      clock.mockRestore()
      dataSource.subscribers.splice(dataSource.subscribers.indexOf(listener), 1)
    }
    expect(await migrations.findOneByOrFail({ boxId: box.id })).toMatchObject({
      runnerId: null,
      targetSequence: 0,
      activeJobId: null,
    })
    expect(await jobs.countBy({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })).toBe(0)
  })

  it.each(['source', 'target', 'claimed'])(
    'expires only unclaimed probes after capability loss on %s',
    async (kind) => {
      const box = await running()
      await recordRun(box, 90)
      const service = drainService()
      await service.markBoxesOnDrainingRunners()
      if (kind !== 'source') {
        await confirmImage(box, 'required')
        await service.markBoxesOnDrainingRunners()
      }
      const probe = await jobs.findOneByOrFail({ resourceId: box.id, status: JobStatus.PENDING })
      expect(probe.type).toBe(kind === 'source' ? JobType.EXPORT_BOX : JobType.IMPORT_BOX)
      if (kind === 'claimed') await jobs.update(probe.id, { status: JobStatus.IN_PROGRESS, startedAt: new Date() })
      await dataSource.getRepository(Runner).update(probe.runnerId, { capabilities: [] })
      await dataSource.getRepository(Runner).update(drainingRunnerId, { draining: false })
      await expireMigrationProbes(dataSource)
      const updated = await jobs.findOneByOrFail({ id: probe.id })
      expect(updated.status).toBe(kind === 'claimed' ? JobStatus.IN_PROGRESS : JobStatus.FAILED)
      if (kind !== 'claimed') expect(updated.completedAt).toBeInstanceOf(Date)
    },
  )

  it('skips a busy Box during receipt replay and retries it on the next sweep', async () => {
    const box = await parked()
    const manager = makeManager()
    await manager.submitMigrationJobs()
    const job = await jobs.findOneByOrFail({ type: JobType.EXPORT_BOX, resourceId: box.id })
    await jobs.update(job.id, { status: JobStatus.FAILED, completedAt: new Date() })
    const handle = BoxMigrationJobReceiver.prototype.handleJobCompletion
    const replay = jest.spyOn(BoxMigrationJobReceiver.prototype, 'handleJobCompletion')
    replay.mockImplementationOnce(async function (this: BoxMigrationJobReceiver, ...args) {
      await whileBoxBusy(box.id, () => handle.apply(this, args))
    })
    try {
      await manager.submitMigrationJobs()
      expect(replay).toHaveBeenCalledTimes(1)
      expect((await migrations.findOneByOrFail({ boxId: box.id })).activeJobId).toBe(job.id)
    } finally {
      replay.mockRestore()
    }
    await manager.submitMigrationJobs()
    expect((await migrations.findOneByOrFail({ boxId: box.id })).state).toBe(BoxMigrationState.PENDING_ROLLBACK)
  })

  it('releases an unclaimed first import after the target loses migration capability', async () => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box)
    await manager.submitMigrationJobs()
    const first = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    await dataSource.getRepository(Runner).update(targetRunnerId, { capabilities: [] })
    await dataSource.getRepository(Runner).update(drainingRunnerId, { draining: false })
    await manager.submitMigrationJobs()
    expect(await jobs.findOneByOrFail({ id: first.id })).toMatchObject({ status: JobStatus.FAILED, startedAt: null })
    expect(await migrations.findOneByOrFail({ boxId: box.id })).toMatchObject({
      runnerId: null,
      activeJobId: null,
      state: BoxMigrationState.PENDING_ROLLBACK,
    })
    await manager.submitRollbackJobs()
    expect(await jobs.countBy({ type: JobType.ROLLBACK_IMPORT_BOX })).toBe(0)
    expect(await jobs.countBy({ type: JobType.ROLLBACK_EXPORT_BOX })).toBe(1)
  })

  it.each(['claimed', 'retry'])('keeps the target of a %s import that could have committed', async (state) => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box)
    await manager.submitMigrationJobs()
    const first = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    if (state === 'retry') {
      await jobs.update(first.id, { status: JobStatus.FAILED, startedAt: new Date(), completedAt: new Date() })
      await manager.submitMigrationJobs()
      await manager.submitMigrationJobs()
    } else {
      await jobs.update(first.id, { status: JobStatus.IN_PROGRESS, startedAt: new Date() })
    }
    await dataSource.getRepository(Runner).update(targetRunnerId, { capabilities: [] })
    await manager.submitMigrationJobs()
    const row = await migrations.findOneByOrFail({ boxId: box.id })
    expect(row.runnerId).toBe(targetRunnerId)
    expect(row.activeJobId).toBeTruthy()
    expect((await jobs.findOneByOrFail({ id: row.activeJobId })).status).toBe(
      state === 'retry' ? JobStatus.PENDING : JobStatus.IN_PROGRESS,
    )
  })

  it('keeps the assignment when the poll claims the import after the worker reads it', async () => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box)
    await manager.submitMigrationJobs()
    const first = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    await dataSource.getRepository(Runner).update(targetRunnerId, { capabilities: [] })
    const listener = {
      listenTo: () => Job,
      afterLoad: async (job: Job) => {
        if (job.id === first.id && job.status === JobStatus.PENDING) {
          await observer.query(
            `UPDATE job SET status = 'IN_PROGRESS', "startedAt" = now() WHERE id = $1 AND status = 'PENDING'`,
            [first.id],
          )
        }
      },
    }
    dataSource.subscribers.push(listener)
    try {
      await manager.submitMigrationJobs()
    } finally {
      dataSource.subscribers.splice(dataSource.subscribers.indexOf(listener), 1)
    }
    expect((await jobs.findOneByOrFail({ id: first.id })).status).toBe(JobStatus.IN_PROGRESS)
    expect(await migrations.findOneByOrFail({ boxId: box.id })).toMatchObject({
      runnerId: targetRunnerId,
      activeJobId: first.id,
    })
  })

  function decommissionService() {
    return Object.assign(drainService().runnerService, {
      redisLockProvider: { lock: async () => true, unlock: jest.fn() },
      redis: { get: async () => '2', del: jest.fn(), set: jest.fn() },
      logger: { log: jest.fn(), debug: jest.fn(), error: jest.fn(), warn: jest.fn() },
      invalidateRunnerCache: jest.fn(),
      boxRepository: boxes,
    })
  }

  it.each(['retired', 'missing'])('expires an image probe on a %s source after its last Box leaves', async (kind) => {
    const box = await running()
    await recordRun(box, 90)
    await drainService().markBoxesOnDrainingRunners()
    const probe = await jobs.findOneByOrFail({ type: JobType.EXPORT_BOX, resourceId: box.id })
    expect(probe.getPayload()?.checkImageAt).toBeTruthy()
    await boxes.update(box.id, { state: BoxState.DESTROYED, runnerId: null })
    const runners = dataSource.getRepository(Runner)
    if (kind === 'missing') await runners.delete(drainingRunnerId)
    const service = decommissionService()
    await service.handleCheckDecommissionRunners()
    if (kind === 'retired')
      expect((await runners.findOneByOrFail({ id: drainingRunnerId })).state).toBe(RunnerState.DECOMMISSIONED)
    await service.handleCheckDecommissionRunners()
    expect(await migrations.count()).toBe(0)
    expect(await jobs.findOneByOrFail({ id: probe.id })).toMatchObject({
      status: JobStatus.FAILED,
      startedAt: null,
      completedAt: expect.any(Date),
    })
  })

  it('explains a lost capture capability and resumes the same pending job', async () => {
    const box = await parked()
    const manager = makeManager()
    await manager.submitMigrationJobs()
    const capture = await jobs.findOneByOrFail({ type: JobType.EXPORT_BOX, resourceId: box.id })
    const runners = dataSource.getRepository(Runner)
    const service = drainService().runnerService
    await runners.update(drainingRunnerId, { capabilities: [] })
    await expireMigrationProbes(dataSource)
    await manager.submitMigrationJobs()
    expect((await service.drainStatus(drainingRunnerId)).boxes).toContainEqual({
      boxId: box.id,
      state: BoxMigrationState.PENDING_EXPORT,
      reason: 'Source runner cannot capture a migration',
    })
    await runners.update(drainingRunnerId, { capabilities: ['checkpoint-migration-v2'] })
    await manager.submitMigrationJobs()
    expect((await service.drainStatus(drainingRunnerId)).boxes[0].reason).toBeNull()
    expect(await jobs.count()).toBe(1)
    expect(await jobs.findOneByOrFail({ id: capture.id })).toMatchObject({ status: JobStatus.PENDING, startedAt: null })
    await runners.update(drainingRunnerId, { draining: false, capabilities: [] })
    await manager.submitMigrationJobs()
    expect(await migrations.count()).toBe(0)
    expect((await jobs.findOneByOrFail({ id: capture.id })).status).toBe(JobStatus.FAILED)
  })

  it.each(['source', 'target'])('defers a blocked %s before picking candidates or touching the row', async (side) => {
    const box = await parked()
    const manager = makeManager()
    if (side === 'source') {
      await dataSource.query(`UPDATE box SET volumes = $1 WHERE id = $2`, [
        JSON.stringify([{ volumeId: 'data', mountPath: '/data' }]),
        box.id,
      ])
    } else {
      await exportBox(manager, box)
      await dataSource.getRepository(Runner).update(targetRunnerId, { draining: true })
    }
    await manager.submitMigrationJobs()
    const blocked = await migrations.findOneByOrFail({ boxId: box.id })
    expect(blocked.blockReason).toMatch(side === 'source' ? /volume/ : /target/)
    const recent = new Date(Date.now() - 30_000)
    await migrations.update(box.id, { checkedAt: recent })
    const find = jest.spyOn(manager['runnerService'], 'findAvailableRunners')
    await manager.submitMigrationJobs()
    expect(find).not.toHaveBeenCalled()
    expect((await migrations.findOneByOrFail({ boxId: box.id })).checkedAt).toEqual(recent)
    await migrations.update(box.id, { checkedAt: new Date(Date.now() - 61_000) })
    await manager.submitMigrationJobs()
    expect((await migrations.findOneByOrFail({ boxId: box.id })).checkedAt.getTime()).toBeGreaterThan(recent.getTime())
    if (side === 'target') expect(find).toHaveBeenCalledTimes(1)
  })

  it('does not touch a blocked import twice when two replicas scan the same window', async () => {
    const box = await parked()
    const delayed = makeManager()
    await exportBox(delayed, box)
    await dataSource.getRepository(Runner).update(targetRunnerId, { draining: true })
    await migrations.update(box.id, { checkedAt: new Date(0) })
    const other = makeManager()
    const selection = jest.spyOn(delayed['runnerService'], 'findAvailableRunners').mockImplementationOnce(async () => {
      await other.submitMigrationJobs()
      return []
    })
    const queries = jest.spyOn(dataSource.logger, 'logQuery')
    try {
      await delayed.submitMigrationJobs()
      expect(selection).toHaveBeenCalledTimes(1)
      const writes = queries.mock.calls.filter(([sql]) => /^UPDATE .*"box_migration" SET/.test(sql))
      expect(writes).toHaveLength(1)
      expect((await migrations.findOneByOrFail({ boxId: box.id })).blockReason).toBe('No compatible target runner')
    } finally {
      queries.mockRestore()
    }
  })

  it.each(['image', 'agent'])(
    'waits five minutes after a failed %s probe, then prunes only its old result',
    async (kind) => {
      const box = await running()
      await recordRun(box, 90)
      const service = drainService()
      const scan = () => service.markBoxesOnDrainingRunners()
      await scan()
      if (kind === 'agent') {
        await confirmImage(box, 'required')
        await scan()
      }
      const probe = await jobs.findOneByOrFail({ resourceId: box.id, status: JobStatus.PENDING })
      await jobs.update(probe.id, {
        status: JobStatus.FAILED,
        startedAt: new Date(Date.now() - 250_000),
        completedAt: new Date(Date.now() - 240_000),
      })
      await scan()
      expect(await jobs.countBy({ resourceId: box.id, status: JobStatus.PENDING })).toBe(0)
      expect((await service.runnerService.drainStatus(drainingRunnerId)).boxes[0].reason).toMatch(/retry/)
      await jobs.update(probe.id, { completedAt: new Date(Date.now() - 301_000) })
      await scan()
      expect(await jobs.countBy({ resourceId: box.id, type: probe.type, status: JobStatus.PENDING })).toBe(1)
      expect(await jobs.findOneBy({ id: probe.id })).toBeNull()
      if (kind === 'agent')
        expect(await jobs.countBy({ type: JobType.EXPORT_BOX, status: JobStatus.COMPLETED })).toBe(1)
      expect((await boxes.findOneByOrFail({ id: box.id })).state).toBe(BoxState.STARTED)
    },
  )

  it('discards obsolete Agent checks while keeping the actual archive and restore jobs', async () => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box, true)
    await manager.submitMigrationJobs()
    const probe = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    const claimed = new Job({
      ...probe,
      id: randomUUID(),
      runnerId: randomUUID(),
      status: JobStatus.IN_PROGRESS,
      startedAt: new Date(),
    })
    await jobs.insert(claimed)
    await jobs.update(probe.id, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify({ agentsReady: true }),
    })
    await manager.submitMigrationJobs()
    expect((await jobs.findOneByOrFail({ id: claimed.id })).status).toBe(JobStatus.IN_PROGRESS)
    const restore = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    expect(restore.getPayload().operationId).toBeTruthy()
    expect(await jobs.findOneBy({ id: probe.id })).toBeNull()
    expect(await jobs.countBy({ type: JobType.EXPORT_BOX, status: JobStatus.COMPLETED })).toBe(1)
  })

  function startReconciler() {
    const run = jest.fn().mockResolvedValue(DONT_SYNC_AGAIN)
    const locks = { lock: async () => true, releaseLease: jest.fn() }
    const unused = {} as never
    const manager = new BoxManager(
      repository(),
      unused,
      unused,
      locks as never,
      { run } as never,
      unused,
      unused,
      unused,
      unused,
    )
    return { run, sync: (id: string) => manager.syncInstanceState(id) }
  }

  it.each([JobType.EXPORT_BOX, JobType.IMPORT_BOX])(
    'retires an unclaimed %s after a source start supersedes the migration',
    async (type) => {
      const box = await parked()
      const manager = makeManager()
      if (type === JobType.IMPORT_BOX) await exportBox(manager, box)
      await manager.submitMigrationJobs()
      const job = await jobs.findOneByOrFail({ resourceId: box.id, type, status: JobStatus.PENDING })
      await boxes.update(box.id, { pending: true, desiredState: BoxDesiredState.STARTED })
      await manager.submitMigrationJobs()
      expect(await jobs.findOneByOrFail({ id: job.id })).toMatchObject({ status: JobStatus.FAILED, startedAt: null })
      if (type === JobType.EXPORT_BOX) {
        expect(await migrations.findOneBy({ boxId: box.id })).toBeNull()
      } else {
        expect(await migrations.findOneByOrFail({ boxId: box.id })).toMatchObject({
          state: BoxMigrationState.PENDING_ROLLBACK,
          runnerId: null,
          activeJobId: null,
        })
      }
      await manager.submitRollbackJobs()
      expect(await jobs.countBy({ type: JobType.ROLLBACK_IMPORT_BOX })).toBe(0)
      expect(await jobs.countBy({ type: JobType.ROLLBACK_EXPORT_BOX })).toBe(type === JobType.IMPORT_BOX ? 1 : 0)
    },
  )

  it('authorizes only the current source start to supersede its captured disk', async () => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box)
    const migration = await migrations.findOneByOrFail({ boxId: box.id })
    const job = new Job({
      type: JobType.START_BOX,
      status: JobStatus.IN_PROGRESS,
      runnerId: drainingRunnerId,
      resourceType: ResourceType.BOX,
      resourceId: box.id,
      startedAt: new Date(),
      payload: JSON.stringify({ metadata: {} }),
    })
    await jobs.insert(job)
    const caller = { runnerId: drainingRunnerId } as RunnerContext
    const controller = new JobController(makeJobService())
    const lookup = () => controller.getJob(caller, job.id, 'checkpoint-migration-v2,migration-start')
    await expect(lookup()).rejects.toMatchObject({ status: 404 })
    await boxes.update(box.id, { pending: true, desiredState: BoxDesiredState.STARTED })
    const key = migration.operationId + ':' + migration.exportJobId
    await expect(lookup()).resolves.toMatchObject({ payload: JSON.stringify({ migrationKey: key }) })
    expect((await controller.getJob(caller, job.id)).payload).toEqual(job.payload)
    await boxes.update(box.id, { state: BoxState.STARTING })
    await expect(lookup()).resolves.toMatchObject({ payload: JSON.stringify({ migrationKey: key }) })
    await expect(
      controller.getJob({ runnerId: targetRunnerId } as RunnerContext, job.id, 'migration-start'),
    ).rejects.toMatchObject({ status: 404 })
    await boxes.update(box.id, { runnerId: targetRunnerId })
    await expect(lookup()).rejects.toMatchObject({ status: 404 })
    await boxes.update(box.id, { runnerId: drainingRunnerId })
    await jobs.update(job.id, { status: JobStatus.FAILED, completedAt: new Date() })
    await expect(lookup()).rejects.toMatchObject({ status: 404 })
  })

  it('dispatches a proxy wake before source rollback after drain cancellation', async () => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box)
    await dataSource.getRepository(Runner).update(drainingRunnerId, { draining: false })
    const wake = await repository().conditionalStartForProxy(box.id, organizationId)
    expect(wake).toMatchObject({ pending: true, desiredState: BoxDesiredState.STARTED })
    const start = startReconciler()
    await start.sync(box.id)
    expect(start.run).toHaveBeenCalledTimes(1)
    expect(start.run.mock.calls[0][0].runnerId).toBe(drainingRunnerId)
    await manager.submitMigrationJobs()
    for (const status of [JobStatus.FAILED, JobStatus.COMPLETED]) {
      await manager.submitRollbackJobs()
      const undo = await jobs.findOneByOrFail({ type: JobType.ROLLBACK_EXPORT_BOX, status: JobStatus.PENDING })
      await jobs.update(undo.id, { status, completedAt: new Date() })
      await manager.submitRollbackJobs()
    }
    expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({
      runnerId: drainingRunnerId,
      desiredState: BoxDesiredState.STARTED,
      pending: true,
    })
  })

  it('starts on A while draining and rolls back a late successful import on B', async () => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box)
    await manager.submitMigrationJobs()
    const job = await jobs.findOneByOrFail({ resourceId: box.id, type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    expect(job.runnerId).toBe(targetRunnerId)
    await jobs.update(job.id, { status: JobStatus.IN_PROGRESS, startedAt: new Date() })
    const started = await repository().updateWhere(box.id, {
      updateData: { pending: true, desiredState: BoxDesiredState.STARTED },
      whereCondition: { state: BoxState.STOPPED, pending: false, runnerId: drainingRunnerId },
    })
    expect(started.updatedAt.getTime()).toBeGreaterThan(box.updatedAt.getTime())
    const source = {
      runnerId: drainingRunnerId,
      desiredState: BoxDesiredState.STARTED,
      pending: true,
      updatedAt: started.updatedAt,
    }
    expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject(source)
    const start = startReconciler()
    await start.sync(box.id)
    expect(start.run).toHaveBeenCalledTimes(1)
    const { operationId, targetSequence } = job.getPayload()
    expect(operationId).toBeTruthy()
    expect(targetSequence).toBeGreaterThan(0)
    await jobs.update(job.id, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify({ operationId, targetSequence, nativeId: 'native-B' }),
    })
    await manager.submitMigrationJobs()
    expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject(source)
    expect(await migrations.findOneByOrFail({ boxId: box.id })).toMatchObject({
      state: BoxMigrationState.PENDING_ROLLBACK,
      runnerId: targetRunnerId,
    })
    for (const [type, runnerId] of [
      [JobType.ROLLBACK_IMPORT_BOX, targetRunnerId],
      [JobType.ROLLBACK_EXPORT_BOX, drainingRunnerId],
    ] as const) {
      await manager.submitRollbackJobs()
      const undo = await jobs.findOneByOrFail({ type, resourceId: box.id, status: JobStatus.PENDING })
      expect(undo.runnerId).toEqual(runnerId)
      await jobs.update(undo.id, { status: JobStatus.COMPLETED, completedAt: new Date() })
      await manager.submitRollbackJobs()
    }
    await manager.submitRollbackJobs()
    expect(await migrations.findOneBy({ boxId: box.id })).toBeNull()
    expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject(source)
  })

  it('keeps an actual capture out of probe expiry', async () => {
    const box = await parked()
    await makeManager().submitMigrationJobs()
    await dataSource.getRepository(Runner).update(drainingRunnerId, { capabilities: [] })
    await expireMigrationProbes(dataSource)
    expect(await jobs.findOneByOrFail({ type: JobType.EXPORT_BOX, resourceId: box.id })).toMatchObject({
      status: JobStatus.PENDING,
      startedAt: null,
    })
  })

  it.each(['source', 'target', 'completed'])('rechecks a %s migration before decommissioning', async (kind) => {
    const box = await parked()
    await boxes.update(box.id, { runnerId: null })
    await migrations.update(box.id, {
      runnerId: targetRunnerId,
      state: kind === 'completed' ? BoxMigrationState.COMPLETED : BoxMigrationState.PENDING_DISCARD_EXPORTED,
    })
    const runners = dataSource.getRepository(Runner)
    const id = kind === 'target' ? targetRunnerId : drainingRunnerId
    await runners.update(id, { draining: true })
    await decommissionService().handleCheckDecommissionRunners()
    expect((await runners.findOneByOrFail({ id })).state).toBe(
      kind === 'completed' ? RunnerState.DECOMMISSIONED : RunnerState.READY,
    )
  })

  it.each(['before', 'after'])('expires an unclaimed Agent probe queued %s retirement', async (when) => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box, true)
    await manager.submitMigrationJobs()
    const probe = await jobs.findOneByOrFail({ type: JobType.IMPORT_BOX, status: JobStatus.PENDING })
    expect(probe.getPayload().checkAgentsFor).toBeTruthy()
    if (when === 'after') await jobs.delete(probe.id)
    await dataSource.getRepository(Runner).update(drainingRunnerId, { draining: false })
    await dataSource.getRepository(Runner).update(targetRunnerId, { draining: true })
    const service = decommissionService()
    await service.handleCheckDecommissionRunners()
    expect((await dataSource.getRepository(Runner).findOneByOrFail({ id: targetRunnerId })).state).toBe(
      RunnerState.DECOMMISSIONED,
    )
    if (when === 'after') {
      await jobs.insert(probe)
      await service.handleCheckDecommissionRunners()
    }
    expect(await jobs.findOneByOrFail({ id: probe.id })).toMatchObject({ status: JobStatus.FAILED, startedAt: null })
  })

  async function whileBoxBusy(id: string, check: () => Promise<void>) {
    const busy = observer.query(
      `UPDATE box SET "updatedAt" = "updatedAt" WHERE id = $1 RETURNING pg_sleep(2) /* hold-busy-box */`,
      [id],
    )
    try {
      const until = Date.now() + 1500
      while (true) {
        const sleeping = await dataSource.query(
          `SELECT 1 FROM pg_stat_activity WHERE wait_event = 'PgSleep' AND query LIKE '%hold-busy-box%'`,
        )
        if (sleeping.length) break
        if (Date.now() >= until) throw new Error('Box update never reached the hold point')
        await new Promise((resolve) => setTimeout(resolve, 10))
      }
      await check()
    } finally {
      await busy
    }
  }

  it('skips a busy Box and retries it on the next sweep', async () => {
    const first = await parked('busy')
    const second = await parked('available')
    await migrations.update(first.id, { checkedAt: new Date(0) })
    const manager = makeManager()
    await whileBoxBusy(first.id, async () => {
      await manager.submitMigrationJobs()
      expect(await jobs.countBy({ resourceId: second.id })).toBe(1)
      expect(await jobs.countBy({ resourceId: first.id })).toBe(0)
    })
    await manager.submitMigrationJobs()
    expect(await jobs.countBy({ resourceId: first.id })).toBe(1)
  })

  it('cancelling before dispatch reclaims the archive without issuing an import', async () => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box)
    await dataSource.getRepository(Runner).update(drainingRunnerId, { draining: false })
    await manager.submitMigrationJobs()
    expect(await jobs.countBy({ type: JobType.IMPORT_BOX })).toBe(0)
    const migration = await migrations.findOneByOrFail({ boxId: box.id })
    expect(migration.state).toBe(BoxMigrationState.PENDING_ROLLBACK)
    await manager.submitRollbackJobs()
    const cleanup = await jobs.findOneByOrFail({ type: JobType.ROLLBACK_EXPORT_BOX, resourceId: box.id })
    expect(cleanup.runnerId).toBe(drainingRunnerId)
    expect(cleanup.getPayload()).toEqual({
      checkpointId: migration.operationId,
      exportJobId: migration.exportJobId,
      sourceBoxId: box.id,
      arcPath: migration.arcPath,
      kind: 'disk',
    })
    await jobs.update(cleanup.id, { status: JobStatus.COMPLETED, completedAt: new Date() })
    await manager.submitRollbackJobs()
    await manager.submitRollbackJobs()
    expect(await migrations.findOneBy({ boxId: box.id })).toBeNull()
  })
})
