/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { randomUUID } from 'node:crypto'
import { DataSource, Repository } from 'typeorm'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { Job } from '../entities/job.entity'
import { PROTECTED_JOB_LIMIT, PROTECTED_JOB_TYPE } from '../constants/protected-job'
import { Runner } from '../entities/runner.entity'
import { JobService } from './job.service'
import { ProtectedJobQueue } from './protected-job-queue.service'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schemaName = `job_claim_${process.pid}_${randomUUID().replaceAll('-', '')}`
const firstJobId = '00000000-0000-4000-8000-000000000001'
const secondJobId = '00000000-0000-4000-8000-000000000002'
const rejectedJobId = '00000000-0000-4000-8000-000000000003'
const rejectConstraint = 'reject_one_in_progress_job'

function claimPendingJobs(service: JobService, runnerId: string, limit: number) {
  return (service as any).claimPendingJobs(runnerId, limit) as Promise<Array<{ id: string; status: JobStatus }>>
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
      entities: [Job, Runner],
      namingStrategy: new CustomNamingStrategy(),
      entitySkipConstructor: true,
      synchronize: false,
    }).initialize()

    await dataSource.query(`CREATE SCHEMA "${schemaName}"`)
    ownsSchema = true
    await dataSource.synchronize()
    repository = dataSource.getRepository(Job)
    service = new JobService(repository, {} as any, {} as any)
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

  it('claims a persisted job without reconstructing the returned database row', async () => {
    const createdAt = new Date('2026-08-10T10:00:00.000Z')
    await repository.insert(pendingJob(firstJobId, 'box-claim-success', createdAt))

    const claimed = await claimPendingJobs(service, 'runner-claim-integration', 10)

    expect(claimed).toEqual([expect.objectContaining({ id: firstJobId, status: JobStatus.IN_PROGRESS })])
    expect(await repository.findOneByOrFail({ id: firstJobId })).toEqual(
      expect.objectContaining({ status: JobStatus.IN_PROGRESS, startedAt: expect.any(Date) }),
    )
  })

  it('keeps versioned protected commands out of ordinary list, claim, read and completion', async () => {
    const protectedJob = pendingJob(firstJobId, 'box-protected', new Date('2026-08-10T10:00:00.000Z'))
    protectedJob.type = PROTECTED_JOB_TYPE
    await repository.insert([
      protectedJob,
      pendingJob(secondJobId, 'box-ordinary', new Date('2026-08-10T10:00:01.000Z')),
    ])

    const runnerId = protectedJob.runnerId
    const claimed = await claimPendingJobs(service, runnerId, 1)
    expect(claimed.map(({ id }) => id)).toEqual([secondJobId])
    expect((await service.findJobsForRunner(runnerId, undefined, 1, 1)).total).toBe(1)
    await expect(service.findOne(firstJobId)).resolves.toBeNull()
    await expect(service.updateJobStatus(firstJobId, JobStatus.COMPLETED)).rejects.toThrow('not found')
    expect((await repository.findOneByOrFail({ id: firstJobId })).status).toBe(JobStatus.PENDING)
  })

  it('bounds concurrent protected claims and recovers the complete set after a lost reply', async () => {
    const runners = dataSource.getRepository(Runner)
    const token = randomUUID()
    const id = randomUUID()
    await runners.insert({ id, apiKey: token, apiVersion: '2', region: 'local', name: id })
    const authorization = ['Bearer', token].join(' ')
    const queue = new ProtectedJobQueue(dataSource)
    const jobs = Array.from({ length: PROTECTED_JOB_LIMIT + 2 }, (_, index) => {
      const job = pendingJob(randomUUID(), `protected-${index}`, new Date(1_800_000_000_000 + index * 1000))
      job.runnerId = id
      job.type = PROTECTED_JOB_TYPE
      job.payload = JSON.stringify({ operation: 'readiness', challenge: job.id })
      return job
    })
    await repository.insert(jobs)
    await expect(queue.poll(randomUUID(), authorization)).rejects.toThrow('Runner identity')
    expect(await queue.poll(id, authorization, false, false)).toEqual([])
    expect(await repository.countBy({ runnerId: id, status: JobStatus.PENDING })).toBe(jobs.length)

    const expected = jobs.slice(0, PROTECTED_JOB_LIMIT).map(({ id }) => id)
    const [lostReply, replay] = await Promise.all([queue.poll(id, authorization), queue.poll(id, authorization)])
    expect(lostReply.map(({ id }) => id)).toEqual(expected)
    expect(replay.map(({ id }) => id)).toEqual(expected)
    expect((await queue.poll(id, authorization, false, false)).map(({ id }) => id)).toEqual(expected)
    expect(await repository.countBy({ runnerId: id, status: JobStatus.IN_PROGRESS })).toBe(PROTECTED_JOB_LIMIT)
    await repository.update(expected[0], { status: JobStatus.COMPLETED, completedAt: new Date() })
    expect((await queue.poll(id, authorization)).map(({ id }) => id)).toEqual([
      ...expected.slice(1),
      jobs[PROTECTED_JOB_LIMIT].id,
    ])
  })

  it('matches one fresh queue challenge to each expected V2 Runner', async () => {
    const runners = ['default', 'runner-2'].map((name) => ({
      id: randomUUID(),
      name,
      region: 'rollout',
      apiVersion: '2',
      apiKey: randomUUID(),
      process: randomUUID(),
    }))
    await dataSource.getRepository(Runner).insert(runners.map(({ process: _process, ...runner }) => runner))
    await dataSource.getRepository(Runner).insert([
      { id: randomUUID(), name: 'default', region: 'foreign', apiVersion: '2', apiKey: randomUUID() },
      { id: randomUUID(), name: 'foreign-only', region: 'foreign', apiVersion: '2', apiKey: randomUUID() },
    ])
    const queue = new ProtectedJobQueue(dataSource)
    const names = runners.map(({ name }) => name)
    await expect(queue.probeFleet(['foreign-only'], 'rollout')).rejects.toThrow('expected V2 fleet')
    expect(await repository.count()).toBe(0)
    const proof = queue.probeFleet(names, 'rollout')
    const bearer = (runner: (typeof runners)[number]) => ['Bearer', runner.apiKey].join(' ')
    await Promise.all(
      runners.map(async (runner) => {
        for (let attempt = 0; attempt < 20; attempt++) {
          const [job] = await queue.poll(runner.id, bearer(runner))
          if (!job) {
            await new Promise((resolve) => setTimeout(resolve, 20))
            continue
          }
          const result = { box_id: job.box_id, challenge: job.box_id, process: runner.process, ready: true }
          await expect(
            queue.finish(runner.id, bearer(runner), job.box_id, job.id, {
              ...result,
              challenge: randomUUID(),
            }),
          ).rejects.toThrow('assigned Runner and challenge')
          await queue.finish(runner.id, bearer(runner), job.box_id, job.id, result)
          return
        }
        throw new Error(`No challenge for ${runner.name}`)
      }),
    )
    expect(await proof).toEqual(
      expect.arrayContaining(
        runners.map(({ id, name, process }) => expect.objectContaining({ runner_id: id, name, process })),
      ),
    )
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
})
