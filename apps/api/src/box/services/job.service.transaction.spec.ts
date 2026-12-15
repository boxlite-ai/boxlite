/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ConflictException, Logger, ServiceUnavailableException } from '@nestjs/common'
import { Job } from '../entities/job.entity'
import { JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { JobService } from './job.service'
import { sanitizeBoxError } from '../utils/sanitize-error.util'

function makeJob(status: JobStatus): Job {
  return {
    id: 'job-1',
    runnerId: 'runner-1',
    resourceType: ResourceType.BOX,
    resourceId: 'box-1',
    type: JobType.START_BOX,
    status,
    startedAt: new Date('2026-07-29T04:00:00.000Z'),
    completedAt: status === JobStatus.COMPLETED ? new Date('2026-07-29T04:05:00.000Z') : null,
  } as Job
}

function makeService(transactionalJob: Job) {
  let transactionCommitted = false
  const entityManager = {
    findOne: jest.fn().mockResolvedValue(transactionalJob),
    save: jest.fn(async (_entity: unknown, job: Job) => job),
  }
  const jobRepository = {
    manager: {
      transaction: jest.fn(async (callback: (manager: typeof entityManager) => Promise<unknown>) => {
        const result = await callback(entityManager)
        transactionCommitted = true
        return result
      }),
    },
    findOneBy: jest.fn(),
    find: jest.fn().mockResolvedValue([transactionalJob]),
    save: jest.fn(async (job: Job) => job),
  }
  const jobStateHandlerService = {
    handleJobCompletion: jest.fn(() => {
      expect(transactionCommitted).toBe(true)
      return Promise.resolve()
    }),
  }
  const service = new JobService(
    jobRepository as any,
    { find: async () => [] } as any,
    {} as any,
    jobStateHandlerService as any,
  )
  return { entityManager, jobRepository, jobStateHandlerService, service }
}

describe('JobService rejected direct job failure', () => {
  it('marks FAILED with timestamps and a stripped secret, without completion handling', async () => {
    const job = makeJob(JobStatus.IN_PROGRESS)
    job.type = JobType.CREATE_BOX
    job.payload = '{"image":"alpine","secretCredential":{"token":"private"}}'
    // makeJob builds a plain object; the entity method is what the strip reads.
    ;(job as any).getPayload = () => JSON.parse(job.payload)
    const { entityManager, jobStateHandlerService, service } = makeService(job)

    const result = await service.failJobWithoutCompletion('job-1', 'Runner returned HTTP 500')

    expect(result.status).toBe(JobStatus.FAILED)
    expect(result.errorMessage).toBe('Runner returned HTTP 500')
    expect(result.completedAt).toBeInstanceOf(Date)
    expect(JSON.parse(result.payload as string).secretCredential).toBeUndefined()
    expect(entityManager.save).toHaveBeenCalledTimes(1)
    // The sync loop's catch owns the Box error transition; firing completion
    // handling here would write it a second time and double-release the lock.
    expect(jobStateHandlerService.handleJobCompletion).not.toHaveBeenCalled()
  })

  it('conflicts when the job already reached a terminal state', async () => {
    // FAILED→FAILED is the same-status pass-through; a terminal status rejects
    // the transition outright.
    const { service } = makeService(makeJob(JobStatus.COMPLETED))

    await expect(service.failJobWithoutCompletion('job-1', 'Runner returned HTTP 500')).rejects.toThrow(
      ConflictException,
    )
  })
})

describe('JobService recovery listing', () => {
  it('excludes direct-dispatching rows from the IN_PROGRESS startup listing', async () => {
    const findAndCount = jest.fn().mockResolvedValue([[], 0])
    const service = new JobService({ findAndCount } as any, {} as any, {} as any, {} as any)

    await service.findJobsForRunner('runner-1', JobStatus.IN_PROGRESS)

    // A claimed row of any type replays normally after a restart, however
    // fresh; only a dispatch whose POST may still be in flight stays hidden.
    expect(findAndCount.mock.calls[0][0].where.directDispatching).toBe(false)
    expect(findAndCount.mock.calls[0][0].where.updatedAt).toBeUndefined()
  })

  it('lists other statuses without the direct-dispatching exclusion', async () => {
    const findAndCount = jest.fn().mockResolvedValue([[], 0])
    const service = new JobService({ findAndCount } as any, {} as any, {} as any, {} as any)

    await service.findJobsForRunner('runner-1', JobStatus.PENDING)

    expect(findAndCount.mock.calls[0][0].where.directDispatching).toBeUndefined()
  })
})

describe('JobService direct dispatch state', () => {
  it('clears direct-dispatching only on the matching dispatching row', async () => {
    const query = jest.fn().mockResolvedValue([[], 0])
    const service = new JobService({ query } as any, {} as any, {} as any, {} as any)

    await service.markDirectCreateAccepted('job-1', 'runner-1')

    const [sql, params] = query.mock.calls[0]
    expect(sql).toContain('"directDispatching"=false')
    expect(sql).toContain("j.status='IN_PROGRESS'")
    expect(sql).toContain('j."directDispatching"=true')
    expect(params[0]).toBe('job-1')
    expect(params[1]).toBe('runner-1')
  })
})

describe('JobService direct CREATE_BOX creation', () => {
  it('inserts IN_PROGRESS once with start timestamps and does not notify Redis', async () => {
    const insert = jest.fn(async (job: Job) => job)
    const redis = { lpush: jest.fn() }
    const service = new JobService({ insert } as any, {} as any, redis as any, {} as any)
    const job = await (service.createJob as any)(
      null,
      JobType.CREATE_BOX,
      'runner-1',
      ResourceType.BOX,
      'box-1',
      { image: 'alpine' },
      { direct: true },
    )

    expect(insert).toHaveBeenCalledTimes(1)
    expect(insert).toHaveBeenCalledWith(job)
    expect(job.status).toBe(JobStatus.IN_PROGRESS)
    expect(job.directDispatching).toBe(true)
    expect(job.startedAt).toBeInstanceOf(Date)
    expect(job.updatedAt).toEqual(job.startedAt)
    expect(job.getPayload()).toEqual({ image: 'alpine' })
    expect(redis.lpush).not.toHaveBeenCalled()
  })
})

describe('JobService direct CREATE_BOX requeue', () => {
  it('returns the requeued IN_PROGRESS job to PENDING with startedAt cleared', async () => {
    const query = jest.fn().mockResolvedValue([[{ id: 'job-1' }], 1])
    const service = new JobService({ query } as any, {} as any, {} as any, {} as any)

    await expect(service.requeueDirectCreateJob('job-1', 'runner-1')).resolves.toBe(true)

    expect(query).toHaveBeenCalledTimes(1)
    expect(query.mock.calls[0][1]).toEqual(['job-1', 'runner-1', expect.any(Date)])
    const sql = query.mock.calls[0][0] as string
    expect(sql).toContain("status='PENDING'")
    expect(sql).toContain('"startedAt"=NULL')
    expect(sql).toContain('"directDispatching"=false')
    expect(sql).toContain("j.status='IN_PROGRESS'")
    expect(sql).toContain('j."runnerId"=$2')
  })

  it('reports nothing requeued when the job left IN_PROGRESS', async () => {
    const query = jest.fn().mockResolvedValue([[], 0])
    const service = new JobService({ query } as any, {} as any, {} as any, {} as any)

    await expect(service.requeueDirectCreateJob('job-1', 'runner-1')).resolves.toBe(false)
  })
})

describe('JobService creation diagnostics', () => {
  it('logs the job, runner, resource and database code without logging its payload', async () => {
    const failure = Object.assign(new Error('insert failed'), {
      code: '58000',
      query: 'INSERT INTO job VALUES (?)',
      parameters: ['do-not-log'],
    })
    const jobRepository = { insert: jest.fn().mockRejectedValue(failure) }
    const service = new JobService(jobRepository as any, { find: async () => [] } as any, {} as any, {} as any)
    const log = jest.spyOn(Logger.prototype, 'error').mockImplementation(() => undefined)

    try {
      await expect(
        service.createJob(null, JobType.CREATE_BOX, 'runner-1', ResourceType.BOX, 'box-1', {
          env: { SECRET: 'do-not-log' },
        }),
      ).rejects.toBeInstanceOf(ServiceUnavailableException)
      expect(log).toHaveBeenCalledWith(
        expect.objectContaining({
          event: 'job.create.failed',
          jobType: JobType.CREATE_BOX,
          runnerId: 'runner-1',
          resourceType: ResourceType.BOX,
          resourceId: 'box-1',
          code: '58000',
          errorName: 'Error',
        }),
        'Job creation failed',
      )
      expect(log.mock.calls[0][0]).not.toHaveProperty('err')
      expect(JSON.stringify(log.mock.calls)).not.toContain('do-not-log')
    } finally {
      log.mockRestore()
    }
  })
})

describe('JobService.updateJobStatus transaction boundary', () => {
  it('records a lost Runner job as a platform failure before notifying completion', async () => {
    const job = makeJob(JobStatus.IN_PROGRESS)
    const { entityManager, service } = makeService(job)

    await service.handleStaleJobs()

    const saved = entityManager.save.mock.calls[0][1]
    expect(saved.status).toBe(JobStatus.FAILED)
    expect(saved.errorMessage).toBe('Job timed out - no update received for 10 minutes')
    expect(sanitizeBoxError(saved.errorMessage)).toMatchObject({
      code: 'engine_unavailable',
      recoverable: false,
      runnerReported: false,
    })
  })

  it('locks, validates, and saves the Job in one transaction before completion handling', async () => {
    const job = makeJob(JobStatus.IN_PROGRESS)
    const { entityManager, jobRepository, jobStateHandlerService, service } = makeService(job)

    await expect(service.updateJobStatus(job.id, JobStatus.COMPLETED)).resolves.toBe(job)

    expect(jobRepository.manager.transaction).toHaveBeenCalledTimes(1)
    expect(entityManager.findOne).toHaveBeenCalledWith(Job, {
      where: { id: job.id },
      lock: { mode: 'pessimistic_write' },
    })
    expect(entityManager.save).toHaveBeenCalledWith(Job, job)
    expect(jobRepository.findOneBy).not.toHaveBeenCalled()
    expect(jobRepository.save).not.toHaveBeenCalled()
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledWith(job)
  })

  it('rejects a stale FAILED update when the locked Job was already completed by reconciliation', async () => {
    const lockedJob = makeJob(JobStatus.COMPLETED)
    const staleJob = makeJob(JobStatus.IN_PROGRESS)
    const { entityManager, jobRepository, jobStateHandlerService, service } = makeService(lockedJob)
    jobRepository.findOneBy.mockResolvedValue(staleJob)

    await expect(service.updateJobStatus(lockedJob.id, JobStatus.FAILED, 'stale failure')).rejects.toBeInstanceOf(
      ConflictException,
    )

    expect(jobRepository.manager.transaction).toHaveBeenCalledTimes(1)
    expect(jobRepository.findOneBy).not.toHaveBeenCalled()
    expect(entityManager.save).not.toHaveBeenCalled()
    expect(jobStateHandlerService.handleJobCompletion).not.toHaveBeenCalled()
    expect(lockedJob.status).toBe(JobStatus.COMPLETED)
  })

  it('preserves idempotent completion bookkeeping without re-running the handler', async () => {
    const completedJob = makeJob(JobStatus.COMPLETED)
    const originalCompletedAt = completedJob.completedAt
    const { entityManager, jobStateHandlerService, service } = makeService(completedJob)

    await expect(
      service.updateJobStatus(completedJob.id, JobStatus.COMPLETED, undefined, '{"daemonVersion":"new"}'),
    ).resolves.toBe(completedJob)

    expect(entityManager.save).toHaveBeenCalledWith(Job, completedJob)
    expect(completedJob.completedAt).toEqual(originalCompletedAt)
    expect(completedJob.resultMetadata).toBe('{"daemonVersion":"new"}')
    // A callback repeating the status the job already carries is a redelivery:
    // its completion was handled when the job first reached it.
    expect(jobStateHandlerService.handleJobCompletion).not.toHaveBeenCalled()
  })

  it('handles a failure once and preserves its time when a runner repeats the terminal report', async () => {
    const job = makeJob(JobStatus.IN_PROGRESS)
    const { service, jobStateHandlerService } = makeService(job)

    await service.updateJobStatus(job.id, JobStatus.FAILED, 'runner failed')
    const firstCompletedAt = job.completedAt
    await service.updateJobStatus(job.id, JobStatus.FAILED, 'runner failed again')

    expect(firstCompletedAt).not.toBeNull()
    expect(job.completedAt).toEqual(firstCompletedAt)
    // The repeat is a redelivery: only the first transition runs the handler.
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledTimes(1)
  })
})
