/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { randomUUID } from 'node:crypto'
import { setTimeout as delay } from 'node:timers/promises'
import { DataSource, Repository } from 'typeorm'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { Box } from '../entities/box.entity'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxConflictError } from '../errors/box-conflict.error'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { Job } from '../entities/job.entity'
import { BoxRepository } from '../repositories/box.repository'
import { BOX_MONOTONIC_UPDATED_AT_SQL } from '../utils/box-monotonic-updated-at'
import { JobService } from './job.service'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schemaName = `job_claim_${process.pid}_${randomUUID().replaceAll('-', '')}`
const firstJobId = '00000000-0000-4000-8000-000000000001'
const secondJobId = '00000000-0000-4000-8000-000000000002'
const rejectedJobId = '00000000-0000-4000-8000-000000000003'
const rejectConstraint = 'reject_one_in_progress_job'
const fenceRunnerId = '00000000-0000-4000-8000-0000000000ee'

function claimPendingJobs(service: JobService, runnerId: string, limit: number, declaredCapabilities?: string[]) {
  return (service as any).claimPendingJobs(runnerId, limit, declaredCapabilities) as Promise<
    Array<{ id: string; status: JobStatus }>
  >
}

function pendingJob(id: string, resourceId: string, createdAt: Date): Job {
  const job = new Job({
    id,
    type: JobType.CREATE_BOX,
    runnerId: 'runner-claim-integration',
    resourceType: ResourceType.BOX,
    resourceId,
  })
  job.createdAt = createdAt
  job.updatedAt = createdAt
  return job
}

