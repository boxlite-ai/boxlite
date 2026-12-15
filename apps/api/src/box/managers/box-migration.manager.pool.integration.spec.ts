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
import { Runner } from '../entities/runner.entity'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { RunnerState } from '../enums/runner-state.enum'
import { JobStatus } from '../enums/job-status.enum'
import { BoxMigrationJobReceiver } from '../services/box-migration-job-receiver.service'
import { BoxRepository } from '../repositories/box.repository'
import { JobService } from '../services/job.service'
import { Job } from '../entities/job.entity'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxMigrationState } from '../enums/box-migration-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { JobType } from '../enums/job-type.enum'
import { BoxMigrationManager } from './box-migration.manager'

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
      entities: [Box, BoxLastActivity, BoxMigration, Job, Runner, BoxCheckpointState],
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
    boxes = dataSource.getRepository(Box)
    migrations = dataSource.getRepository(BoxMigration)
    jobs = dataSource.getRepository(Job)
    observer = await new DataSource({ ...dataSource.options, entities: [] } as any).initialize()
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
        capabilities: ['checkpoint-migration'],
      })
      await dataSource.getRepository(Runner).insert(runner)
    }
    await dataSource.getRepository(Job).createQueryBuilder().delete().execute()
    await dataSource.query(`DELETE FROM "${schemaName}"."box_migration"`)
    await dataSource.query(`DELETE FROM "${schemaName}"."box_last_activity"`)
    await dataSource.query(`DELETE FROM "${schemaName}"."box"`)
  })

  /** A parked box with a migration already waiting to be imported. */
  async function parked(): Promise<Box> {
    const box = new Box('us', 'pool-import')
    box.organizationId = organizationId
    box.osUser = 'boxlite'
    box.runnerId = drainingRunnerId
    box.state = BoxState.STOPPED
    box.desiredState = BoxDesiredState.STOPPED
    box.pending = false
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
  function makeManager(): BoxMigrationManager {
    const runnerService = {
      findAvailableRunners: async () =>
        dataSource.getRepository(Runner).find({ where: { draining: false }, order: { id: 'ASC' } }),
    } as any
    const jobService = new JobService(
      jobs,
      { find: async () => [] } as any,
      {
        lpush: async (_queue: string, id: string) => {
          const [row] = await observer.query('SELECT EXISTS (SELECT 1 FROM job WHERE id=$1) AS visible', [id])
          notifications.push(row.visible)
        },
      } as any,
      {} as any,
    )
    const configService = { get: () => 'gs://test-bucket/checkpoints/' } as any
    const receiver = new BoxMigrationJobReceiver(dataSource, { invalidateAndWait: jest.fn() } as any)
    return new BoxMigrationManager(dataSource, runnerService, jobService, receiver, configService)
  }

  async function exportBox(manager: BoxMigrationManager, box: Box) {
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
      }),
    })
    await manager.submitMigrationJobs()
  }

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

  it('cancelling before dispatch reclaims the archive without issuing an import', async () => {
    const box = await parked()
    const manager = makeManager()
    await exportBox(manager, box)
    await dataSource.getRepository(Runner).update(drainingRunnerId, { draining: false })
    await manager.submitMigrationJobs()
    expect(await jobs.countBy({ type: JobType.IMPORT_BOX })).toBe(0)
    expect((await migrations.findOneByOrFail({ boxId: box.id })).state).toBe(BoxMigrationState.PENDING_ROLLBACK)
  })
})
