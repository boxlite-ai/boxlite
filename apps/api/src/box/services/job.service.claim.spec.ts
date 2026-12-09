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

describe('JobService.findJobsForRunner', () => {
  it('keeps numbered pages and seeks by immutable ID for cursor requests', async () => {
    const repository = { findAndCount: jest.fn().mockResolvedValue([[], 0]) }
    const service = new JobService(repository as any, { find: async () => [] } as any, {} as any, {} as any)
    const status = JobStatus.IN_PROGRESS
    const runnerId = 'runner-1'
    await service.findJobsForRunner(runnerId)
    expect(repository.findAndCount).toHaveBeenLastCalledWith({
      where: { runnerId },
      order: { createdAt: 'DESC' },
      skip: 0,
      take: 100,
    })
    // The IN_PROGRESS listing feeds the startup recovery replay, which must not
    // claim a direct dispatch whose POST may still be in flight: rows still in
    // the direct-dispatching state stay invisible, while every claimed row —
    // however fresh — replays normally after a restart.
    await service.findJobsForRunner(runnerId, status, 2, 100)
    expect(repository.findAndCount).toHaveBeenLastCalledWith({
      where: { runnerId, status, directDispatching: false },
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
      where: { runnerId, status, id: MoreThan(cursor), directDispatching: false },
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
      where: { runnerId: 'runner-1', status: JobStatus.PENDING },
      order: { createdAt: 'DESC' },
      skip: 0,
      take: 100,
    })
  })
})
