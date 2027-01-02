/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { randomUUID } from 'node:crypto'
import { ConflictException, NotFoundException } from '@nestjs/common'
import { DataSource, Repository } from 'typeorm'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { Job } from '../entities/job.entity'
import { BoxConflictError } from '../errors/box-conflict.error'
import { JobService } from './job.service'
import { JobController } from '../controllers/job.controller'
import { RunnerContext } from '../../common/interfaces/runner-context.interface'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schemaName = `job_runner_status_${process.pid}_${randomUUID().replaceAll('-', '')}`
const runnerId = randomUUID()

function updateRunnerJobStatus(
  service: JobService,
  jobId: string,
  runner: string,
  status: JobStatus,
  errorMessage?: string,
  resultMetadata?: string,
): Promise<Job> {
  return service.updateRunnerJobStatus(jobId, runner, status, errorMessage, resultMetadata)
}

describeIfDatabase('JobService.updateRunnerJobStatus (integration, real Postgres)', () => {
  let dataSource: DataSource
  let repository: Repository<Job>
  let service: JobService
  let ownsSchema = false
  const jobStateHandlerService = {
    handleJobCompletion: jest.fn().mockResolvedValue(undefined),
    settleStartup: jest.fn(async (job: Job, onPersist: (manager: DataSource['manager']) => Promise<void>) =>
      dataSource.transaction(async (manager) => {
        const [, count] = await manager.query('UPDATE box SET state=$1 WHERE id=$2 AND "runnerId"=$3 AND state=$4', [
          'error',
          job.resourceId,
          job.runnerId,
          'creating',
        ])
        if (!count) throw new BoxConflictError()
        await onPersist(manager)
      }),
    ),
  }

  beforeAll(async () => {
    dataSource = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema: schemaName,
      entities: [Job],
      namingStrategy: new CustomNamingStrategy(),
      entitySkipConstructor: true,
      extra: { options: `-c search_path=${schemaName},public` },
      synchronize: false,
    }).initialize()

    await dataSource.query(`CREATE SCHEMA "${schemaName}"`)
    ownsSchema = true
    await dataSource.synchronize()
    await dataSource.query(`CREATE TABLE box (id text PRIMARY KEY, "runnerId" uuid, "desiredState" text,
      state text DEFAULT 'creating', pending boolean DEFAULT true)`)
    repository = dataSource.getRepository(Job)
    service = new JobService(
      repository,
      { find: async () => [] } as any,
      { del: jest.fn() } as any,
      jobStateHandlerService as any,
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
    await repository.clear()
    jobStateHandlerService.handleJobCompletion.mockClear()
  })

  it.each(['read', 'list', 'requeue', 'runner completion', 'internal completion', 'failure'])(
    'excludes proxy reservations from ordinary Job %s',
    async (operation) => {
      const job = await insertJob(JobStatus.IN_PROGRESS, '{}', undefined, 'OUTBOUND_PROXY' as JobType)
      if (operation === 'read') expect(await service.findOne(job.id)).toBeNull()
      else if (operation === 'list') expect((await service.findJobsForRunner(runnerId)).total).toBe(0)
      else if (operation === 'requeue') expect(await service.requeueDirectCreateJob(job.id, runnerId)).toBe(false)
      else {
        const request =
          operation === 'runner completion'
            ? updateRunnerJobStatus(service, job.id, runnerId, JobStatus.COMPLETED)
            : operation === 'internal completion'
              ? service.updateJobStatus(job.id, JobStatus.COMPLETED)
              : service.failJobWithoutCompletion(job.id, 'cancel')
        await expect(request).rejects.toBeInstanceOf(NotFoundException)
      }
      expect((await repository.findOneByOrFail({ id: job.id })).status).toBe(JobStatus.IN_PROGRESS)
      expect(jobStateHandlerService.handleJobCompletion).not.toHaveBeenCalled()
    },
  )

  async function insertJob(
    status: JobStatus,
    payload: string | null = null,
    fields: Pick<Job, 'errorMessage' | 'resultMetadata'> = { errorMessage: null, resultMetadata: null },
    type: JobType = JobType.CREATE_BOX,
  ): Promise<Job> {
    const job = new Job({
      type,
      status,
      runnerId,
      resourceType: ResourceType.BOX,
      resourceId: `box-${randomUUID()}`,
      payload,
    })
    job.errorMessage = fields.errorMessage
    job.resultMetadata = fields.resultMetadata
    job.startedAt = status === JobStatus.PENDING ? null : new Date('2026-08-10T10:00:00.000Z')
    job.completedAt =
      status === JobStatus.COMPLETED || status === JobStatus.FAILED ? new Date('2026-08-10T10:01:00.000Z') : null
    await repository.insert(job)
    await dataSource.query('INSERT INTO box VALUES ($1, $2, $3)', [job.resourceId, runnerId, 'started'])
    return job
  }

  const extended = JSON.stringify({ outbound: { mode: 'enabled', allow_net: [], deny_net: ['example.com'] } })

  it('limits concurrent settlements and reuses slots after both commit and rejection', async () => {
    const jobs: Job[] = []
    for (let i = 0; i < 5; i++) jobs.push(await insertJob(JobStatus.IN_PROGRESS, extended))
    const submit = (job: Job) => updateRunnerJobStatus(service, job.id, runnerId, JobStatus.COMPLETED)
    const rejected = jobs[1]
    await dataSource.query("UPDATE box SET state='error' WHERE id=$1", [rejected.resourceId])
    const first = await Promise.allSettled(jobs.map(submit))
    expect(first[1].status).toBe('rejected')
    expect(first.filter((reply) => reply.status === 'fulfilled')).toHaveLength(3)
    expect(first[4]).toMatchObject({ status: 'rejected', reason: { status: 503 } })
    await dataSource.query("UPDATE box SET state='creating' WHERE id=$1", [rejected.resourceId])
    const more = [
      rejected,
      jobs[4],
      await insertJob(JobStatus.IN_PROGRESS, extended),
      await insertJob(JobStatus.IN_PROGRESS, extended),
    ]
    await expect(Promise.all(more.map(submit))).resolves.toHaveLength(4)
  })

  it('joins 32 matching callers but rejects the excess without a second settlement', async () => {
    const job = await insertJob(JobStatus.IN_PROGRESS, extended)
    jobStateHandlerService.settleStartup.mockClear()
    const results = await Promise.allSettled(
      Array.from({ length: 33 }, () => updateRunnerJobStatus(service, job.id, runnerId, JobStatus.COMPLETED)),
    )
    expect(results.filter((reply) => reply.status === 'fulfilled')).toHaveLength(32)
    expect(results[32]).toMatchObject({ status: 'rejected', reason: { status: 503 } })
    expect(jobStateHandlerService.settleStartup).toHaveBeenCalledTimes(1)
  })

  it('rejects new settlement when shutdown starts during classification', async () => {
    const job = await insertJob(JobStatus.IN_PROGRESS, extended)
    const closing = new JobService(repository, {} as any, {} as any, jobStateHandlerService as any)
    const find = repository.findBy.bind(repository)
    const read = jest.spyOn(repository, 'findBy').mockImplementationOnce(async (where) => {
      const rows = await find(where)
      closing.onModuleDestroy()
      return rows
    })
    try {
      await expect(updateRunnerJobStatus(closing, job.id, runnerId, JobStatus.COMPLETED)).rejects.toMatchObject({
        status: 503,
      })
      expect((await repository.findOneByOrFail({ id: job.id })).status).toBe(JobStatus.IN_PROGRESS)
    } finally {
      read.mockRestore()
    }
  })

  it('settles unrelated callbacks while a terminal Box update waits on a lock', async () => {
    const a = await insertJob(JobStatus.IN_PROGRESS, extended)
    const b = await insertJob(JobStatus.IN_PROGRESS, extended)
    const blocker = dataSource.createQueryRunner()
    await blocker.startTransaction()
    await blocker.query('SELECT id FROM box WHERE id=$1 FOR UPDATE', [a.resourceId])
    const stalled = updateRunnerJobStatus(service, a.id, runnerId, JobStatus.COMPLETED)
    let timeout: ReturnType<typeof setTimeout> | undefined
    try {
      await waitForBlockedClaims(blocker, 1)
      const other = updateRunnerJobStatus(service, b.id, runnerId, JobStatus.COMPLETED)
      const deadline = new Promise((resolve) => {
        timeout = setTimeout(() => resolve('blocked'), 2000)
      })
      const winner = await Promise.race([other, deadline])
      expect(winner).toMatchObject({ id: b.id, status: JobStatus.COMPLETED })
      const duplicate = updateRunnerJobStatus(service, a.id, runnerId, JobStatus.COMPLETED)
      await expect(Promise.race([duplicate, deadline])).rejects.toMatchObject({ status: 503 })
    } finally {
      clearTimeout(timeout)
      await blocker.rollbackTransaction()
      await blocker.release()
      await stalled
    }
    await expect(updateRunnerJobStatus(service, a.id, runnerId, JobStatus.COMPLETED)).resolves.toMatchObject({
      id: a.id,
    })
  })

  it('recovers an assigned IPv6 checkpoint import without claiming another while offline', async () => {
    const payload = JSON.stringify({ outbound: { mode: 'enabled', allow_net: [], deny_net: ['[2001:db8::1]:443'] } })
    const active = await insertJob(JobStatus.IN_PROGRESS, payload, undefined, JobType.IMPORT_CHECKPOINT)
    const pending = await insertJob(JobStatus.PENDING, payload, undefined, JobType.IMPORT_CHECKPOINT)
    const caps = ['extended-outbound']
    const page = await service.findJobsForRunner(runnerId, JobStatus.IN_PROGRESS, 1, 1, undefined, caps)
    expect(page.items.map((job) => job.id)).toEqual([active.id])
    expect(await service.findJobsForRunner(runnerId, JobStatus.IN_PROGRESS, 1, 1, undefined, [])).toMatchObject({
      total: 0,
    })
    const ordinary = await insertJob(JobStatus.PENDING)
    const polled = await service.pollJobs(runnerId, 2, 1, undefined, caps)
    expect(polled.map((job) => job.id)).toEqual([ordinary.id])
    expect(await repository.findOneByOrFail({ id: pending.id })).toMatchObject({ status: JobStatus.PENDING })
  })

  it('keeps unsupported operations out of recovery after a Runner downgrade', async () => {
    const active = JobStatus.IN_PROGRESS
    const start = await insertJob(active, null, undefined, JobType.START_BOX)
    const resize = await insertJob(active, null, undefined, JobType.RESIZE_BOX)
    await insertJob(active, null, undefined, JobType.MOUNT_VOLUME)
    await insertJob(active, null, undefined, JobType.UNMOUNT_VOLUME)
    const page = (caps?: string[]) => service.findJobsForRunner(runnerId, active, 1, 1, undefined, caps)
    expect(await page()).toMatchObject({ total: 1, items: [{ id: start.id }] })
    expect((await page(['runtime-mounts'])).total).toBe(3)
    const cpu = await service.findJobsForRunner(runnerId, active, 1, 100, undefined, ['box-resize'])
    expect(cpu.items.map((job) => job.id).sort()).toEqual([start.id, resize.id].sort())
    expect((await page(['runtime-mounts', 'box-resize'])).total).toBe(4)
  })

  it('uses the polling binary capabilities when replaying an extended migration', async () => {
    const job = await insertJob(JobStatus.IN_PROGRESS, extended, undefined, JobType.IMPORT_BOX)
    const controller = new JobController(service)
    const runner = { runnerId } as RunnerContext
    const query = { status: JobStatus.IN_PROGRESS, page: 1, limit: 1 }
    const capable = 'checkpoint-migration-v2,extended-outbound'
    await expect(controller.listJobs(runner, { ...query, capabilities: capable })).resolves.toMatchObject({
      total: 1,
      items: [{ id: job.id }],
    })
    await expect(controller.getJob(runner, job.id, capable)).resolves.toMatchObject({ id: job.id })
    for (const missing of ['checkpoint-migration-v2', 'extended-outbound']) {
      await expect(controller.listJobs(runner, { ...query, capabilities: missing })).resolves.toMatchObject({
        total: 0,
      })
      await expect(controller.getJob(runner, job.id, missing)).rejects.toThrow(/not found/)
    }
  })

  it('filters recovery by live capabilities before counting or paging', async () => {
    const native = JSON.stringify({ outbound: { deny_net: ['[2001:db8::1]:443'] } })
    const mapped = JSON.stringify({ outbound: { allow_net: ['::ffff:192.0.2.1'] } })
    await insertJob(JobStatus.IN_PROGRESS, native)
    const eligible = await insertJob(JobStatus.IN_PROGRESS, mapped)
    await insertJob(JobStatus.IN_PROGRESS, null, undefined, JobType.ROLLBACK_IMPORT_BOX)
    await insertJob(JobStatus.IN_PROGRESS, native, undefined, JobType.EXPORT_BOX)
    const page = (...caps: string[]) =>
      service.findJobsForRunner(runnerId, JobStatus.IN_PROGRESS, 1, 1, undefined, caps)
    expect(await page('extended-outbound')).toMatchObject({ total: 1, items: [{ id: eligible.id }] })
    expect((await page('extended-outbound', 'checkpoint-migration')).total).toBe(1)
    expect((await page('extended-outbound', 'checkpoint-migration-v2')).total).toBe(3)
    expect((await page('extended-outbound', 'extended_dual_stack', 'checkpoint-migration-v2')).total).toBe(4)
    expect((await page()).total).toBe(0)
    expect((await service.findJobsForRunner(runnerId, JobStatus.IN_PROGRESS)).total).toBe(1)
  })

  it('forwards only a valid digest to extended create settlement without stripping embedded NULs', async () => {
    const digest = 'sha256:' + 'a'.repeat(64)
    for (const input of [digest, digest + '\0']) {
      const job = await insertJob(JobStatus.IN_PROGRESS, extended)
      await service.updateRunnerJobStatus(job.id, runnerId, JobStatus.COMPLETED, undefined, undefined, input)
      expect(jobStateHandlerService.settleStartup).toHaveBeenLastCalledWith(
        expect.objectContaining({ id: job.id }),
        expect.any(Function),
        input === digest ? digest : undefined,
      )
    }
  })

  it.each([JobType.CREATE_BOX, JobType.START_BOX])('authorizes only one batched %s acknowledgement', async (type) => {
    const job = await insertJob(JobStatus.IN_PROGRESS, extended, undefined, type)
    await repository.update(job.id, { directDispatching: true })
    const before = await repository.findOneByOrFail({ id: job.id })
    const acknowledge = () => updateRunnerJobStatus(service, job.id, runnerId, JobStatus.IN_PROGRESS)
    const replies = await Promise.allSettled([acknowledge(), acknowledge()])

    expect(replies.filter((reply) => reply.status === 'fulfilled')).toHaveLength(1)
    expect(replies).toContainEqual({ status: 'rejected', reason: expect.any(ConflictException) })
    expect(await repository.findOneByOrFail({ id: job.id })).toMatchObject({
      directDispatching: false,
      status: JobStatus.IN_PROGRESS,
      version: before.version + 1,
    })
  })

  async function waitForBlockedClaims(blocker: ReturnType<DataSource['createQueryRunner']>, count: number) {
    for (let i = 0; i < 200; i++) {
      const [{ waiting }] = await blocker.query(
        `SELECT count(*)::int AS waiting FROM pg_locks
         WHERE NOT granted AND (
           (database = (SELECT oid FROM pg_database WHERE datname=current_database()) AND relation = 'job'::regclass)
           OR pg_backend_pid() = ANY(pg_blocking_pids(pid))
         )`,
      )
      if (waiting >= count) return
      await new Promise((resolve) => setTimeout(resolve, 10))
    }
    throw new Error('acknowledgements did not reach the job lock')
  }

  it.each([JobType.CREATE_BOX, JobType.START_BOX])('serializes %s grants across independent batches', async (type) => {
    const job = await insertJob(JobStatus.IN_PROGRESS, extended, undefined, type)
    await repository.update(job.id, { directDispatching: true })
    const before = await repository.findOneByOrFail({ id: job.id })
    const other = new JobService(repository, {} as any, {} as any, jobStateHandlerService as any)
    const blocker = dataSource.createQueryRunner()
    await blocker.startTransaction()
    try {
      await blocker.query('SELECT id FROM job WHERE id=$1 FOR UPDATE', [job.id])
      const replies = Promise.allSettled(
        [service, other].map((worker) => updateRunnerJobStatus(worker, job.id, runnerId, JobStatus.IN_PROGRESS)),
      )
      await waitForBlockedClaims(blocker, 2)
      await blocker.commitTransaction()
      const results = await replies
      expect(results.filter((reply) => reply.status === 'fulfilled')).toHaveLength(1)
      expect(results).toContainEqual({ status: 'rejected', reason: expect.any(ConflictException) })
      expect((await repository.findOneByOrFail({ id: job.id })).version).toBe(before.version + 1)
    } finally {
      if (blocker.isTransactionActive) await blocker.rollbackTransaction()
      await blocker.release()
    }
  })

  it('checks freshness after acquiring the job lock', async () => {
    const job = await insertJob(JobStatus.IN_PROGRESS, extended)
    await repository.update(job.id, { directDispatching: true })
    const blocker = dataSource.createQueryRunner()
    await blocker.startTransaction()
    try {
      await blocker.query('SELECT id FROM job WHERE id=$1 FOR UPDATE', [job.id])
      const response = updateRunnerJobStatus(service, job.id, runnerId, JobStatus.IN_PROGRESS)
      await waitForBlockedClaims(blocker, 1)
      await blocker.query(`UPDATE job SET "updatedAt"=clock_timestamp() - interval '10 minutes' WHERE id=$1`, [job.id])
      await blocker.commitTransaction()
      await expect(response).rejects.toThrow(ConflictException)
      expect((await repository.findOneByOrFail({ id: job.id })).directDispatching).toBe(true)
    } finally {
      if (blocker.isTransactionActive) await blocker.rollbackTransaction()
      await blocker.release()
    }
  })

  it('rejects an expired claim before the next sweep', async () => {
    const job = await insertJob(JobStatus.IN_PROGRESS, extended)
    const old = new Date(Date.now() - 60 * 60_000)
    await repository.update(job.id, { directDispatching: true, updatedAt: old })
    await expect(updateRunnerJobStatus(service, job.id, runnerId, JobStatus.IN_PROGRESS)).rejects.toThrow(
      ConflictException,
    )
    expect((await repository.findOneByOrFail({ id: job.id })).directDispatching).toBe(true)
  })

  it('expires a lost poll response without expiring an ordinary claim', async () => {
    const lost = await insertJob(JobStatus.PENDING, extended)
    const ordinary = await insertJob(JobStatus.PENDING)
    const jobs = await service.pollJobs(runnerId, 2, 1, undefined, ['extended-outbound'])
    expect(jobs).toHaveLength(2)
    expect((await repository.findOneByOrFail({ id: ordinary.id })).directDispatching).toBe(false)
    const old = new Date(Date.now() - 60 * 60_000)
    await repository.update(lost.id, { updatedAt: old })
    await service.handleStaleJobs()
    expect((await repository.findOneByOrFail({ id: lost.id })).status).toBe(JobStatus.FAILED)
    await expect(updateRunnerJobStatus(service, lost.id, runnerId, JobStatus.IN_PROGRESS)).rejects.toThrow()
  })

  it('does not replay an old completion over a successor with the same runner and target', async () => {
    const old = await insertJob(JobStatus.COMPLETED, extended)
    const successor = new Job({
      resourceId: old.resourceId,
      resourceType: ResourceType.BOX,
      runnerId,
      type: JobType.START_BOX,
      status: JobStatus.IN_PROGRESS,
      payload: extended,
    })
    await repository.insert(successor)
    await updateRunnerJobStatus(service, old.id, runnerId, JobStatus.COMPLETED)
    expect(jobStateHandlerService.handleJobCompletion).not.toHaveBeenCalled()
    expect((await repository.findOneByOrFail({ id: successor.id })).status).toBe(JobStatus.IN_PROGRESS)
  })

  it('rejects a late extended startup callback after reassignment', async () => {
    const job = await insertJob(JobStatus.IN_PROGRESS, extended)
    await dataSource.query('UPDATE box SET "runnerId" = $1 WHERE id = $2', [randomUUID(), job.resourceId])
    await expect(updateRunnerJobStatus(service, job.id, runnerId, JobStatus.COMPLETED)).rejects.toThrow()
    expect((await repository.findOneByOrFail({ id: job.id })).status).toBe(JobStatus.IN_PROGRESS)
  })

  it('does not expose an extended job on an old worker startup page', async () => {
    const ordinary = await insertJob(JobStatus.IN_PROGRESS)
    await insertJob(JobStatus.IN_PROGRESS, extended)
    const page = await service.findJobsForRunner(runnerId, JobStatus.IN_PROGRESS, 1, 1)
    expect(page.total).toBe(1)
    expect(page.items.map(({ id }) => id)).toEqual([ordinary.id])
  })

  it('does not let a status callback claim a pending extended job', async () => {
    const job = await insertJob(JobStatus.PENDING, extended)
    await expect(updateRunnerJobStatus(service, job.id, runnerId, JobStatus.IN_PROGRESS)).rejects.toThrow()
    expect((await repository.findOneByOrFail({ id: job.id })).status).toBe(JobStatus.PENDING)
  })

  it('clears direct dispatch only when the extended worker acknowledges execution', async () => {
    const job = await insertJob(JobStatus.IN_PROGRESS, extended)
    await repository.update(job.id, { directDispatching: true })
    await updateRunnerJobStatus(service, job.id, runnerId, JobStatus.IN_PROGRESS)
    expect((await repository.findOneByOrFail({ id: job.id })).directDispatching).toBe(false)
  })

  it('expires interrupted extended starts even after acknowledgement', async () => {
    const claimed = await insertJob(JobStatus.IN_PROGRESS, extended)
    const dispatch = await insertJob(JobStatus.IN_PROGRESS, extended)
    const pending = await insertJob(JobStatus.PENDING, extended)
    const old = new Date(Date.now() - 60 * 60_000)
    await repository.update(dispatch.id, { directDispatching: true, updatedAt: old })
    await repository.update(claimed.id, { updatedAt: old })
    await repository.update(pending.id, { updatedAt: old, createdAt: old })
    await service.handleStaleJobs()
    expect((await repository.findOneByOrFail({ id: dispatch.id })).status).toBe(JobStatus.FAILED)
    expect((await repository.findOneByOrFail({ id: claimed.id })).status).toBe(JobStatus.FAILED)
    expect((await repository.findOneByOrFail({ id: pending.id })).status).toBe(JobStatus.FAILED)
    await expect(updateRunnerJobStatus(service, dispatch.id, runnerId, JobStatus.IN_PROGRESS)).rejects.toThrow()
  })

  it('rolls back the Box update if the expired job cannot be saved and retries on the next sweep', async () => {
    const job = await insertJob(JobStatus.IN_PROGRESS, extended)
    await repository.update(job.id, { updatedAt: new Date(Date.now() - 60 * 60_000) })
    await dataSource.query("ALTER TABLE job ADD CONSTRAINT fail_expiry CHECK (status <> 'FAILED')")
    try {
      await service.handleStaleJobs()
      expect((await repository.findOneByOrFail({ id: job.id })).status).toBe(JobStatus.IN_PROGRESS)
      expect(await dataSource.query('SELECT state FROM box WHERE id=$1', [job.resourceId])).toEqual([
        { state: 'creating' },
      ])
    } finally {
      await dataSource.query('ALTER TABLE job DROP CONSTRAINT fail_expiry')
    }
    await service.handleStaleJobs()
    expect((await repository.findOneByOrFail({ id: job.id })).status).toBe(JobStatus.FAILED)
    expect(await dataSource.query('SELECT state FROM box WHERE id=$1', [job.resourceId])).toEqual([{ state: 'error' }])
  })

  it('expires a displaced attempt without settling the new owner or changing its job', async () => {
    const old = await insertJob(JobStatus.IN_PROGRESS, extended)
    const next = randomUUID()
    await repository.update(old.id, { updatedAt: new Date(Date.now() - 60 * 60_000) })
    await dataSource.query('UPDATE box SET "runnerId"=$1 WHERE id=$2', [next, old.resourceId])
    const successor = new Job({
      type: JobType.START_BOX,
      runnerId: next,
      status: JobStatus.IN_PROGRESS,
      resourceType: ResourceType.BOX,
      resourceId: old.resourceId,
      payload: extended,
    })
    await repository.insert(successor)
    const before = await repository.findOneByOrFail({ id: successor.id })
    await service.handleStaleJobs()
    await service.handleStaleJobs()
    expect((await repository.findOneByOrFail({ id: old.id })).status).toBe(JobStatus.FAILED)
    expect(await repository.findOneByOrFail({ id: successor.id })).toEqual(before)
    expect(await dataSource.query('SELECT * FROM box WHERE id=$1', [old.resourceId])).toMatchObject([
      { runnerId: next, state: 'creating', pending: true },
    ])
    expect(jobStateHandlerService.handleJobCompletion).not.toHaveBeenCalled()
  })

  it.each([
    [JobStatus.PENDING, JobStatus.FAILED],
    [JobStatus.IN_PROGRESS, JobStatus.COMPLETED],
    [JobStatus.PENDING, JobStatus.IN_PROGRESS],
    [JobStatus.IN_PROGRESS, JobStatus.FAILED],
    [JobStatus.PENDING, JobStatus.PENDING],
    [JobStatus.IN_PROGRESS, JobStatus.IN_PROGRESS],
    [JobStatus.COMPLETED, JobStatus.COMPLETED],
    [JobStatus.FAILED, JobStatus.FAILED],
  ])('allows %s -> %s', async (currentStatus, newStatus) => {
    const job = await insertJob(currentStatus)

    const updated = await updateRunnerJobStatus(service, job.id, runnerId, newStatus)

    expect(updated).toBeInstanceOf(Job)
    expect(updated.status).toBe(newStatus)
    expect(updated.version).toBe(2)
    expect(updated.createdAt).toBeInstanceOf(Date)
    expect(updated.updatedAt).toBeInstanceOf(Date)
    expect(updated.getResultMetadata()).toBeNull()
    // A transition into a terminal status dispatches the completion handler
    // once. CREATE_BOX terminal redeliveries dispatch again — both terminal
    // handlers make their effect writes conditional, so the replay is a
    // no-op or a retry of failed effects. Other job types stay
    // transition-only: their FAILED write is unconditional.
    const terminal = newStatus === JobStatus.COMPLETED || newStatus === JobStatus.FAILED
    const dispatches = terminal
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledTimes(dispatches ? 1 : 0)
  })

  it.each([
    [JobStatus.PENDING, JobStatus.COMPLETED],
    [JobStatus.IN_PROGRESS, JobStatus.PENDING],
    [JobStatus.COMPLETED, JobStatus.FAILED],
    [JobStatus.FAILED, JobStatus.COMPLETED],
    [JobStatus.COMPLETED, JobStatus.IN_PROGRESS],
    [JobStatus.COMPLETED, JobStatus.PENDING],
    [JobStatus.FAILED, JobStatus.IN_PROGRESS],
    [JobStatus.FAILED, JobStatus.PENDING],
  ])('rejects %s -> %s without changing the job', async (currentStatus, newStatus) => {
    const job = await insertJob(currentStatus)

    await expect(updateRunnerJobStatus(service, job.id, runnerId, newStatus)).rejects.toBeInstanceOf(ConflictException)

    const persisted = await repository.findOneByOrFail({ id: job.id })
    expect(persisted.status).toBe(currentStatus)
    expect(persisted.version).toBe(1)
    expect(jobStateHandlerService.handleJobCompletion).not.toHaveBeenCalled()
  })

  it('hides missing and foreign-runner jobs without updating them', async () => {
    const job = await insertJob(JobStatus.IN_PROGRESS)

    await expect(updateRunnerJobStatus(service, job.id, 'another-runner', JobStatus.COMPLETED)).rejects.toBeInstanceOf(
      NotFoundException,
    )
    await expect(updateRunnerJobStatus(service, randomUUID(), runnerId, JobStatus.COMPLETED)).rejects.toBeInstanceOf(
      NotFoundException,
    )
    await expect(updateRunnerJobStatus(service, 'not-a-uuid', runnerId, JobStatus.COMPLETED)).rejects.toBeInstanceOf(
      NotFoundException,
    )

    expect((await repository.findOneByOrFail({ id: job.id })).status).toBe(JobStatus.IN_PROGRESS)
    expect(jobStateHandlerService.handleJobCompletion).not.toHaveBeenCalled()
  })

  it('sets startedAt only on the first IN_PROGRESS update and increments version each time', async () => {
    const job = await insertJob(JobStatus.PENDING)

    const started = await updateRunnerJobStatus(service, job.id, runnerId, JobStatus.IN_PROGRESS)
    const repeated = await updateRunnerJobStatus(service, job.id, runnerId, JobStatus.IN_PROGRESS)

    expect(started.startedAt).toBeInstanceOf(Date)
    expect(started.completedAt).toBeNull()
    expect(repeated.startedAt).toEqual(started.startedAt)
    expect(started.version).toBe(2)
    expect(repeated.version).toBe(3)
    expect(repeated.updatedAt.getTime()).toBeGreaterThanOrEqual(started.updatedAt.getTime())
    expect(jobStateHandlerService.handleJobCompletion).not.toHaveBeenCalled()
  })

  it.each([JobStatus.COMPLETED, JobStatus.FAILED])(
    'keeps the row bookkeeping on an idempotent %s redelivery',
    async (status) => {
      const job = await insertJob(JobStatus.IN_PROGRESS, null, {
        errorMessage: 'original error',
        resultMetadata: '{"old":true}',
      })

      const first = await updateRunnerJobStatus(service, job.id, runnerId, status, '', '')
      await new Promise((resolve) => setTimeout(resolve, 5))
      const retry = await updateRunnerJobStatus(service, job.id, runnerId, status, 'new error', '{"new":true}')

      // The COALESCE bookkeeping still applies to the retry.
      expect(first.errorMessage).toBe('original error')
      expect(first.getResultMetadata()).toEqual({ old: true })
      expect(retry.errorMessage).toBe('new error')
      expect(retry.getResultMetadata()).toEqual({ new: true })
      expect(retry.completedAt).toBeInstanceOf(Date)
      expect(retry.completedAt).toEqual(first.completedAt)
      expect(retry.version).toBe(3)
      expect(jobStateHandlerService.handleJobCompletion).toHaveBeenNthCalledWith(
        1,
        expect.objectContaining({ id: job.id, status, errorMessage: 'original error' }),
      )
    },
  )

  // A COMPLETED redelivery re-runs the completion handler — whose Box writes
  // are conditional and no-op once applied — so a first attempt that failed
  // mid-effects is retried here.
  it('re-dispatches completion handling on an idempotent COMPLETED redelivery so failed effects are retried', async () => {
    const job = await insertJob(JobStatus.IN_PROGRESS)

    await updateRunnerJobStatus(service, job.id, runnerId, JobStatus.COMPLETED)
    await new Promise((resolve) => setTimeout(resolve, 5))
    await updateRunnerJobStatus(service, job.id, runnerId, JobStatus.COMPLETED)

    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledTimes(2)
  })

  // A FAILED redelivery on a CREATE_BOX job re-dispatches: the FAILED
  // handler's ERROR write is conditional now, so the replay no-ops once the
  // box has moved on, been recovered, or been re-created under another job;
  // the first delivery already applied it.
  it('re-dispatches completion handling on an idempotent CREATE_BOX FAILED redelivery', async () => {
    const job = await insertJob(JobStatus.IN_PROGRESS)

    await updateRunnerJobStatus(service, job.id, runnerId, JobStatus.FAILED)
    await new Promise((resolve) => setTimeout(resolve, 5))
    await updateRunnerJobStatus(service, job.id, runnerId, JobStatus.FAILED)

    expect((await repository.findOneByOrFail({ id: job.id })).status).toBe(JobStatus.FAILED)
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledTimes(2)
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledWith(
      expect.objectContaining({ id: job.id, status: JobStatus.FAILED }),
    )
  })

  // Two overlapping terminal callbacks queue into one batch: identical
  // duplicates coalesce into a single statement, so the row takes exactly one
  // IN_PROGRESS→COMPLETED transition — `previous` reads IN_PROGRESS under the
  // row lock — and the handler dispatches once. Both calls still return the
  // row (their 200). A redelivery that lands as its own statement after the
  // first commits is what re-runs the handler for at-least-once CREATE_BOX
  // COMPLETED; the idempotent-redelivery test above covers that path.
  it('lets both racing callbacks return the committed row; the coalesced transition dispatches once', async () => {
    const job = await insertJob(JobStatus.IN_PROGRESS)

    const [first, second] = await Promise.all([
      updateRunnerJobStatus(service, job.id, runnerId, JobStatus.COMPLETED),
      updateRunnerJobStatus(service, job.id, runnerId, JobStatus.COMPLETED),
    ])

    expect(first).toBeInstanceOf(Job)
    expect(second).toBeInstanceOf(Job)
    expect(first.status).toBe(JobStatus.COMPLETED)
    expect(second.status).toBe(JobStatus.COMPLETED)
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledTimes(1)
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledWith(
      expect.objectContaining({ id: job.id, status: JobStatus.COMPLETED }),
    )
    expect((await repository.findOneByOrFail({ id: job.id })).status).toBe(JobStatus.COMPLETED)
  })

  // The sibling race, on a non-CREATE_BOX job: the coalesced pair still takes
  // exactly one IN_PROGRESS→FAILED transition and dispatches once. A
  // non-CREATE_BOX FAILED redelivery stays behind the dispatch gate — its
  // ERROR write is unconditional — unlike CREATE_BOX, whose terminal
  // redeliveries re-dispatch.
  it('lets both racing FAILED callbacks on a sibling job land one transition and one dispatch', async () => {
    const job = await insertJob(
      JobStatus.IN_PROGRESS,
      null,
      { errorMessage: null, resultMetadata: null },
      JobType.STOP_BOX,
    )

    const [first, second] = await Promise.all([
      updateRunnerJobStatus(service, job.id, runnerId, JobStatus.FAILED, 'stop failed'),
      updateRunnerJobStatus(service, job.id, runnerId, JobStatus.FAILED, 'stop failed'),
    ])

    expect(first).toBeInstanceOf(Job)
    expect(second).toBeInstanceOf(Job)
    expect(first.status).toBe(JobStatus.FAILED)
    expect(second.status).toBe(JobStatus.FAILED)
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledTimes(1)
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledWith(
      expect.objectContaining({ id: job.id, status: JobStatus.FAILED, type: JobType.STOP_BOX }),
    )
    expect((await repository.findOneByOrFail({ id: job.id })).status).toBe(JobStatus.FAILED)
  })

  // `startedAt` can come from another API instance whose clock is ahead, and the admin
  // overview subtracts the two directly: completedAt must not precede it.
  it('never records completedAt before startedAt', async () => {
    const job = await insertJob(JobStatus.IN_PROGRESS)
    const startedAt = new Date(Date.now() + 3_600_000)
    await repository.update(job.id, { startedAt })

    const completed = await updateRunnerJobStatus(service, job.id, runnerId, JobStatus.COMPLETED)

    expect(completed.completedAt).toEqual(startedAt)
  })

  it.each([JobStatus.COMPLETED, JobStatus.FAILED])('removes secretCredential on %s', async (status) => {
    const job = await insertJob(
      JobStatus.IN_PROGRESS,
      JSON.stringify({ image: 'alpine', secretCredential: { token: 'private' } }),
    )

    const updated = await updateRunnerJobStatus(service, job.id, runnerId, status)

    expect(updated.getPayload()).toEqual({ image: 'alpine' })
    expect((await repository.findOneByOrFail({ id: job.id })).getPayload()).toEqual({ image: 'alpine' })
  })

  it.each(['null', 'false', '0', '""'])('preserves a falsey secretCredential value: %s', async (value) => {
    const payload = `{"image":"alpine","secretCredential":${value}}`
    const job = await insertJob(JobStatus.IN_PROGRESS, payload)

    const updated = await updateRunnerJobStatus(service, job.id, runnerId, JobStatus.COMPLETED)

    expect(updated.payload).toBe(payload)
    expect((await repository.findOneByOrFail({ id: job.id })).payload).toBe(payload)
  })

  it.each([
    ['malformed JSON', '{malformed'],
    ['a JSON array', '[{"secretCredential":"private"}]'],
    ['a JSON string', '"secretCredential"'],
    ['JSON null', 'null'],
  ])('completes CREATE_BOX without casting or changing %s', async (_label, payload) => {
    const job = await insertJob(JobStatus.IN_PROGRESS, payload)

    const updated = await updateRunnerJobStatus(service, job.id, runnerId, JobStatus.COMPLETED)

    expect(updated.payload).toBe(payload)
    expect(updated.status).toBe(JobStatus.COMPLETED)
    expect((await repository.findOneByOrFail({ id: job.id })).payload).toBe(payload)
  })
})
