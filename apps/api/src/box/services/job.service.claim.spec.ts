/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { In, MoreThan } from 'typeorm'
import { Job } from '../entities/job.entity'
import { JobController } from '../controllers/job.controller'
import { RunnerContext } from '../../common/interfaces/runner-context.interface'
import { JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { JobService } from './job.service'

function makePendingJob(id: string): Job {
  return {
    id,
    runnerId: 'runner-1',
    resourceType: ResourceType.BOX,
    resourceId: `box-${id}`,
    type: JobType.CREATE_BOX,
    status: JobStatus.PENDING,
    startedAt: null,
    completedAt: null,
    createdAt: new Date('2026-07-30T04:00:00.000Z'),
    updatedAt: new Date('2026-07-30T04:00:00.000Z'),
  } as unknown as Job
}

function makeService(pendingJobs: Job[], claimMatches: (id: string) => boolean, mountOptionsBoxIds: string[] = []) {
  const jobRepository = {
    find: jest.fn().mockResolvedValue(pendingJobs),
    update: jest.fn(async () => ({
      affected: pendingJobs.filter((job) => claimMatches(job.id)).length,
      raw: pendingJobs.filter((job) => claimMatches(job.id)).map((job) => ({ id: job.id })),
    })),
    create: jest.fn((row: Job) => row),
    save: jest.fn(),
  }
  const boxRepository = {
    find: jest.fn().mockResolvedValue(
      mountOptionsBoxIds.map((id) => ({
        id,
        volumes: [{ volumeId: 'vol-1', mountPath: '/data', readOnly: true }],
      })),
    ),
  }

  const service = new JobService(jobRepository as any, boxRepository as any, {} as any, {} as any)
  return { service, jobRepository, boxRepository }
}

// claimPendingJobs is private; poll routing is exercised elsewhere.
function claimPendingJobs(service: JobService, runnerId: string, limit: number, capabilities: string[] = []) {
  return (service as any).claimPendingJobs(runnerId, limit, capabilities) as Promise<
    Array<{ id: string; status: JobStatus }>
  >
}

describe('JobService.claimPendingJobs', () => {
  it.each([
    JobType.EXPORT_BOX,
    JobType.IMPORT_BOX,
    JobType.DISCARD_EXPORTED_BOX,
    JobType.ROLLBACK_IMPORT_BOX,
    JobType.ROLLBACK_EXPORT_BOX,
  ])('only hands %s to a polling binary that supports the migration protocol', async (type) => {
    const job = Object.assign(makePendingJob('move'), { type, resourceType: ResourceType.BACKUP })
    const { service } = makeService([job], () => true)
    expect(await claimPendingJobs(service, 'runner-1', 1)).toHaveLength(0)
    expect(await claimPendingJobs(service, 'runner-1', 1, ['checkpoint-migration'])).toHaveLength(1)
  })
  it('does not reconstruct a returned database row through the entity constructor', async () => {
    const jobs = [makePendingJob('job-1')]
    const { service, jobRepository } = makeService(jobs, () => true)

    // EntityManager.create() invokes `new Job()` without arguments even when
    // entitySkipConstructor is enabled for database deserialization. Job's
    // constructor requires params, so claim must reuse the entity read above.
    jobRepository.create.mockImplementation(() => new (Job as any)())

    await expect(claimPendingJobs(service, 'runner-1', 10)).resolves.toEqual([
      expect.objectContaining({ id: 'job-1', status: JobStatus.IN_PROGRESS }),
    ])
    expect(jobRepository.create).not.toHaveBeenCalled()
  })

  it('claims each job with a status predicate so a concurrent poll cannot claim it twice', async () => {
    const jobs = [makePendingJob('job-1')]
    const { service, jobRepository } = makeService(jobs, () => true)

    const claimed = await claimPendingJobs(service, 'runner-1', 10)

    expect(claimed).toHaveLength(1)
    expect(claimed[0].status).toBe(JobStatus.IN_PROGRESS)

    expect(jobRepository.update).toHaveBeenCalledWith(
      { id: In(['job-1']), status: JobStatus.PENDING },
      expect.objectContaining({ status: JobStatus.IN_PROGRESS }),
      { returning: ['id'] },
    )
  })

  it('skips a job another poll already claimed instead of handing it out again', async () => {
    const jobs = [makePendingJob('job-taken'), makePendingJob('job-free')]
    const { service } = makeService(jobs, (id) => id === 'job-free')

    const claimed = await claimPendingJobs(service, 'runner-1', 10)

    expect(claimed.map((job) => job.id)).toEqual(['job-free'])
  })

  it('propagates a database failure instead of reporting it as a lost race', async () => {
    const jobs = [makePendingJob('job-1')]
    const { service, jobRepository } = makeService(jobs, () => true)
    jobRepository.update.mockRejectedValueOnce(new Error('deadlock detected'))

    await expect(claimPendingJobs(service, 'runner-1', 10)).rejects.toThrow('deadlock detected')
  })

  // A runner id survives binary rollbacks, and the stored capability report
  // can outlive the binary that wrote it. The claim must therefore trust the
  // poll's own declaration, not the report: a rolled-back binary polls without
  // declaring volume-mount-options, and its queued read-only creates stay
  // pending instead of being executed writable.
  it('leaves a mount-options job pending when the poll does not declare the capability', async () => {
    const jobs = [makePendingJob('job-1')]
    const { service, boxRepository } = makeService(jobs, () => true, ['box-job-1'])

    const claimed = await claimPendingJobs(service, 'runner-1', 10)

    expect(claimed).toEqual([])
    // Classification reads the persisted volumes with a valid query: a
    // where-clause on the transient `requiresVolumeMountOptions` marker
    // throws EntityPropertyNotFoundError in TypeORM.
    expect(boxRepository.find).toHaveBeenCalledWith({
      where: { id: In(['box-job-1']) },
      select: ['id', 'volumes'],
    })
  })

  it('claims a mount-options job when the poll itself declares the capability', async () => {
    const jobs = [makePendingJob('job-1')]
    const { service, boxRepository } = makeService(jobs, () => true, ['box-job-1'])

    const claimed = await claimPendingJobs(service, 'runner-1', 10, ['volume-mount-options'])

    expect(claimed.map((job) => job.id)).toEqual(['job-1'])
    expect(boxRepository.find).toHaveBeenCalledTimes(1)
  })

  it('still claims ordinary jobs from a poll that declares no capabilities', async () => {
    const jobs = [makePendingJob('job-gated'), makePendingJob('job-plain')]
    const { service, jobRepository } = makeService(jobs, () => true, ['box-job-gated'])

    const claimed = await claimPendingJobs(service, 'runner-1', 10)

    expect(claimed.map((job) => job.id)).toEqual(['job-plain'])
    expect(jobRepository.update).toHaveBeenCalledWith(
      { id: In(['job-plain']), status: JobStatus.PENDING },
      expect.objectContaining({ status: JobStatus.IN_PROGRESS }),
      { returning: ['id'] },
    )
  })

  it('does not let gated jobs starve ordinary jobs queued behind them', async () => {
    const jobs = [makePendingJob('job-gated-1'), makePendingJob('job-gated-2'), makePendingJob('job-plain')]
    const { service, boxRepository } = makeService(jobs, () => true, ['box-job-gated-1', 'box-job-gated-2'])

    // limit 2: the two gated jobs sit ahead of the plain job in createdAt
    // order. Eligibility is applied before the window, so the plain job is
    // claimed instead of the poll returning nothing forever.
    const claimed = await claimPendingJobs(service, 'runner-1', 2)

    expect(claimed.map((job) => job.id)).toEqual(['job-plain'])
    // The classification query covers every BOX job in the batch; gating is
    // applied to the classified set before the window.
    expect(boxRepository.find).toHaveBeenCalledWith({
      where: { id: In(['box-job-gated-1', 'box-job-gated-2', 'box-job-plain']) },
      select: ['id', 'volumes'],
    })
  })
})

function makeStatusService(job: Partial<Job>) {
  const stored = {
    id: 'job-1',
    runnerId: 'runner-1',
    resourceType: ResourceType.BOX,
    resourceId: 'box-job-1',
    type: JobType.CREATE_BOX,
    status: JobStatus.FAILED,
    startedAt: new Date('2026-07-30T04:00:00.000Z'),
    completedAt: new Date('2026-07-30T04:05:00.000Z'),
    createdAt: new Date('2026-07-30T04:00:00.000Z'),
    updatedAt: new Date('2026-07-30T04:05:00.000Z'),
    getPayload: () => null,
    ...job,
  } as unknown as Job
  const manager = {
    findOne: jest.fn().mockResolvedValue(stored),
    save: jest.fn(async (_entity: unknown, value: Job) => value),
  }
  const jobRepository = {
    manager: {
      transaction: async (operation: (m: typeof manager) => Promise<unknown>) => operation(manager),
    },
  }
  const handlers = { handleJobCompletion: jest.fn().mockResolvedValue(undefined) }
  const service = new JobService(jobRepository as any, {} as any, {} as any, handlers as any)
  return { service, handlers }
}

describe('JobService.updateJobStatus same-status redelivery gate', () => {
  // The runner batch path exempts a CREATE_BOX terminal callback from the
  // same-status gate because its handlers write conditionally; the direct
  // update path answers the same callback family, so its FAILED arm carries
  // the same at-least-once exemption.
  it('dispatches a CREATE_BOX FAILED same-status redelivery so a lost handler write can retry', async () => {
    const { service, handlers } = makeStatusService({ type: JobType.CREATE_BOX })

    await service.updateJobStatus('job-1', JobStatus.FAILED, 'runner reported failure again')

    expect(handlers.handleJobCompletion).toHaveBeenCalledWith(expect.objectContaining({ id: 'job-1' }))
  })

  it('keeps the gate closed for a same-status terminal update of a type without at-least-once delivery', async () => {
    const { service, handlers } = makeStatusService({ type: JobType.IMPORT_CHECKPOINT })

    await service.updateJobStatus('job-1', JobStatus.FAILED)

    expect(handlers.handleJobCompletion).not.toHaveBeenCalled()
  })

  it('dispatches a first-time transition as before', async () => {
    const { service, handlers } = makeStatusService({ status: JobStatus.IN_PROGRESS, completedAt: null })

    await service.updateJobStatus('job-1', JobStatus.FAILED, 'runner reported failure')

    expect(handlers.handleJobCompletion).toHaveBeenCalledWith(expect.objectContaining({ id: 'job-1' }))
  })
})

describe('JobService.flushRunnerStatusUpdateBatch EXPORT_CHECKPOINT redelivery', () => {
  // The checkpoint receiver guards its effects with the checkpoint's
  // pessimistic lock and its activeJobId/runnerId checks, so a same-status
  // terminal redelivery whose first dispatch already landed is a no-op there —
  // while a lost first dispatch needs this one to retry.
  it('dispatches a same-status terminal redelivery to the guarded receiver', async () => {
    const jobRepository = {
      query: jest.fn().mockResolvedValue([
        [
          Object.assign(Object.create(Job.prototype) as Job, {
            id: 'job-1',
            runnerId: 'runner-1',
            type: JobType.EXPORT_CHECKPOINT,
            status: JobStatus.COMPLETED,
            previousStatus: JobStatus.COMPLETED,
          }),
        ],
      ]),
      findBy: jest.fn().mockResolvedValue([]),
    }
    const handlers = { handleJobCompletion: jest.fn().mockResolvedValue(undefined) }
    const service = new JobService(jobRepository as any, {} as any, {} as any, handlers as any)
    const waiter = { jobId: 'job-1', runnerId: 'runner-1', resolve: jest.fn(), reject: jest.fn() }

    await (service as any).flushRunnerStatusUpdateBatch(
      [{ jobId: 'job-1', runnerId: 'runner-1', status: JobStatus.COMPLETED }],
      [waiter],
    )

    expect(handlers.handleJobCompletion).toHaveBeenCalledWith(expect.objectContaining({ id: 'job-1' }))
  })

  it('still swallows a same-status terminal row of a gated type', async () => {
    const jobRepository = {
      query: jest.fn().mockResolvedValue([
        [
          Object.assign(Object.create(Job.prototype) as Job, {
            id: 'job-1',
            runnerId: 'runner-1',
            type: JobType.IMPORT_CHECKPOINT,
            status: JobStatus.COMPLETED,
            previousStatus: JobStatus.COMPLETED,
          }),
        ],
      ]),
      findBy: jest.fn().mockResolvedValue([]),
    }
    const handlers = { handleJobCompletion: jest.fn().mockResolvedValue(undefined) }
    const service = new JobService(jobRepository as any, {} as any, {} as any, handlers as any)
    const waiter = { jobId: 'job-1', runnerId: 'runner-1', resolve: jest.fn(), reject: jest.fn() }

    await (service as any).flushRunnerStatusUpdateBatch(
      [{ jobId: 'job-1', runnerId: 'runner-1', status: JobStatus.COMPLETED }],
      [waiter],
    )

    expect(handlers.handleJobCompletion).not.toHaveBeenCalled()
    expect(waiter.resolve).toHaveBeenCalledWith(expect.objectContaining({ id: 'job-1' }))
  })
})

describe('JobService.findJobsForRunner', () => {
  it('keeps numbered pages and seeks by immutable ID for cursor requests', async () => {
    const repository = { findAndCount: jest.fn().mockResolvedValue([[], 0]) }
    const service = new JobService(repository as any, { find: async () => [] } as any, {} as any, {} as any)
    const status = JobStatus.IN_PROGRESS
    const runnerId = 'runner-1'
    await service.findJobsForRunner(runnerId)
    expect(repository.findAndCount).toHaveBeenLastCalledWith({
      where: { runnerId, payload: expect.objectContaining({ type: 'raw' }) },
      order: { createdAt: 'DESC' },
      skip: 0,
      take: 100,
    })
    // Recovery excludes unresolved direct dispatches and unacknowledged
    // extended startups. The caller also needs the extended capability to see those jobs.
    await service.findJobsForRunner(runnerId, status, 2, 100)
    expect(repository.findAndCount).toHaveBeenLastCalledWith({
      where: { runnerId, status, directDispatching: false, payload: expect.objectContaining({ type: 'raw' }) },
      order: { createdAt: 'DESC' },
      skip: 100,
      take: 100,
    })
    const cursor = '00000000-0000-4000-8000-000000000099'
    const controller = new JobController(service)
    await controller.listJobs({ runnerId, role: 'runner' } as RunnerContext, {
      afterId: cursor,
      page: 1,
      limit: 100,
      status,
    })
    expect(repository.findAndCount).toHaveBeenLastCalledWith({
      where: {
        runnerId,
        status,
        id: MoreThan(cursor),
        directDispatching: false,
        payload: expect.objectContaining({ type: 'raw' }),
      },
      order: { id: 'ASC' },
      skip: 0,
      take: 100,
    })
  })

  it('lists other statuses without the direct-dispatching exclusion', async () => {
    const repository = { findAndCount: jest.fn().mockResolvedValue([[], 0]) }
    const service = new JobService(repository as any, { find: async () => [] } as any, {} as any, {} as any)

    await service.findJobsForRunner('runner-1', JobStatus.PENDING)

    expect(repository.findAndCount).toHaveBeenLastCalledWith({
      where: { runnerId: 'runner-1', status: JobStatus.PENDING, payload: expect.objectContaining({ type: 'raw' }) },
      order: { createdAt: 'DESC' },
      skip: 0,
      take: 100,
    })
  })
})

describe('JobService.handleStaleJobs (box operation jobs)', () => {
  it('leaves ineligible box-op jobs pending without starving eligible jobs behind them and expires stale pending box-op jobs', async () => {
    const gatedResize = Object.assign(makePendingJob('job-resize'), {
      type: JobType.RESIZE_BOX,
      updatedAt: new Date(Date.now() - 60 * 60_000),
    })
    const eligibleCreate = makePendingJob('job-create')
    const { service } = makeService([gatedResize, eligibleCreate], (id) => id === 'job-create')

    // Runner without box-resize capability skips gatedResize and claims eligibleCreate behind it.
    const claimed = await claimPendingJobs(service, 'runner-1', 1, [])
    expect(claimed.map((job) => job.id)).toEqual(['job-create'])

    // Stale-job sweep expires the unclaimed PENDING RESIZE_BOX job and dispatches failure completion.
    const handleJobCompletion = jest.fn().mockResolvedValue(undefined)
    const manager = {
      findOne: jest.fn().mockResolvedValue(gatedResize),
      save: jest.fn(async (_entity: unknown, row: Job) => row),
    }
    const jobRepository = {
      find: jest.fn().mockResolvedValueOnce([]).mockResolvedValueOnce([gatedResize]),
      manager: {
        transaction: jest.fn(async (cb: (m: typeof manager) => Promise<Job>) => cb(manager)),
      },
    }
    const sweepService = new JobService(jobRepository as any, {} as any, {} as any, { handleJobCompletion } as any)

    await sweepService.handleStaleJobs()

    expect(gatedResize.status).toBe(JobStatus.FAILED)
    expect(gatedResize.completedAt).toBeInstanceOf(Date)
    expect(handleJobCompletion).toHaveBeenCalledWith(
      expect.objectContaining({ id: 'job-resize', status: JobStatus.FAILED }),
    )
  })
})
