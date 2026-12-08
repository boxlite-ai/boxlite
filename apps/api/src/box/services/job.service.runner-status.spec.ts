/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ConflictException, NotFoundException } from '@nestjs/common'
import { In } from 'typeorm'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import { context, propagation, ROOT_CONTEXT, trace } from '@opentelemetry/api'
import { BasicTracerProvider } from '@opentelemetry/sdk-trace-base'
import { W3CTraceContextPropagator } from '@opentelemetry/core'
import { JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { Job } from '../entities/job.entity'
import { JOB_STATUS_BATCH_MAX_SIZE, JobService } from './job.service'

const jobId = '00000000-0000-4000-8000-000000000001'
const missingJobId = '00000000-0000-4000-8000-000000000002'

function makeJob(status: JobStatus): Job {
  const job = new Job({
    id: jobId,
    type: JobType.START_BOX,
    status,
    runnerId: 'runner-1',
    resourceType: ResourceType.BOX,
    resourceId: 'box-1',
    payload: '{"image":"alpine"}',
  })
  job.resultMetadata = '{"old":true}'
  job.createdAt = new Date('2026-08-10T10:00:00.000Z')
  job.updatedAt = job.createdAt
  job.startedAt = status === JobStatus.PENDING ? null : new Date('2026-08-10T10:00:01.000Z')
  job.completedAt =
    status === JobStatus.COMPLETED || status === JobStatus.FAILED ? new Date('2026-08-10T10:00:02.000Z') : null
  return job
}

function updateRunnerJobStatus(
  service: JobService,
  jobId: string,
  runnerId: string,
  status: JobStatus,
  errorMessage?: string,
  resultMetadata?: string,
): Promise<Job> {
  return service.updateRunnerJobStatus(jobId, runnerId, status, errorMessage, resultMetadata)
}

function makeService(returnedRows: Array<Partial<Job>>, storedJob: Job | null) {
  const entityManager = {
    findOne: jest.fn().mockResolvedValue(storedJob),
    save: jest.fn(async (_entity: unknown, job: Job) => job),
  }
  const jobRepository = {
    query: jest.fn().mockResolvedValue([returnedRows, returnedRows.length]),
    findOneBy: jest.fn().mockResolvedValue(storedJob),
    findBy: jest.fn().mockResolvedValue(storedJob ? [storedJob] : []),
    manager: {
      transaction: jest.fn(async (callback: (manager: typeof entityManager) => Promise<unknown>) =>
        callback(entityManager),
      ),
    },
  }
  const jobStateHandlerService = { handleJobCompletion: jest.fn().mockResolvedValue(undefined) }
  const service = new JobService(jobRepository as any, {} as any, {} as any, jobStateHandlerService as any)
  return { entityManager, jobRepository, jobStateHandlerService, service }
}

describe('JobService.updateRunnerJobStatus', () => {
  const tracerProvider = new BasicTracerProvider()

  beforeAll(() => {
    context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable())
    trace.setGlobalTracerProvider(tracerProvider)
    propagation.setGlobalPropagator(new W3CTraceContextPropagator())
  })

  afterAll(async () => {
    await tracerProvider.shutdown()
    trace.disable()
    propagation.disable()
    context.disable()
  })

  it('logs a completion-handler failure without failing the status update', async () => {
    const storedJob = makeJob(JobStatus.IN_PROGRESS)
    const returnedRow = { ...makeJob(JobStatus.COMPLETED), status: JobStatus.COMPLETED, version: 2 }
    const { service, jobStateHandlerService } = makeService([returnedRow], storedJob)
    jobStateHandlerService.handleJobCompletion.mockRejectedValue(new Error('state handler down'))
    const error = jest.spyOn((service as unknown as { logger: { error: jest.Mock } }).logger, 'error')

    await expect(updateRunnerJobStatus(service, storedJob.id, 'runner', JobStatus.COMPLETED)).resolves.toMatchObject({
      status: JobStatus.COMPLETED,
    })
    await new Promise(setImmediate)
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledTimes(1)
    expect(error).toHaveBeenCalledWith(expect.stringContaining('Error handling job completion'), expect.anything())
  })

  it('uses one conditional UPDATE and restores the returned row to a Job', async () => {
    const storedJob = makeJob(JobStatus.IN_PROGRESS)
    const returnedRow = {
      ...makeJob(JobStatus.COMPLETED),
      status: JobStatus.COMPLETED,
      version: 2,
      resultMetadata: '{"exitCode":0}',
    }
    const { entityManager, jobRepository, jobStateHandlerService, service } = makeService([returnedRow], storedJob)

    const updated = await updateRunnerJobStatus(
      service,
      storedJob.id,
      storedJob.runnerId,
      JobStatus.COMPLETED,
      '',
      '{"exitCode":0}',
    )

    expect(updated).toBeInstanceOf(Job)
    expect(updated.getPayload()).toEqual({ image: 'alpine' })
    expect(updated.getResultMetadata()).toEqual({ exitCode: 0 })
    expect(jobRepository.query).toHaveBeenCalledTimes(1)
    const [sql, params] = jobRepository.query.mock.calls[0]
    expect(sql).toContain('UPDATE job AS j')
    expect(sql).toContain('j."runnerId"=v."runnerId"')
    expect(sql).toContain('version=j.version+1')
    expect(sql).toContain('RETURNING j.*')
    expect(sql).toContain('pg_input_is_valid')
    expect(params).toHaveLength(1)
    expect(JSON.parse(params[0])).toEqual([
      {
        jobId: storedJob.id,
        runnerId: storedJob.runnerId,
        status: JobStatus.COMPLETED,
        errorMessage: null,
        resultMetadata: '{"exitCode":0}',
        now: expect.any(String),
      },
    ])
    expect(jobRepository.manager.transaction).not.toHaveBeenCalled()
    expect(jobRepository.findBy).not.toHaveBeenCalled()
    expect(entityManager.findOne).not.toHaveBeenCalled()
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledWith(updated)
  })

  it('groups concurrent status updates into one PostgreSQL statement', async () => {
    const first = makeJob(JobStatus.COMPLETED)
    const second = {
      ...makeJob(JobStatus.COMPLETED),
      id: '00000000-0000-4000-8000-000000000003',
    }
    const { jobRepository, service } = makeService([first, second], null)

    const [firstResult, secondResult] = await Promise.all([
      updateRunnerJobStatus(service, first.id, first.runnerId, JobStatus.COMPLETED),
      updateRunnerJobStatus(service, second.id, second.runnerId, JobStatus.COMPLETED),
    ])

    expect(firstResult.id).toBe(first.id)
    expect(secondResult.id).toBe(second.id)
    expect(jobRepository.query).toHaveBeenCalledTimes(1)
    const [, params] = jobRepository.query.mock.calls[0]
    expect(JSON.parse(params[0]).map((update: { jobId: string }) => update.jobId)).toEqual([first.id, second.id])
  })

  it('restores each job trace context when a batch completes different boxes', async () => {
    const first = makeJob(JobStatus.COMPLETED)
    const second = {
      ...makeJob(JobStatus.COMPLETED),
      id: '00000000-0000-4000-8000-000000000003',
      resourceId: 'box-2',
    }
    const tracer = tracerProvider.getTracer('job-status-test')
    const requestContexts = [first, second].map((job, index) => {
      const span = tracer.startSpan(`box.create_${index + 1}`)
      const requestContext = trace.setSpan(ROOT_CONTEXT, span)
      job.traceContext = {}
      propagation.inject(requestContext, job.traceContext)
      return { requestContext, traceId: span.spanContext().traceId }
    })
    const completionTraceIds = new Map<string, string | undefined>()
    const { service, jobStateHandlerService } = makeService([first, second], null)
    jobStateHandlerService.handleJobCompletion.mockImplementation(async (job: Job) => {
      completionTraceIds.set(job.id, trace.getActiveSpan()?.spanContext().traceId)
    })

    await Promise.all(
      [first, second].map((job, index) =>
        context.with(requestContexts[index].requestContext, () =>
          updateRunnerJobStatus(service, job.id, job.runnerId, JobStatus.COMPLETED),
        ),
      ),
    )

    expect(completionTraceIds).toEqual(
      new Map([
        [first.id, requestContexts[0].traceId],
        [second.id, requestContexts[1].traceId],
      ]),
    )
    expect(requestContexts[0].traceId).not.toBe(requestContexts[1].traceId)
  })

  it('hides a job owned by another runner as NotFound', async () => {
    const storedJob = makeJob(JobStatus.IN_PROGRESS)
    const { jobRepository, jobStateHandlerService, service } = makeService([], storedJob)

    await expect(updateRunnerJobStatus(service, storedJob.id, 'runner-2', JobStatus.COMPLETED)).rejects.toBeInstanceOf(
      NotFoundException,
    )
    expect(storedJob.status).toBe(JobStatus.IN_PROGRESS)
    expect(jobRepository.query).toHaveBeenCalledTimes(1)
    expect(jobRepository.findBy).toHaveBeenCalledWith({ id: In([storedJob.id]) })
    expect(jobRepository.findBy).toHaveBeenCalledTimes(1)
    expect(jobRepository.manager.transaction).not.toHaveBeenCalled()
    expect(jobStateHandlerService.handleJobCompletion).not.toHaveBeenCalled()
  })

  it('hides a malformed job ID without sending it to PostgreSQL', async () => {
    const { jobRepository, service } = makeService([], null)

    await expect(updateRunnerJobStatus(service, 'not-a-uuid', 'runner-1', JobStatus.COMPLETED)).rejects.toBeInstanceOf(
      NotFoundException,
    )
    expect(jobRepository.query).not.toHaveBeenCalled()
    expect(jobRepository.findOneBy).not.toHaveBeenCalled()
  })

  it('distinguishes a missing job from an invalid transition after zero updated rows', async () => {
    const missing = makeService([], null)
    await expect(
      updateRunnerJobStatus(missing.service, missingJobId, 'runner-1', JobStatus.COMPLETED),
    ).rejects.toBeInstanceOf(NotFoundException)
    expect(missing.jobRepository.query).toHaveBeenCalledTimes(1)
    expect(missing.jobRepository.findBy).toHaveBeenCalledWith({ id: In([missingJobId]) })
    expect(missing.jobRepository.findBy).toHaveBeenCalledTimes(1)

    const completedJob = makeJob(JobStatus.COMPLETED)
    const conflict = makeService([], completedJob)
    await expect(
      updateRunnerJobStatus(conflict.service, completedJob.id, completedJob.runnerId, JobStatus.FAILED),
    ).rejects.toBeInstanceOf(ConflictException)
    expect(conflict.jobRepository.query).toHaveBeenCalledTimes(1)
    expect(conflict.jobRepository.findBy).toHaveBeenCalledWith({ id: In([completedJob.id]) })
    expect(conflict.jobRepository.findBy).toHaveBeenCalledTimes(1)
    expect(conflict.jobStateHandlerService.handleJobCompletion).not.toHaveBeenCalled()
  })

  it('still flushes one update per statement when JOB_STATUS_BATCH_FLUSH_ENABLED is false', async () => {
    const storedJob = makeJob(JobStatus.IN_PROGRESS)
    const returnedRow = { ...makeJob(JobStatus.COMPLETED), status: JobStatus.COMPLETED, version: 2 }
    process.env.JOB_STATUS_BATCH_FLUSH_ENABLED = 'false'
    try {
      const { jobRepository, jobStateHandlerService, service } = makeService([returnedRow], storedJob)

      const updated = await updateRunnerJobStatus(service, storedJob.id, storedJob.runnerId, JobStatus.COMPLETED)

      expect(updated.status).toBe(JobStatus.COMPLETED)
      expect(jobRepository.query).toHaveBeenCalledTimes(1)
      const [, params] = jobRepository.query.mock.calls[0]
      expect(JSON.parse(params[0])).toHaveLength(1)
      expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledWith(updated)
    } finally {
      delete process.env.JOB_STATUS_BATCH_FLUSH_ENABLED
    }
  })

  it('runs one statement per concurrent update when batching is disabled', async () => {
    process.env.JOB_STATUS_BATCH_FLUSH_ENABLED = 'false'
    try {
      const { jobRepository, service } = makeService([], null)
      jobRepository.query
        .mockResolvedValueOnce([[{ ...makeJob(JobStatus.IN_PROGRESS), status: JobStatus.IN_PROGRESS }], 1])
        .mockResolvedValueOnce([[{ ...makeJob(JobStatus.IN_PROGRESS), status: JobStatus.IN_PROGRESS }], 1])

      await Promise.all([
        updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.IN_PROGRESS),
        updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.IN_PROGRESS),
      ])

      expect(jobRepository.query).toHaveBeenCalledTimes(2)
    } finally {
      delete process.env.JOB_STATUS_BATCH_FLUSH_ENABLED
    }
  })

  it('settles identical duplicate updates for one job from a single flushed row', async () => {
    const returnedRow = { ...makeJob(JobStatus.COMPLETED), status: JobStatus.COMPLETED, version: 2 }
    const { jobRepository, jobStateHandlerService, service } = makeService([returnedRow], null)

    const [first, retried] = await Promise.all([
      updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.COMPLETED, '', '{"exitCode":0}'),
      updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.COMPLETED, '', '{"exitCode":0}'),
    ])

    expect(first).toBe(retried)
    expect(jobRepository.query).toHaveBeenCalledTimes(1)
    const [, params] = jobRepository.query.mock.calls[0]
    expect(JSON.parse(params[0])).toHaveLength(1)
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledTimes(1)
  })

  it('flushes differing transitions for one job sequentially in arrival order', async () => {
    const inProgressRow = { ...makeJob(JobStatus.IN_PROGRESS), status: JobStatus.IN_PROGRESS, version: 2 }
    const completedRow = { ...makeJob(JobStatus.COMPLETED), status: JobStatus.COMPLETED, version: 3 }
    const { jobRepository, jobStateHandlerService, service } = makeService([], null)
    jobRepository.query
      .mockResolvedValueOnce([[inProgressRow], 1])
      .mockResolvedValueOnce([[completedRow], 1])

    const [first, second] = await Promise.all([
      updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.IN_PROGRESS),
      updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.COMPLETED),
    ])

    expect(first.status).toBe(JobStatus.IN_PROGRESS)
    expect(second.status).toBe(JobStatus.COMPLETED)
    expect(jobRepository.query).toHaveBeenCalledTimes(2)
    const [, firstParams] = jobRepository.query.mock.calls[0]
    const [, secondParams] = jobRepository.query.mock.calls[1]
    expect(JSON.parse(firstParams[0])).toEqual([expect.objectContaining({ status: JobStatus.IN_PROGRESS })])
    expect(JSON.parse(secondParams[0])).toEqual([expect.objectContaining({ status: JobStatus.COMPLETED })])
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledTimes(1)
  })

  it('slices a burst larger than the batch cap into capped statements', async () => {
    const { jobRepository, service } = makeService([], null)
    jobRepository.query.mockImplementation((sql: string, params: [string]) => {
      const rows = JSON.parse(params[0]).map((v: { jobId: string; runnerId: string; status: JobStatus }) => ({
        id: v.jobId,
        runnerId: v.runnerId,
        status: v.status,
        type: JobType.START_BOX,
        resourceType: ResourceType.BOX,
        resourceId: 'box-1',
        version: 2,
      }))
      return Promise.resolve([rows, rows.length])
    })

    const updates = Array.from({ length: JOB_STATUS_BATCH_MAX_SIZE + 1 }, (_, index) => ({
      id: `00000000-0000-4000-8000-${String(index).padStart(12, '0')}`,
      runnerId: 'runner-1',
    }))
    const settled = await Promise.all(
      updates.map((job) => updateRunnerJobStatus(service, job.id, job.runnerId, JobStatus.IN_PROGRESS)),
    )

    expect(settled).toHaveLength(JOB_STATUS_BATCH_MAX_SIZE + 1)
    expect(jobRepository.query).toHaveBeenCalledTimes(2)
    const [, firstParams] = jobRepository.query.mock.calls[0]
    const [, secondParams] = jobRepository.query.mock.calls[1]
    expect(JSON.parse(firstParams[0])).toHaveLength(JOB_STATUS_BATCH_MAX_SIZE)
    expect(JSON.parse(secondParams[0])).toHaveLength(1)
  })

  it('normalizes uppercase job IDs to the canonical lowercase form', async () => {
    const storedJob = makeJob(JobStatus.IN_PROGRESS)
    const returnedRow = { ...makeJob(JobStatus.COMPLETED), status: JobStatus.COMPLETED, version: 2 }
    const { jobRepository, service } = makeService([returnedRow], storedJob)

    await expect(
      updateRunnerJobStatus(service, storedJob.id.toUpperCase(), storedJob.runnerId, JobStatus.COMPLETED),
    ).resolves.toMatchObject({ status: JobStatus.COMPLETED })

    const [, params] = jobRepository.query.mock.calls[0]
    expect(JSON.parse(params[0])[0].jobId).toBe(storedJob.id)
  })

  it('strips NUL code points so one invalid value cannot fail the batch', async () => {
    const returnedRow = { ...makeJob(JobStatus.FAILED), status: JobStatus.FAILED, version: 2 }
    const { jobRepository, service } = makeService([returnedRow], null)

    await expect(
      updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.FAILED, 'boom\0', '{"a":"x\0y"}'),
    ).resolves.toMatchObject({ status: JobStatus.FAILED })

    const [, params] = jobRepository.query.mock.calls[0]
    expect(JSON.parse(params[0])[0]).toMatchObject({ errorMessage: 'boom', resultMetadata: '{"a":"xy"}' })
  })

  it('classifies every unmatched job with one read instead of one per row', async () => {
    const first = makeJob(JobStatus.IN_PROGRESS)
    const second = { ...makeJob(JobStatus.IN_PROGRESS), id: missingJobId }
    const { jobRepository, service } = makeService([], null)
    jobRepository.findBy.mockResolvedValue([])

    const results = await Promise.allSettled([
      updateRunnerJobStatus(service, first.id, first.runnerId, JobStatus.COMPLETED),
      updateRunnerJobStatus(service, second.id, second.runnerId, JobStatus.COMPLETED),
    ])

    expect(jobRepository.query).toHaveBeenCalledTimes(1)
    expect(jobRepository.findBy).toHaveBeenCalledTimes(1)
    expect(jobRepository.findBy).toHaveBeenCalledWith({ id: In([first.id, second.id]) })
    for (const result of results) {
      expect(result.status).toBe('rejected')
      expect((result as PromiseRejectedResult).reason).toBeInstanceOf(NotFoundException)
    }
  })
})