describeIfDatabase('JobService.claimPendingJobs (integration, real Postgres)', () => {
  let dataSource: DataSource
  let repository: Repository<Job>
  let boxRepository: Repository<Box>
  let service: JobService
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
      entities: [Job, Box, BoxLastActivity, BoxCheckpointState],
      namingStrategy: new CustomNamingStrategy(),
      entitySkipConstructor: true,
      synchronize: false,
      extra: { options: `-c search_path=${schemaName},public` },
    }).initialize()

    await dataSource.query(`CREATE SCHEMA "${schemaName}"`)
    ownsSchema = true
    await dataSource.synchronize()
    repository = dataSource.getRepository(Job)
    boxRepository = dataSource.getRepository(Box)
    service = new JobService(repository, boxRepository, { lpush: jest.fn().mockResolvedValue(1) } as any, {} as any)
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
    await repository.clear()
  })

  afterEach(async () => {
    await dataSource.query(`ALTER TABLE "${schemaName}"."job" DROP CONSTRAINT IF EXISTS "${rejectConstraint}"`)
  })

  async function committedBox(name: string, overrides: Partial<Box> = {}): Promise<Box> {
    const box = new Box('us', name)
    box.id = randomUUID().replaceAll('-', '').slice(0, 12)
    box.organizationId = '00000000-0000-4000-8000-0000000000ff'
    box.runnerId = fenceRunnerId
    box.osUser = 'boxlite'
    box.state = BoxState.UNKNOWN
    box.desiredState = BoxDesiredState.STARTED
    box.pending = true
    box.creationAdmission = BoxCreationAdmission.ADMITTED
    Object.assign(box, overrides)
    await boxRepository.insert(box)
    return boxRepository.findOneByOrFail({ id: box.id })
  }

  // A speculative first dispatch snapshots the Box while its admission is
  // still pending: the shape the relaxed fence branch is scoped to.
  async function pendingBox(name: string): Promise<Box> {
    return committedBox(name, { creationAdmission: BoxCreationAdmission.PENDING })
  }

  it('claims a persisted job without reconstructing the returned database row', async () => {
    const createdAt = new Date('2026-08-10T10:00:00.000Z')
    await repository.insert(pendingJob(firstJobId, 'box-claim-success', createdAt))

    const claimed = await claimPendingJobs(service, 'runner-claim-integration', 10)

    expect(claimed).toEqual([expect.objectContaining({ id: firstJobId, status: JobStatus.IN_PROGRESS })])
    expect(await repository.findOneByOrFail({ id: firstJobId })).toEqual(
      expect.objectContaining({ status: JobStatus.IN_PROGRESS, startedAt: expect.any(Date) }),
    )
  })

  // The mount-options classification queries the persisted volumes with a
  // real TypeORM query: a where-clause on the transient
  // `requiresVolumeMountOptions` marker throws EntityPropertyNotFoundError
  // and would leave every BOX job pending, so this case runs the gating end
  // to end against Postgres.
  it('keeps a read-only box pending for a poll without the capability and claims it for one that declares it', async () => {
    const box = new Box('us', 'readonly-gated')
    box.id = 'roboxgate001'
    box.organizationId = '00000000-0000-4000-8000-0000000000ff'
    box.osUser = 'boxlite'
    box.volumes = [{ volumeId: 'vol-1', mountPath: '/data', readOnly: true }]
    await boxRepository.insert(box)
    const createdAt = new Date('2026-08-11T08:00:00.000Z')
    await repository.insert(pendingJob(firstJobId, box.id, createdAt))

    const heldBack = await claimPendingJobs(service, 'runner-claim-integration', 10)
    expect(heldBack).toEqual([])
    expect(await repository.findOneByOrFail({ id: firstJobId })).toMatchObject({ status: JobStatus.PENDING })

    const claimed = await claimPendingJobs(service, 'runner-claim-integration', 10, ['volume-mount-options'])
    expect(claimed.map((job) => job.id)).toEqual([firstJobId])
    expect(await repository.findOneByOrFail({ id: firstJobId })).toMatchObject({ status: JobStatus.IN_PROGRESS })
  })

  it('leaves the whole selected batch pending when one claim update is rejected', async () => {
    await repository.insert([
      pendingJob(firstJobId, 'box-claim-first', new Date('2026-08-10T10:00:00.000Z')),
      pendingJob(rejectedJobId, 'box-claim-rejected', new Date('2026-08-10T10:00:01.000Z')),
      pendingJob(secondJobId, 'box-not-selected', new Date('2026-08-10T10:00:02.000Z')),
    ])
    await dataSource.query(
      `ALTER TABLE "${schemaName}"."job" ADD CONSTRAINT "${rejectConstraint}" CHECK ("id" <> '${rejectedJobId}' OR "status" <> '${JobStatus.IN_PROGRESS}')`,
    )

    await expect(claimPendingJobs(service, 'runner-claim-integration', 2)).rejects.toThrow()

    const selected = await repository.find({
      where: [{ id: firstJobId }, { id: rejectedJobId }],
      order: { createdAt: 'ASC' },
    })
    expect(selected.map((job) => job.status)).toEqual([JobStatus.PENDING, JobStatus.PENDING])
  })

  it.each([false, true])('inserts a direct=%s CREATE_BOX job at a microsecond committed snapshot', async (direct) => {
    const box = await committedBox(`fenced-${direct}`)
    await dataSource.query(`UPDATE box SET "updatedAt" = '2026-08-10 10:00:00.123456+00' WHERE id = $1`, [box.id])
    const snapshot = await boxRepository.findOneByOrFail({ id: box.id })
    expect(snapshot.updatedAt.toISOString()).toBe('2026-08-10T10:00:00.123Z')

    const job = await service.createJob(null, JobType.CREATE_BOX, box.runnerId, ResourceType.BOX, box.id, undefined, {
      direct,
      boxSnapshot: snapshot,
    })

    expect(job.id).toBeDefined()
    expect(job.status).toBe(direct ? JobStatus.IN_PROGRESS : JobStatus.PENDING)
    expect(await repository.findOneByOrFail({ id: job.id })).toMatchObject({
      directDispatching: direct,
      status: direct ? JobStatus.IN_PROGRESS : JobStatus.PENDING,
    })
  })

  it('fences a DESTROY_BOX job with the same committed Box snapshot', async () => {
    const box = await committedBox('fenced-destroy', {
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.DESTROYED,
    })
    const snapshot = await boxRepository.findOneByOrFail({ id: box.id })

    const job = await service.createJob(null, JobType.DESTROY_BOX, box.runnerId, ResourceType.BOX, box.id, undefined, {
      boxSnapshot: snapshot,
    })

    expect(await repository.findOneByOrFail({ id: job.id })).toMatchObject({
      type: JobType.DESTROY_BOX,
      status: JobStatus.PENDING,
    })
  })

  it('rejects a newer Box version even when the lifecycle fields still match', async () => {
    const box = await committedBox('fenced-version')
    await dataSource.query(`UPDATE box SET "updatedAt" = '2026-08-10 10:00:00.123456+00' WHERE id = $1`, [box.id])
    const snapshot = await boxRepository.findOneByOrFail({ id: box.id })
    await dataSource.query(`UPDATE box SET "updatedAt" = '2026-08-10 10:00:00.124456+00' WHERE id = $1`, [box.id])

    await expect(
      service.createJob(null, JobType.CREATE_BOX, box.runnerId, ResourceType.BOX, box.id, undefined, {
        direct: true,
        boxSnapshot: snapshot,
      }),
    ).rejects.toBeInstanceOf(BoxConflictError)

    expect(await repository.count()).toBe(0)
  })

  it('rejects a superseded snapshot and rolls back the enclosing transaction', async () => {
    const box = await committedBox('fenced-stale')
    const snapshot = await boxRepository.findOneByOrFail({ id: box.id })
    await boxRepository.update(box.id, { state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED })
    // A valid sibling commit inside the same transaction is the rollback
    // proof: the fenced insert below throws, and only a real rollback keeps
    // the sibling's job out of the table (a transaction that survived would
    // leave the count at 1).
    const sibling = await committedBox('fenced-stale-sibling')
    const siblingSnapshot = await boxRepository.findOneByOrFail({ id: sibling.id })

    await expect(
      dataSource.transaction(async (manager) => {
        await service.createJob(
          manager,
          JobType.CREATE_BOX,
          sibling.runnerId,
          ResourceType.BOX,
          sibling.id,
          undefined,
          {
            direct: true,
            boxSnapshot: siblingSnapshot,
          },
        )
        await service.createJob(manager, JobType.CREATE_BOX, box.runnerId, ResourceType.BOX, box.id, undefined, {
          direct: true,
          boxSnapshot: snapshot,
        })
      }),
    ).rejects.toBeInstanceOf(BoxConflictError)

    expect(await repository.count()).toBe(0)
  })

  // The speculative dispatch races the admission transition; the fence must
  // accept the row exactly as the real transitionCreationAdmission leaves it
  // (both stamps from one DB-computed value) and never accept anything that
  // wrote after it.
  describe('pending speculative snapshot racing the admission transition', () => {
    let boxDb: BoxRepository

    beforeAll(() => {
      boxDb = new BoxRepository(
        dataSource,
        { emit: () => undefined } as any,
        { invalidate: () => undefined, invalidateAndWait: jest.fn().mockResolvedValue(undefined) } as any,
      )
    })

    it('advances both admission stamps past a concurrent startup write', async () => {
      const box = await pendingBox('admit-behind-startup')
      // Force both writers onto the 1 ms floor without depending on machine speed.
      await dataSource.query(`UPDATE box SET "updatedAt" = clock_timestamp() + interval '1 minute' WHERE id = $1`, [
        box.id,
      ])
      const { admission, startupStamp } = await dataSource.transaction(async (startup) => {
        const [[row]] = await startup.query(
          `UPDATE box SET state = 'creating', "updatedAt" = ${BOX_MONOTONIC_UPDATED_AT_SQL}
           WHERE id = $1 RETURNING "updatedAt"::text AS stamp`,
          [box.id],
        )
        const admission = boxDb.transitionCreationAdmission(
          box.id,
          BoxCreationAdmission.PENDING,
          BoxCreationAdmission.ADMITTED,
        )
        // Commit startup only once the second connection is waiting for this transaction.
        const deadline = Date.now() + 3000
        while (Date.now() < deadline) {
          const [waiter] = await startup.query(
            `SELECT 1 FROM pg_locks WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid))`,
          )
          if (waiter) return { admission, startupStamp: row.stamp }
          if (await Promise.race([admission, delay(10)])) break
        }
        throw new Error('Admission did not wait for the startup row lock')
      })

      await expect(admission).resolves.toMatchObject({
        creationAdmission: BoxCreationAdmission.ADMITTED,
        state: BoxState.CREATING,
      })
      const [result] = await dataSource.query(
        `SELECT "updatedAt" = "creationAdmissionUpdatedAt" AS equal,
                "updatedAt" >= $2::timestamptz + interval '1 millisecond' AS advanced
         FROM box WHERE id = $1`,
        [box.id, startupStamp],
      )
      expect(result).toEqual({ equal: true, advanced: true })
    })

    it('accepts the snapshot once the admission committed', async () => {
      const box = await pendingBox('fenced-admit-race')
      const snapshot = await boxRepository.findOneByOrFail({ id: box.id })
      expect(snapshot.creationAdmission).toBe(BoxCreationAdmission.PENDING)

      await boxDb.transitionCreationAdmission(box.id, BoxCreationAdmission.PENDING, BoxCreationAdmission.ADMITTED)

      const job = await service.createJob(null, JobType.CREATE_BOX, box.runnerId, ResourceType.BOX, box.id, undefined, {
        direct: true,
        boxSnapshot: snapshot,
      })
      expect(await repository.findOneByOrFail({ id: job.id })).toMatchObject({
        type: JobType.CREATE_BOX,
        status: JobStatus.IN_PROGRESS,
      })
    })

    it('fences the snapshot once any write follows the admission', async () => {
      const box = await pendingBox('fenced-admit-then-write')
      const snapshot = await boxRepository.findOneByOrFail({ id: box.id })
      await boxDb.transitionCreationAdmission(box.id, BoxCreationAdmission.PENDING, BoxCreationAdmission.ADMITTED)
      // The dispatch's own state write (unknown → creating) re-stamps updatedAt.
      await dataSource.query(`UPDATE box SET "state" = 'creating', "updatedAt" = clock_timestamp() WHERE id = $1`, [
        box.id,
      ])

      await expect(
        service.createJob(null, JobType.CREATE_BOX, box.runnerId, ResourceType.BOX, box.id, undefined, {
          direct: true,
          boxSnapshot: snapshot,
        }),
      ).rejects.toBeInstanceOf(BoxConflictError)
      expect(await repository.count()).toBe(0)
    })

    // A pre-fix replica writes the two stamps from two independent clocks
    // (now() vs clock_timestamp()), so they differ by microseconds. The
    // relaxed branch must then fall back to the plain conflict-retry path,
    // never admit.
    it('fences the snapshot against an old-replica split-stamp admission', async () => {
      const box = await pendingBox('fenced-admit-legacy-stamp')
      const snapshot = await boxRepository.findOneByOrFail({ id: box.id })
      await dataSource.query(
        `UPDATE box
         SET "creationAdmission" = 'admitted',
             "creationAdmissionUpdatedAt" = clock_timestamp(),
             "updatedAt" = clock_timestamp() + interval '1 millisecond'
         WHERE id = $1`,
        [box.id],
      )

      await expect(
        service.createJob(null, JobType.CREATE_BOX, box.runnerId, ResourceType.BOX, box.id, undefined, {
          direct: true,
          boxSnapshot: snapshot,
        }),
      ).rejects.toBeInstanceOf(BoxConflictError)
      expect(await repository.count()).toBe(0)
    })

    it('fences the snapshot when the admission is rejected', async () => {
      const box = await pendingBox('fenced-admit-rejected')
      const snapshot = await boxRepository.findOneByOrFail({ id: box.id })

      await boxDb.transitionCreationAdmission(
        box.id,
        BoxCreationAdmission.PENDING,
        BoxCreationAdmission.REJECTED,
        'quota',
      )

      await expect(
        service.createJob(null, JobType.CREATE_BOX, box.runnerId, ResourceType.BOX, box.id, undefined, {
          direct: true,
          boxSnapshot: snapshot,
        }),
      ).rejects.toBeInstanceOf(BoxConflictError)
      expect(await repository.count()).toBe(0)
    })

    it('keeps the destroy fence strict against an admitted row', async () => {
      const box = await pendingBox('fenced-destroy-strict')
      const snapshot = await boxRepository.findOneByOrFail({ id: box.id })
      await boxDb.transitionCreationAdmission(box.id, BoxCreationAdmission.PENDING, BoxCreationAdmission.ADMITTED)

      await expect(
        service.createJob(null, JobType.DESTROY_BOX, box.runnerId, ResourceType.BOX, box.id, undefined, {
          boxSnapshot: snapshot,
        }),
      ).rejects.toBeInstanceOf(BoxConflictError)
      expect(await repository.count()).toBe(0)
    })
  })
})
