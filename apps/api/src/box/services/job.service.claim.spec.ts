/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Job } from '../entities/job.entity'
import { JobController } from '../controllers/job.controller'
import { RunnerContext } from '../../common/interfaces/runner-context.interface'
import { JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { JobService } from './job.service'
import { In, MoreThan } from 'typeorm'

function makeClaimedRow(id: string): Job {
  return {
    id,
    runnerId: 'runner-1',
    resourceType: ResourceType.BOX,
    resourceId: `box-${id}`,
    type: JobType.CREATE_BOX,
    status: JobStatus.IN_PROGRESS,
    payload: JSON.stringify({ image: 'alpine:latest' }),
    traceContext: { traceparent: '00-trace-01' },
    startedAt: new Date('2026-07-30T04:00:01.000Z'),
    completedAt: null,
    createdAt: new Date('2026-07-30T04:00:00.000Z'),
    updatedAt: new Date('2026-07-30T04:00:01.000Z'),
    version: 2,
  } as unknown as Job
}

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

function makeService(
  pendingJobs: Job[],
  claimMatches: (id: string) => boolean = () => true,
  mountOptionsBoxIds: string[] = [],
) {
  const jobRepository = {
    // Emulate the claim CTE: candidates are the caller's ids still PENDING,
    // and RETURNING reports them already flipped to IN_PROGRESS.
    query: jest.fn().mockImplementation(async (_sql: string, params: [string[], number, Date]) =>
      pendingJobs
        .filter((job) => params[0].includes(job.id))
        .map((job) => ({ ...job, status: JobStatus.IN_PROGRESS, version: (job.version ?? 0) + 1 })),
    ),
    find: jest.fn().mockResolvedValue(pendingJobs),
    update: jest.fn().mockResolvedValue({ raw: pendingJobs.map(({ id }) => ({ id })) }),
    create: jest.fn((row: Job) => row),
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
function claimPendingJobs(service: JobService, runnerId: string, limit = 10, capabilities: string[] = []) {
  return (service as any).claimPendingJobs(runnerId, limit, capabilities) as Promise<
    Array<{ id: string; status: JobStatus }>
  >
}

describe('JobService.claimPendingJobs', () => {
  it('claims and returns jobs in one database statement with row locks and a status guard', async () => {
    const { service, jobRepository } = makeService([makeClaimedRow('job-1')])

    await expect(claimPendingJobs(service, 'runner-1', 10)).resolves.toEqual([
      expect.objectContaining({ id: 'job-1', status: JobStatus.IN_PROGRESS }),
    ])

    expect(jobRepository.query).toHaveBeenCalledTimes(1)
    const [sql, params] = jobRepository.query.mock.calls[0]
    expect(sql).toContain('FOR UPDATE SKIP LOCKED')
    expect(sql).toContain("status='PENDING'")
    expect(sql).toContain('version=j.version+1')
    expect(sql).toContain('RETURNING j.*')
    expect(params).toEqual([['job-1'], 10, expect.any(Date)])
    expect(jobRepository.update).not.toHaveBeenCalled()
  })

  it('maps raw timestamp, JSON and payload fields without invoking the entity constructor', async () => {
    const rows = [makeClaimedRow('job-1')]
    const { service, jobRepository } = makeService(rows)
    jobRepository.create.mockImplementation(() => new (Job as any)())

    const [claimed] = await claimPendingJobs(service, 'runner-1', 10)

    expect(claimed).toEqual(
      expect.objectContaining({
        id: 'job-1',
        createdAt: '2026-07-30T04:00:00.000Z',
        updatedAt: '2026-07-30T04:00:01.000Z',
        payload: JSON.stringify({ image: 'alpine:latest' }),
        traceContext: { traceparent: '00-trace-01' },
      }),
    )
    expect(jobRepository.create).not.toHaveBeenCalled()
    expect(jobRepository.query).toHaveBeenCalledTimes(1)
  })

  it('preserves the order returned by the ordered claim statement', async () => {
    const { service, jobRepository } = makeService([makeClaimedRow('job-first'), makeClaimedRow('job-second')])

    const claimed = await claimPendingJobs(service, 'runner-1', 10)

    expect(claimed.map((job) => job.id)).toEqual(['job-first', 'job-second'])
    expect(jobRepository.query).toHaveBeenCalledTimes(1)
  })

  it('returns an empty batch without a second read', async () => {
    const { service, jobRepository } = makeService([])

    await expect(claimPendingJobs(service, 'runner-1', 10)).resolves.toEqual([])
    expect(jobRepository.find).toHaveBeenCalledTimes(1)
    expect(jobRepository.query).not.toHaveBeenCalled()
  })

  it('propagates a database failure instead of reporting it as a lost race', async () => {
    const { service, jobRepository } = makeService([makeClaimedRow('job-1')])
    jobRepository.query.mockRejectedValueOnce(new Error('deadlock detected'))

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
    // The claim statement only ever sees eligible candidates: the gated job's
    // id is not in the CTE's uuid filter.
    const [sql, params] = jobRepository.query.mock.calls[0]
    expect(sql).toContain('ANY($1::uuid[])')
    expect(params[0]).toEqual(['job-plain'])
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
    await service.findJobsForRunner(runnerId, status, 2, 100)
    expect(repository.findAndCount).toHaveBeenLastCalledWith({
      where: { runnerId, status },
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
      where: { runnerId, status, id: MoreThan(cursor) },
      order: { id: 'ASC' },
      skip: 0,
      take: 100,
    })
  })
})
