/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ConflictException, NotFoundException, ServiceUnavailableException } from '@nestjs/common'
import { In } from 'typeorm'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import { context, createContextKey, propagation, ROOT_CONTEXT, trace } from '@opentelemetry/api'
import { BasicTracerProvider, ReadableSpan } from '@opentelemetry/sdk-trace-base'
import { DatabaseTelemetry } from '../../common/utils/database-telemetry'
import { describePgQuery } from '../../common/utils/pg-operation'
import { W3CTraceContextPropagator } from '@opentelemetry/core'
import { JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { Job } from '../entities/job.entity'
import { BoxRepository } from '../repositories/box.repository'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { JobStateHandlerService } from './job-state-handler.service'
import { JOB_STATUS_BATCH_MAX_SIZE, JOB_STATUS_BATCH_MAX_WAIT_MS, JobService } from './job.service'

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
  reportedImageDigest?: string,
): Promise<Job> {
  return service.updateRunnerJobStatus(jobId, runnerId, status, errorMessage, resultMetadata, reportedImageDigest)
}

function makeService(returnedRows: Array<Partial<Job> & { previousStatus?: JobStatus }>, storedJob: Job | null) {
  const query = jest.fn().mockResolvedValue([returnedRows, returnedRows.length])
  const entityManager = {
    query,
    findOne: jest.fn().mockResolvedValue(storedJob),
    save: jest.fn(async (_entity: unknown, job: Job) => job),
  }
  const jobRepository = {
    query,
    findOneBy: jest.fn().mockResolvedValue(storedJob),
    findBy: jest.fn().mockResolvedValue(storedJob ? [storedJob] : []),
    manager: {
      query,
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
  // InMemorySpanExporter schedules a timer per export, hiding the flush timer count.
  const spans: ReadableSpan[] = []
  const tracerProvider = new BasicTracerProvider({
    spanProcessors: [
      {
        onStart: () => undefined,
        onEnd: (span) => spans.push(span),
        forceFlush: async () => undefined,
        shutdown: async () => undefined,
      },
    ],
  })
  beforeEach(() => {
    spans.length = 0
  })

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

    await expect(
      updateRunnerJobStatus(service, storedJob.id, storedJob.runnerId, JobStatus.COMPLETED),
    ).resolves.toMatchObject({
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
    expect(sql).toContain('WITH input AS')
    // The pre-update status is read under the row lock and the UPDATE joins it,
    // so overlapping terminal callbacks serialize and judge the transition
    // against the committed status instead of their own snapshot.
    expect(sql).toContain('previous AS (')
    expect(sql).toContain('FOR UPDATE')
    expect(sql).toContain('UPDATE job AS j')
    expect(sql).toContain('j."runnerId"=v."runnerId"')
    expect(sql).toContain('p.status=v.status')
    expect(sql).toContain('version=j.version+1')
    expect(sql).toContain('RETURNING j.*')
    expect(sql).toContain('AS "previousStatus"')
    // The runner-reported digest rides the batch input as its own column and
    // returns with the row for the completion dispatch to pin.
    expect(sql).toContain('"reportedImageDigest" text')
    expect(sql).toContain('v."reportedImageDigest" AS "reportedImageDigest"')
    expect(sql).toContain('pg_input_is_valid')
    expect(params).toHaveLength(1)
    expect(JSON.parse(params[0])).toEqual([
      {
        jobId: storedJob.id,
        runnerId: storedJob.runnerId,
        status: JobStatus.COMPLETED,
        errorMessage: null,
        resultMetadata: '{"exitCode":0}',
        reportedImageDigest: null,
        now: expect.any(String),
      },
    ])
    expect(jobRepository.manager.transaction).toHaveBeenCalledTimes(1)
    expect(jobRepository.findBy).not.toHaveBeenCalled()
    expect(entityManager.findOne).not.toHaveBeenCalled()
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledWith(updated)
  })

  // The digest is the callback pin channel's load-bearing value: a batch row
  // carrying one must reach the completion dispatch as the second argument,
  // and the batch input must carry the digest as a non-null column. A
  // regression in either would silently disable callback pins behind a fully
  // green suite — the SQL `toContain` assertions above only pin the column
  // names, not the value flow.
  it('dispatches a reported digest to the completion handler with the returned row', async () => {
    const storedJob = makeJob(JobStatus.IN_PROGRESS)
    const digest = 'sha256:' + 'a'.repeat(64)
    const returnedRow = {
      ...makeJob(JobStatus.COMPLETED),
      status: JobStatus.COMPLETED,
      version: 2,
      reportedImageDigest: digest,
    }
    const { entityManager, jobRepository, jobStateHandlerService, service } = makeService([returnedRow], storedJob)

    const updated = await updateRunnerJobStatus(
      service,
      storedJob.id,
      storedJob.runnerId,
      JobStatus.COMPLETED,
      '',
      '{"exitCode":0}',
      digest,
    )

    expect(updated).toBeInstanceOf(Job)
    const [sql, params] = jobRepository.query.mock.calls[0]
    expect(sql).toContain('RETURNING j.*')
    expect(JSON.parse(params[0])).toEqual([
      {
        jobId: storedJob.id,
        runnerId: storedJob.runnerId,
        status: JobStatus.COMPLETED,
        errorMessage: null,
        resultMetadata: '{"exitCode":0}',
        reportedImageDigest: digest,
        now: expect.any(String),
      },
    ])
    await new Promise(setImmediate)
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledWith(
      expect.objectContaining({ id: storedJob.id, reportedImageDigest: digest }),
      digest,
    )
    expect(entityManager.findOne).not.toHaveBeenCalled()
  })

  // The idempotent success branch stays: a runner that retries its terminal
  // callback still gets the row back (its 200) — but the completion was
  // handled when the job first reached that status, so the handler is not
  // re-run, which is exactly what the locked pre-update status answers: the
  // retry's own `previous` read returns the committed status under the row
  // lock, so `previousStatus` equals the status it repeats.
  it('skips the completion handler when a non-CREATE_BOX callback repeats an already-terminal status', async () => {
    const storedJob = makeJob(JobStatus.COMPLETED)
    const retryRow = { ...makeJob(JobStatus.COMPLETED), version: 3, previousStatus: JobStatus.COMPLETED }
    const { jobRepository, jobStateHandlerService, service } = makeService([retryRow], storedJob)

    await updateRunnerJobStatus(service, storedJob.id, storedJob.runnerId, JobStatus.COMPLETED)

    expect(jobRepository.query).toHaveBeenCalledTimes(1)
    const [sql] = jobRepository.query.mock.calls[0]
    expect(sql).toContain('WITH input AS')
    expect(sql).toContain('previous AS (')
    expect(sql).toContain('FOR UPDATE')
    expect(sql).toContain('AS "previousStatus"')
    expect(jobStateHandlerService.handleJobCompletion).not.toHaveBeenCalled()
  })

  it('invokes the completion handler once per unique transition', async () => {
    const storedJob = makeJob(JobStatus.IN_PROGRESS)
    const firstRow = {
      ...makeJob(JobStatus.COMPLETED),
      status: JobStatus.COMPLETED,
      version: 2,
      previousStatus: JobStatus.IN_PROGRESS,
    }
    const { jobRepository, jobStateHandlerService, service } = makeService([firstRow], storedJob)

    await updateRunnerJobStatus(service, storedJob.id, storedJob.runnerId, JobStatus.COMPLETED)
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledTimes(1)

    jobRepository.query.mockResolvedValue([[{ ...firstRow, version: 3, previousStatus: JobStatus.COMPLETED }], 1])
    await updateRunnerJobStatus(service, storedJob.id, storedJob.runnerId, JobStatus.COMPLETED)
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledTimes(1)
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

  it('restores each extended startup trace after one shared, linked transaction', async () => {
    const tracer = tracerProvider.getTracer('startup')
    const jobs = [jobId, missingJobId].map((id, i) => {
      const job = makeJob(JobStatus.IN_PROGRESS)
      job.id = id
      job.resourceId = `box-${i}`
      job.payload = '{"outbound":{"mode":"enabled"}}'
      const parent = tracer.startSpan(`saved-${i}`)
      job.traceContext = {}
      propagation.inject(trace.setSpan(ROOT_CONTEXT, parent), job.traceContext)
      parent.end()
      return job
    })
    const { service, jobRepository, jobStateHandlerService } = makeService([], null)
    new DatabaseTelemetry({
      options: { type: 'postgres' },
      driver: {},
      manager: jobRepository.manager,
    } as never).onModuleInit()
    jobRepository.findBy.mockResolvedValue(jobs)
    Object.assign(jobStateHandlerService, {
      settleStartup: async (job: Job) => tracer.startSpan(`settle-${job.resourceId}`).end(),
    })
    await Promise.all(jobs.map((job) => updateRunnerJobStatus(service, job.id, job.runnerId, JobStatus.COMPLETED)))
    const byName = (name: string) => {
      const span = spans.find((span) => span.name === name)
      if (!span) throw new Error(`Missing span: ${name}`)
      return span
    }
    for (const [i, job] of jobs.entries()) {
      expect(byName(`settle-${job.resourceId}`).parentSpanContext?.spanId).toBe(
        byName(`saved-${i}`).spanContext().spanId,
      )
    }
    const reports = spans.filter((span) => span.name === 'box.job_status_update')
    expect(reports).toHaveLength(2)
    const batch = byName('box.job_status_batch_pg_txn')
    expect([batch.parentSpanContext?.spanId, ...batch.links.map((link) => link.context.spanId)].sort()).toEqual(
      reports.map((span) => span.spanContext().spanId).sort(),
    )
    for (const report of reports) {
      expect(report.attributes).toMatchObject({
        batch_size: 2,
        queue_wait_ms: expect.any(Number),
        batch_write_ms: expect.any(Number),
      })
    }
  })

  it('restores an expired startup trace and scopes its transaction name to the Box write', async () => {
    const job = makeJob(JobStatus.IN_PROGRESS)
    job.payload = '{"outbound":{"mode":"enabled"}}'
    job.updatedAt = new Date(0)
    const saved = tracerProvider.getTracer('test').startSpan('saved')
    job.traceContext = {}
    propagation.inject(trace.setSpan(ROOT_CONTEXT, saved), job.traceContext)
    saved.end()
    const box = {
      state: 'starting',
      organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
      assertValid: jest.fn(),
      enforceInvariants: () => ({}),
    }
    const builder = {
      update: jest.fn().mockReturnThis(),
      set: jest.fn().mockReturnThis(),
      where: jest.fn().mockReturnThis(),
      returning: jest.fn().mockReturnThis(),
      execute: jest.fn().mockResolvedValue({ raw: [] }),
    }
    const current = Object.assign(makeJob(JobStatus.IN_PROGRESS), job)
    const tx = {
      findOne: async (entity: unknown) => (entity === Job ? current : box),
      save: jest.fn(),
      createQueryBuilder: () => builder,
    }
    const manager = { transaction: async (fn: (em: typeof tx) => Promise<void>) => fn(tx) }
    new DatabaseTelemetry({ options: { type: 'postgres' }, driver: {}, manager } as never).onModuleInit()
    const boxes = Object.assign(Object.create(BoxRepository.prototype), {
      repository: { manager },
      upsertLastActivity: jest.fn(),
      invalidateLookupCacheOnUpdate: jest.fn(),
      emitUpdateEvents: () => void manager.transaction(async () => undefined),
      afterBoxWrite: async () => manager.transaction(async () => undefined),
    })
    const handler = Object.assign(Object.create(JobStateHandlerService.prototype), { boxRepository: boxes })
    const jobs = { find: jest.fn().mockResolvedValueOnce([job]).mockResolvedValueOnce([]) }
    await new JobService(jobs as never, {} as never, {} as never, handler).handleStaleJobs()
    expect(tx.save).toHaveBeenCalledWith(Job, expect.objectContaining({ status: JobStatus.FAILED }))
    expect(box.state).toBe('error')
    const transactions = spans.filter((s) => s.attributes['db.transaction.outcome'])
    expect({
      parent: transactions[0]?.parentSpanContext?.spanId,
      names: transactions.map((s) => s.name),
    }).toEqual({
      parent: saved.spanContext().spanId,
      names: ['box.startup_settle_pg_txn', 'db.transaction', 'db.transaction'],
    })
  })

  describe.each(['claim', 'terminal', 'unmatched'])('pool context after a %s report', (path) => {
    it.each([false, true])('releases batch waiters even without a driver span, failure=%s', async (fail) => {
      const job = makeJob(path === 'terminal' ? JobStatus.COMPLETED : JobStatus.IN_PROGRESS)
      const { service, jobRepository } = makeService([], null)
      const key = createContextKey('boxlite.pg.operation')
      let inherited = ROOT_CONTEXT
      const statement = path === 'unmatched' ? jobRepository.findBy : jobRepository.query
      statement.mockImplementation(async () => {
        inherited = context.active()
        if (fail) throw new Error('statement failed')
        return path === 'unmatched' ? [] : [[job], 1]
      })
      const result = updateRunnerJobStatus(service, job.id, job.runnerId, job.status)
      if (fail) await expect(result).rejects.toThrow('statement failed')
      else if (path === 'unmatched') await expect(result).rejects.toBeInstanceOf(NotFoundException)
      else await expect(result).resolves.toMatchObject({ id: job.id })
      expect(inherited.getValue(key)).toBeDefined()
      expect(inherited.getValue(key)).not.toHaveProperty('participants', expect.any(Array))
    })
  })

  it('keeps every Job linked when duplicate reports exceed the SDK link limit', async () => {
    const jobs = Array.from({ length: JOB_STATUS_BATCH_MAX_SIZE }, (_, i) =>
      Object.assign(makeJob(JobStatus.IN_PROGRESS), { id: `00000000-0000-4000-8000-${String(i).padStart(12, '0')}` }),
    )
    const { service, jobRepository } = makeService([], null)
    const tracer = tracerProvider.getTracer('test')
    jobRepository.query.mockImplementation(async () => {
      const statement = tracer.startSpan('pg.query:UPDATE')
      describePgQuery(statement)
      statement.end()
      return [jobs, jobs.length]
    })
    const report = (job: Job) => updateRunnerJobStatus(service, job.id, job.runnerId, JobStatus.IN_PROGRESS)
    const distinct = (job: Job) =>
      tracer.startActiveSpan(job.id, async (parent) => {
        await report(job)
        parent.end()
      })
    const first = jobs.slice(0, 3).map(distinct)
    const duplicates = Array.from({ length: 130 - jobs.length }, () => report(jobs[2]))
    await Promise.all([...first, ...duplicates, ...jobs.slice(3).map(distinct)])
    expect(jobRepository.query).toHaveBeenCalledTimes(1)
    const batch = spans.find((s) => s.name === 'box.job_status_batch_pg_query')
    const reports = spans.filter((s) => s.name === 'box.job_status_update')
    expect(reports).toHaveLength(130)
    expect(reports.filter((s) => s.links[0]?.context.spanId === batch?.spanContext().spanId)).toHaveLength(129)
    expect(batch?.links).toHaveLength(128)
    expect(batch?.links.map((link) => link.context.traceId)).toEqual(
      expect.arrayContaining(jobs.slice(1).map((job) => spans.find((s) => s.name === job.id)?.spanContext().traceId)),
    )
    expect(batch?.attributes['batch.links_omitted']).toBe(1)
    expect(batch?.droppedLinksCount).toBe(0)
  })

  it('parents consecutive claim-only batches to their own reports even when the timer belongs to the first', async () => {
    const job = makeJob(JobStatus.IN_PROGRESS)
    const { service, jobRepository } = makeService([], null)
    const tracer = tracerProvider.getTracer('test')
    jobRepository.query.mockImplementation(async () => {
      const statement = tracer.startSpan('pg.query:UPDATE')
      describePgQuery(statement)
      statement.end()
      return [[job], 1]
    })
    await Promise.all(
      ['a', 'a', 'b'].map((metadata) =>
        updateRunnerJobStatus(service, job.id, job.runnerId, JobStatus.IN_PROGRESS, undefined, metadata),
      ),
    )
    const reports = spans.filter((span) => span.name === 'box.job_status_update')
    const statements = spans.filter((span) => span.name === 'box.job_status_batch_pg_query')
    expect(reports).toHaveLength(3)
    expect(statements).toHaveLength(2)
    expect(statements[0].parentSpanContext?.spanId).toBe(reports[0].spanContext().spanId)
    expect(statements[0].links.map((link) => link.context.spanId)).toEqual([reports[1].spanContext().spanId])
    expect(reports[1].links.map((link) => link.context.spanId)).toEqual([statements[0].spanContext().spanId])
    expect(statements[1].parentSpanContext?.spanId).toBe(reports[2].spanContext().spanId)
    expect(statements[1].links).toHaveLength(0)
    expect(reports.every((span) => span.attributes.batch_size === 1)).toBe(true)
  })

  it('restores each job trace context when a batch completes different boxes', async () => {
    const first = makeJob(JobStatus.COMPLETED)
    const second = {
      ...makeJob(JobStatus.COMPLETED),
      id: '00000000-0000-4000-8000-000000000003',
      resourceId: 'box-2',
    }
    const tracer = tracerProvider.getTracer('job-status-test')
    // The saved (job.traceContext) and the request (caller) traces must use
    // different trace IDs: a regression that forwards the caller's context
    // instead of restoring the saved one would otherwise still pass.
    const savedContexts = [first, second].map((_job, index) => {
      const span = tracer.startSpan(`saved_job_${index + 1}`)
      const savedContext = trace.setSpan(ROOT_CONTEXT, span)
      return { savedContext, savedTraceId: span.spanContext().traceId }
    })
    first.traceContext = {}
    propagation.inject(savedContexts[0].savedContext, first.traceContext)
    second.traceContext = {}
    propagation.inject(savedContexts[1].savedContext, second.traceContext)
    const requestContexts = [first, second].map((_job, index) => {
      const span = tracer.startSpan(`status_request_${index + 1}`)
      const requestContext = trace.setSpan(ROOT_CONTEXT, span)
      return { requestContext, requestTraceId: span.spanContext().traceId }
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

    // The completion handlers observed exactly the saved job trace IDs —
    // never the caller's request traces.
    expect(completionTraceIds).toEqual(
      new Map([
        [first.id, savedContexts[0].savedTraceId],
        [second.id, savedContexts[1].savedTraceId],
      ]),
    )
    expect(savedContexts[0].savedTraceId).not.toBe(requestContexts[0].requestTraceId)
    expect(savedContexts[1].savedTraceId).not.toBe(requestContexts[1].requestTraceId)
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
    expect(jobRepository.manager.transaction).toHaveBeenCalledTimes(1)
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

  const disableBatching = (): (() => void) => {
    const previous = process.env.JOB_STATUS_BATCH_FLUSH_ENABLED
    process.env.JOB_STATUS_BATCH_FLUSH_ENABLED = 'false'
    return () => {
      if (previous === undefined) delete process.env.JOB_STATUS_BATCH_FLUSH_ENABLED
      else process.env.JOB_STATUS_BATCH_FLUSH_ENABLED = previous
    }
  }

  it('still flushes one update per statement when JOB_STATUS_BATCH_FLUSH_ENABLED is false', async () => {
    const storedJob = makeJob(JobStatus.IN_PROGRESS)
    const returnedRow = { ...makeJob(JobStatus.COMPLETED), status: JobStatus.COMPLETED, version: 2 }
    const restoreEnv = disableBatching()
    try {
      const { jobRepository, jobStateHandlerService, service } = makeService([returnedRow], storedJob)

      const updated = await updateRunnerJobStatus(service, storedJob.id, storedJob.runnerId, JobStatus.COMPLETED)

      expect(updated.status).toBe(JobStatus.COMPLETED)
      expect(jobRepository.query).toHaveBeenCalledTimes(1)
      const [, params] = jobRepository.query.mock.calls[0]
      expect(JSON.parse(params[0])).toHaveLength(1)
      expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledWith(updated)
    } finally {
      restoreEnv()
    }
  })

  it('runs one statement per concurrent update when batching is disabled, without a shared gate', async () => {
    const restoreEnv = disableBatching()
    try {
      const { jobRepository, service } = makeService([], null)
      // Hold the first statement open: the second must start while it is still
      // pending, proving the kill switch bypasses any shared serialization.
      let releaseFirst!: (value: [Job[], number]) => void
      const firstQuery = new Promise<[Job[], number]>((resolve) => (releaseFirst = resolve))
      const readyRow = { ...makeJob(JobStatus.IN_PROGRESS), status: JobStatus.IN_PROGRESS, version: 2 }
      jobRepository.query
        .mockImplementationOnce(() => firstQuery)
        .mockImplementationOnce(() => Promise.resolve([[readyRow], 1]))

      const first = updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.IN_PROGRESS)
      const second = updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.IN_PROGRESS)

      expect(jobRepository.query).toHaveBeenCalledTimes(2)
      releaseFirst([[readyRow as unknown as Job], 1])
      await Promise.all([first, second])
    } finally {
      restoreEnv()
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
    jobRepository.query.mockResolvedValueOnce([[inProgressRow], 1]).mockResolvedValueOnce([[completedRow], 1])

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
    // The id must contain a-f letters, otherwise toUpperCase is a no-op and
    // the test cannot distinguish normalization from identity.
    const mixedCaseJobId = '0000000a-0000-4b0c-8abc-00000000d001'
    const returnedRow = { ...makeJob(JobStatus.COMPLETED), id: mixedCaseJobId, status: JobStatus.COMPLETED, version: 2 }
    const { jobRepository, service } = makeService([returnedRow], null)

    await expect(
      updateRunnerJobStatus(service, mixedCaseJobId.toUpperCase(), 'runner-1', JobStatus.COMPLETED),
    ).resolves.toMatchObject({ status: JobStatus.COMPLETED })

    const [, params] = jobRepository.query.mock.calls[0]
    expect(JSON.parse(params[0])[0].jobId).toBe(mixedCaseJobId)
  })

  it('never resolves a waiter from another runner that joined the same jobId', async () => {
    const storedJob = makeJob(JobStatus.IN_PROGRESS)
    const returnedRow = { ...makeJob(JobStatus.COMPLETED), status: JobStatus.COMPLETED, version: 2 }
    const { jobRepository, jobStateHandlerService, service } = makeService([returnedRow], storedJob)

    // Owning runner enqueues first; a different runner posts the same jobId and
    // payload inside the batch window. The join is refused (runnerId is part of
    // the payload match), so the foreign entry flushes separately and is
    // classified as NotFound for that runner.
    jobRepository.query.mockResolvedValueOnce([[returnedRow], 1]).mockResolvedValueOnce([[], 0])
    const [owner, intruder] = await Promise.allSettled([
      updateRunnerJobStatus(service, storedJob.id, 'runner-1', JobStatus.COMPLETED),
      updateRunnerJobStatus(service, storedJob.id, 'runner-2', JobStatus.COMPLETED),
    ])

    expect(owner.status).toBe('fulfilled')
    expect((owner as PromiseFulfilledResult<Job>).value).toMatchObject({ status: JobStatus.COMPLETED })
    expect(intruder.status).toBe('rejected')
    expect((intruder as PromiseRejectedResult).reason).toBeInstanceOf(NotFoundException)
    expect(jobRepository.query).toHaveBeenCalledTimes(2)
    const [, firstParams] = jobRepository.query.mock.calls[0]
    const [, secondParams] = jobRepository.query.mock.calls[1]
    expect(JSON.parse(firstParams[0])[0].runnerId).toBe('runner-1')
    expect(JSON.parse(secondParams[0])[0].runnerId).toBe('runner-2')
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledTimes(1)
  })

  it('does not reject the owning runner when a foreign runner enqueued first', async () => {
    const storedJob = makeJob(JobStatus.IN_PROGRESS)
    const returnedRow = { ...makeJob(JobStatus.COMPLETED), status: JobStatus.COMPLETED, version: 2 }
    const { jobRepository, service } = makeService([], storedJob)
    // The foreign runner's statement matches zero rows (it does not own the
    // job); the owner's statement runs separately after it and matches.
    jobRepository.query.mockResolvedValueOnce([[], 0]).mockResolvedValueOnce([[returnedRow], 1])

    const [intruder, owner] = await Promise.allSettled([
      updateRunnerJobStatus(service, storedJob.id, 'runner-2', JobStatus.COMPLETED),
      updateRunnerJobStatus(service, storedJob.id, 'runner-1', JobStatus.COMPLETED),
    ])

    expect(owner.status).toBe('fulfilled')
    expect((owner as PromiseFulfilledResult<Job>).value).toMatchObject({ status: JobStatus.COMPLETED })
    expect(intruder.status).toBe('rejected')
    expect((intruder as PromiseRejectedResult).reason).toBeInstanceOf(NotFoundException)
    // Two statements: the foreign runner's row first, then the owner's.
    expect(jobRepository.query).toHaveBeenCalledTimes(2)
    const [, firstParams] = jobRepository.query.mock.calls[0]
    const [, secondParams] = jobRepository.query.mock.calls[1]
    expect(JSON.parse(firstParams[0])[0].runnerId).toBe('runner-2')
    expect(JSON.parse(secondParams[0])[0].runnerId).toBe('runner-1')
  })

  it('keeps non-contiguous updates in arrival order instead of coalescing across a differing entry', async () => {
    const { jobRepository, service } = makeService([], null)
    const inProgressRow = { ...makeJob(JobStatus.IN_PROGRESS), status: JobStatus.IN_PROGRESS, version: 2 }
    const completedRow = { ...makeJob(JobStatus.COMPLETED), status: JobStatus.COMPLETED, version: 3 }
    jobRepository.query
      .mockResolvedValueOnce([[inProgressRow], 1])
      .mockResolvedValueOnce([[completedRow], 1])
      .mockResolvedValueOnce([[], 0])
    const completedJob = makeJob(JobStatus.COMPLETED)
    jobRepository.findBy.mockResolvedValue([completedJob])

    const first = updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.IN_PROGRESS, 'm1')
    const second = updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.COMPLETED)
    const third = updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.IN_PROGRESS, 'm1')
    const [firstResult, secondResult, thirdResult] = await Promise.allSettled([first, second, third])

    expect(firstResult.status).toBe('fulfilled')
    expect((firstResult as PromiseFulfilledResult<Job>).value.status).toBe(JobStatus.IN_PROGRESS)
    expect(secondResult.status).toBe('fulfilled')
    expect((secondResult as PromiseFulfilledResult<Job>).value.status).toBe(JobStatus.COMPLETED)
    // The third update arrives after COMPLETED committed: a 409, not a stale
    // IN_PROGRESS resolution borrowed from the first statement.
    expect(thirdResult.status).toBe('rejected')
    expect((thirdResult as PromiseRejectedResult).reason).toBeInstanceOf(ConflictException)
    expect(jobRepository.query).toHaveBeenCalledTimes(3)
    const [, firstParams] = jobRepository.query.mock.calls[0]
    expect(JSON.parse(firstParams[0])).toEqual([expect.objectContaining({ status: JobStatus.IN_PROGRESS })])
    const [, secondParams] = jobRepository.query.mock.calls[1]
    expect(JSON.parse(secondParams[0])).toEqual([expect.objectContaining({ status: JobStatus.COMPLETED })])
    const [, thirdParams] = jobRepository.query.mock.calls[2]
    expect(JSON.parse(thirdParams[0])).toEqual([expect.objectContaining({ status: JobStatus.IN_PROGRESS })])
  })

  it('starts the flush synchronously when the batch cap is reached', async () => {
    jest.useFakeTimers()
    try {
      const { jobRepository, service } = makeService([], null)
      jobRepository.query.mockImplementation((sql: string, params: [string]) => {
        const rows = JSON.parse(params[0]).map((v: { jobId: string; runnerId: string; status: JobStatus }) => ({
          id: v.jobId,
          runnerId: v.runnerId,
          status: v.status,
          version: 2,
        }))
        return Promise.resolve([rows, rows.length])
      })

      const updates = Array.from({ length: JOB_STATUS_BATCH_MAX_SIZE }, (_, index) => ({
        id: `00000000-0000-4000-8000-${String(index).padStart(12, '0')}`,
        runnerId: 'runner-1',
      }))
      const settled = Promise.all(
        updates.map((job) => updateRunnerJobStatus(service, job.id, job.runnerId, JobStatus.IN_PROGRESS)),
      )

      // Without advancing timers: the cap flush starts synchronously, so the
      // statement runs before any 0ms (clamped >= 1ms) timer could fire — a
      // burst arriving faster than 1ms cannot push the flush back forever.
      await settled
      expect(jobRepository.query).toHaveBeenCalledTimes(1)
      expect(jest.getTimerCount()).toBe(0)
    } finally {
      jest.useRealTimers()
    }
  })

  it('settles an in-flight flush and queued waiters on destroy, then rejects post-destroy calls', async () => {
    // Fake timers make the timer-count assertion meaningful.
    jest.useFakeTimers()
    try {
      const storedJob = makeJob(JobStatus.IN_PROGRESS)
      const returnedRow = { ...makeJob(JobStatus.IN_PROGRESS), status: JobStatus.IN_PROGRESS, version: 2 }
      const { jobRepository, service } = makeService([returnedRow], storedJob)
      // Deferred query: hold the flush in flight until the test releases it.
      let releaseQuery!: (value: [Job[], number]) => void
      const deferred = new Promise<[Job[], number]>((resolve) => (releaseQuery = resolve))
      jobRepository.query.mockImplementation(() => deferred)

      const inFlight = updateRunnerJobStatus(service, storedJob.id, storedJob.runnerId, JobStatus.IN_PROGRESS)
      jest.advanceTimersByTime(JOB_STATUS_BATCH_MAX_WAIT_MS) // flush starts; query pending
      const queued = updateRunnerJobStatus(service, missingJobId, storedJob.runnerId, JobStatus.IN_PROGRESS) // gated behind the in-flight flush

      service.onModuleDestroy()

      // Destroy settles queued callers immediately; the in-flight flush owns
      // its waiter and must still settle it normally when the query returns.
      await expect(queued).rejects.toBeInstanceOf(ServiceUnavailableException)
      // The flush still completes and finally() must not schedule another
      // flush after destroy.
      releaseQuery([[returnedRow as unknown as Job], 1])
      await expect(inFlight).resolves.toMatchObject({ status: JobStatus.IN_PROGRESS })
      await jest.advanceTimersByTimeAsync(1)
      expect(jest.getTimerCount()).toBe(0)
      // Post-destroy calls are refused at the entry, before enqueueing.
      await expect(
        updateRunnerJobStatus(service, storedJob.id, storedJob.runnerId, JobStatus.IN_PROGRESS),
      ).rejects.toBeInstanceOf(ServiceUnavailableException)
      expect(jobRepository.query).toHaveBeenCalledTimes(1)
    } finally {
      jest.useRealTimers()
    }
  })

  it('strips NUL code points and lone surrogates so one invalid value cannot fail the batch', async () => {
    const returnedRow = { ...makeJob(JobStatus.FAILED), status: JobStatus.FAILED, version: 2 }
    const { jobRepository, service } = makeService([returnedRow], null)

    await expect(
      updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.FAILED, 'boom\0\ud800', '{"a":"x\0y\udfff"}'),
    ).resolves.toMatchObject({ status: JobStatus.FAILED })

    const [, params] = jobRepository.query.mock.calls[0]
    // \ud800/\udfff are unpaired surrogates: JSON.stringify would emit them as
    // escapes that PostgreSQL jsonb rejects — toWellFormed() turns them into
    // U+FFFD replacement characters.
    expect(JSON.parse(params[0])[0]).toMatchObject({ errorMessage: 'boom\ufffd', resultMetadata: '{"a":"xy\ufffd"}' })
  })

  it('maps explicit null text fields to the omitted-field COALESCE path', async () => {
    const storedJob = makeJob(JobStatus.IN_PROGRESS)
    const returnedRow = { ...makeJob(JobStatus.COMPLETED), status: JobStatus.COMPLETED, version: 2 }
    const { jobRepository, service } = makeService([returnedRow], storedJob)

    await expect(
      updateRunnerJobStatus(service, storedJob.id, storedJob.runnerId, JobStatus.COMPLETED, null, null),
    ).resolves.toMatchObject({ status: JobStatus.COMPLETED })

    const [, params] = jobRepository.query.mock.calls[0]
    // null reaches the statement as NULL, so COALESCE keeps the stored values.
    expect(JSON.parse(params[0])[0]).toMatchObject({ errorMessage: null, resultMetadata: null })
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

  it('re-dispatches CREATE_BOX completion on a repeated callback so failed effects are retried', async () => {
    const retryRow = Object.assign(makeJob(JobStatus.COMPLETED), {
      type: JobType.CREATE_BOX,
      version: 3,
      previousStatus: JobStatus.COMPLETED,
    })
    const { service, jobRepository, jobStateHandlerService } = makeService([retryRow], retryRow)

    await updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.COMPLETED)

    // The CREATE_BOX completion effects are conditional writes: re-running the
    // handler on a redelivery is a harmless no-op when they already landed,
    // and the retry that rescues a first attempt whose effect write failed.
    expect(jobRepository.query).toHaveBeenCalledTimes(1)
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledTimes(1)
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledWith(
      expect.objectContaining({ id: jobId, type: JobType.CREATE_BOX, status: JobStatus.COMPLETED }),
    )
  })

  it('invokes the completion handler for the first CREATE_BOX FAILED delivery', async () => {
    const firstRow = Object.assign(makeJob(JobStatus.FAILED), {
      type: JobType.CREATE_BOX,
      status: JobStatus.FAILED,
      version: 2,
      previousStatus: JobStatus.IN_PROGRESS,
    })
    const { service, jobStateHandlerService } = makeService([firstRow], makeJob(JobStatus.IN_PROGRESS))

    await updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.FAILED)

    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledTimes(1)
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledWith(
      expect.objectContaining({ id: jobId, type: JobType.CREATE_BOX, status: JobStatus.FAILED }),
    )
  })

  // A repeated FAILED callback is a redelivery whose first delivery may have
  // failed behind its already-answered callback. The FAILED handler's ERROR
  // write is the conditional-atomic failCreateBox — a box that an earlier or
  // racing delivery already failed, recovered, destroyed, or moved off the
  // job's runner matches nothing and is not overwritten — so replaying the
  // handler is the retry that un-sticks the box instead of a hazard.
  it('re-dispatches CREATE_BOX FAILED on a repeated callback so failed writes are retried', async () => {
    const retryRow = Object.assign(makeJob(JobStatus.FAILED), {
      type: JobType.CREATE_BOX,
      status: JobStatus.FAILED,
      version: 3,
      previousStatus: JobStatus.FAILED,
    })
    const { service, jobStateHandlerService } = makeService([retryRow], retryRow)

    await updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.FAILED)

    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledTimes(1)
    expect(jobStateHandlerService.handleJobCompletion).toHaveBeenCalledWith(
      expect.objectContaining({ id: jobId, type: JobType.CREATE_BOX, status: JobStatus.FAILED }),
    )
  })

  it('skips the completion handler when a non-CREATE_BOX callback repeats FAILED', async () => {
    const retryRow = Object.assign(makeJob(JobStatus.FAILED), {
      type: JobType.START_BOX,
      status: JobStatus.FAILED,
      version: 3,
      previousStatus: JobStatus.FAILED,
    })
    const { service, jobStateHandlerService } = makeService([retryRow], retryRow)

    await updateRunnerJobStatus(service, jobId, 'runner-1', JobStatus.FAILED)

    expect(jobStateHandlerService.handleJobCompletion).not.toHaveBeenCalled()
  })
})
