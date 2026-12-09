/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ConflictException, Injectable, Logger, NotFoundException, ServiceUnavailableException } from '@nestjs/common'
import { JobConflictError } from '../errors/job-conflict.error'
import { InjectRepository } from '@nestjs/typeorm'
import { Repository, LessThan, MoreThan, In, EntityManager } from 'typeorm'
import { Box } from '../entities/box.entity'
import { Job } from '../entities/job.entity'
import { JobDto, JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { ResourceTypeForJobType } from '../dto/job-type-map.dto'
import { InjectRedis } from '@nestjs-modules/ioredis'
import { Redis } from 'ioredis'
import { Cron, CronExpression } from '@nestjs/schedule'
import { JobStateHandlerService } from './job-state-handler.service'
import { requiresVolumeMountOptions, VOLUME_MOUNT_OPTIONS_CAPABILITY } from '../utils/runner-volume-mount-options'
import { propagation, context as otelContext } from '@opentelemetry/api'
import { PaginatedList } from '../../common/interfaces/paginated-list.interface'
import { runnerJobQueueKey } from '../constants/runner-job-queue'
import { startTimedOperation, WithInstrumentation } from '../../common/decorators/otel.decorator'
import { isUUID } from 'class-validator'

const REDIS_BLOCKING_COMMAND_TIMEOUT_BUFFER_MS = 3_000

const DEFAULT_STALE_TIMEOUT_MINUTES = 10

@Injectable()
export class JobService {
  private readonly logger = new Logger(JobService.name)

  constructor(
    @InjectRepository(Job)
    private readonly jobRepository: Repository<Job>,
    @InjectRepository(Box)
    private readonly boxRepository: Repository<Box>,
    @InjectRedis() private readonly redis: Redis,
    private readonly jobStateHandlerService: JobStateHandlerService,
  ) {}

  /**
   * Create a job within the provided transaction manager
   * With a manager, the transaction owner must call notifyRunner after commit.
   * With null, insertion commits before this method notifies the runner.
   * @template T The JobType enum value - ensures compile-time type safety for resourceType and payload
   */
  @WithInstrumentation('box.job_create')
  async createJob<T extends JobType>(
    manager: EntityManager | null,
    type: T,
    runnerId: string,
    resourceType: ResourceTypeForJobType<T>,
    resourceId: string,
    payload?: string | Record<string, any>,
  ): Promise<Job> {
    // Use provided manager if available, otherwise use default repository
    const repo = manager ? manager.getRepository(Job) : this.jobRepository

    // Capture current OpenTelemetry trace context for distributed tracing
    const traceContext = this.captureTraceContext()

    const encodedPayload = typeof payload === 'string' ? payload : payload ? JSON.stringify(payload) : undefined

    try {
      const job = new Job({
        type,
        runnerId,
        resourceType,
        resourceId,
        status: JobStatus.PENDING,
        payload: encodedPayload,
        traceContext,
      })

      await repo.insert(job)

      // Log with context-specific info
      const contextInfo = resourceId ? `${resourceType} ${resourceId}` : 'N/A'

      this.logger.debug(`Created job ${job.id} of type ${type} for ${contextInfo} on runner ${runnerId}`)

      if (!manager) await this.notifyRunner(runnerId, job.id)

      return job
    } catch (error) {
      if (error.code === '23505') {
        if (
          error.constraint === 'IDX_UNIQUE_INCOMPLETE_JOB' ||
          error.constraint === 'IDX_UNIQUE_INCOMPLETE_BACKUP_JOB'
        ) {
          this.logger.error(`An incomplete job already exists for ${resourceType} ${resourceId} on runner ${runnerId}`)
        }
        throw new JobConflictError()
      }
      this.logger.error(
        {
          event: 'job.create.failed',
          jobType: type,
          runnerId,
          resourceType,
          resourceId,
          code: (error as { code?: string | number } | null)?.code,
          errorName: error instanceof Error ? error.name : typeof error,
        },
        'Job creation failed',
      )
      if (type === JobType.CREATE_BOX) {
        throw new ServiceUnavailableException('Could not create box job')
      }
      throw error
    }
  }

  /** Best-effort wake-up for a committed job; polling recovers missed notifications. */
  async notifyRunner(runnerId: string, jobId: string): Promise<void> {
    const attributes = { component: JobService.name, method: 'notifyRunner' }
    const timed = startTimedOperation('box.job_notify', attributes, attributes)
    return otelContext.with(timed.ctx, async () => {
      try {
        await this.redis.lpush(runnerJobQueueKey(runnerId), jobId)
        timed.finish()
        this.logger.debug(`Notified runner ${runnerId} about job ${jobId} via Redis`)
      } catch (error) {
        timed.finish('error', error)
        this.logger.warn(`Failed to notify runner ${runnerId} via Redis: ${error.message}`)
        // Job is still in DB, runner will pick it up via fallback polling
      }
    })
  }

  async findOne(jobId: string): Promise<Job | null> {
    return this.jobRepository.findOneBy({ id: jobId })
  }

  async pollJobs(
    runnerId: string,
    limit = 10,
    timeoutSeconds = 30,
    abortSignal?: AbortSignal,
    declaredCapabilities: string[] = [],
  ): Promise<JobDto[]> {
    const queueKey = runnerJobQueueKey(runnerId)
    const maxTimeout = Math.min(timeoutSeconds, 60) // Max 60 seconds

    // Check if already aborted
    if (abortSignal?.aborted) {
      this.logger.debug(`Poll request for runner ${runnerId} was already aborted`)
      return []
    }

    // STEP 1: Atomically claim pending jobs from database
    // This prevents duplicates by updating status to IN_PROGRESS
    let claimedJobs = await this.claimPendingJobs(runnerId, limit, declaredCapabilities)

    if (claimedJobs.length > 0) {
      // Clear any stale job IDs from Redis queue
      try {
        await this.redis.del(queueKey)
      } catch (error) {
        this.logger.warn(`Failed to clear Redis queue: ${error.message}`)
      }

      return claimedJobs
    }

    // STEP 2: No existing jobs - wait for notification via Redis BRPOP
    // Create a new dedicated Redis client for this BRPOP to support concurrent polling from multiple runners
    // Each runner gets its own connection, preventing blocking issues
    let blockingClient: Redis | null = null
    try {
      this.logger.debug(`No existing jobs, runner ${runnerId} starting BRPOP with timeout ${maxTimeout}s`)

      blockingClient = this.redis.duplicate({
        commandTimeout: maxTimeout * 1000 + REDIS_BLOCKING_COMMAND_TIMEOUT_BUFFER_MS,
        retryStrategy: () => null,
      })

      // Wrap BRPOP in a promise that can be aborted
      const brpopPromise = blockingClient.brpop(queueKey, maxTimeout)

      let result: [string, string] | null = null
      if (abortSignal) {
        // Race between BRPOP and abort signal
        result = await Promise.race([
          brpopPromise,
          new Promise<null>((resolve) => {
            if (abortSignal.aborted) {
              resolve(null)
            } else {
              abortSignal.addEventListener('abort', () => resolve(null), { once: true })
            }
          }),
        ])

        // If aborted, disconnect immediately to cancel BRPOP
        if (abortSignal.aborted) {
          this.logger.debug(`BRPOP aborted for runner ${runnerId}, closing Redis connection`)
          blockingClient.disconnect()
          return []
        }
      } else {
        result = await brpopPromise
      }

      if (result) {
        // Got notification - job(s) available
        // Clear the entire queue (job IDs are just hints, not used directly)
        this.logger.debug(`Got notification from Redis for runner ${runnerId}`)

        try {
          await this.redis.del(queueKey)
        } catch (error) {
          this.logger.warn(`Failed to clear Redis queue: ${error.message}`)
        }

        // Atomically claim jobs from database
        claimedJobs = await this.claimPendingJobs(runnerId, limit, declaredCapabilities)

        if (claimedJobs.length > 0) {
          this.logger.debug(`Claimed ${claimedJobs.length} jobs after Redis notification for runner ${runnerId}`)
          return claimedJobs
        }

        // Notification received but no jobs found - possible race condition
        this.logger.warn(`Received Redis notification but no pending jobs found for runner ${runnerId}`)
      } else {
        // BRPOP timeout - no jobs received
        this.logger.debug(`BRPOP timeout for runner ${runnerId}, no new jobs`)
      }
    } catch (error) {
      this.logger.error(`Redis BRPOP error for runner ${runnerId}: ${error.message}`)
      // Fall through to database polling fallback
    } finally {
      // Always close the blocking client to prevent connection leaks
      if (blockingClient) {
        try {
          blockingClient.disconnect()
        } catch (error) {
          this.logger.warn(`Failed to disconnect blocking Redis client for runner ${runnerId}: ${error.message}`)
        }
      }
    }

    // STEP 3: Final fallback - check database again
    // This handles race conditions and Redis failures
    claimedJobs = await this.claimPendingJobs(runnerId, limit, declaredCapabilities)

    if (claimedJobs.length > 0) {
      this.logger.debug(`Claimed ${claimedJobs.length} pending jobs in fallback for runner ${runnerId}`)
    }

    return claimedJobs
  }

  @WithInstrumentation('box.job_status_update')
  async updateJobStatus(
    jobId: string,
    status: JobStatus,
    errorMessage?: string,
    resultMetadata?: string,
  ): Promise<Job> {
    // Captured inside the transaction for the dispatch decision after it
    // commits: a callback repeating the locked status is a redelivery.
    let previousStatus: JobStatus | undefined
    const updatedJob = await this.jobRepository.manager.transaction(async (manager) => {
      const job = await manager.findOne(Job, {
        where: { id: jobId },
        lock: { mode: 'pessimistic_write' },
      })
      if (!job) {
        throw new NotFoundException(`Job with ID ${jobId} not found`)
      }

      if (!this.isValidStatusTransition(job.status, status)) {
        throw new ConflictException(`Invalid job status transition from ${job.status} to ${status} for job ${jobId}`)
      }

      previousStatus = job.status
      job.status = status
      if (errorMessage) {
        job.errorMessage = errorMessage
      }

      if (status === JobStatus.IN_PROGRESS && !job.startedAt) {
        job.startedAt = new Date()
      }

      if ((status === JobStatus.COMPLETED || status === JobStatus.FAILED) && !job.completedAt) {
        job.completedAt = new Date()
        if (job.type === JobType.CREATE_BOX) {
          const payload = job.getPayload()
          if (payload?.secretCredential) {
            delete payload.secretCredential
            job.payload = JSON.stringify(payload)
          }
        }
      }

      if (resultMetadata) {
        job.resultMetadata = resultMetadata
      }

      return manager.save(Job, job)
    })
    this.logger.debug(`Updated job ${jobId} status to ${status}`)

    // Handle job completion for v2 runners - update box, artifact, or backup state.
    // A callback repeating the status the job already carries is a redelivery,
    // not a transition: its completion was handled when the job first reached it.
    if ((status === JobStatus.COMPLETED || status === JobStatus.FAILED) && previousStatus !== status) {
      // Fire and forget - don't block the response
      this.jobStateHandlerService.handleJobCompletion(updatedJob).catch((error) => {
        this.logger.error(`Error handling job completion for job ${jobId}:`, error)
      })
    }

    return updatedJob
  }

  /**
   * Runner-scoped status update in one statement: the runner identity is part of
   * the WHERE clause, so a runner can only touch its own jobs and the read that
   * JobAccessGuard used to make is folded into the write.
   */
  @WithInstrumentation('box.job_status_update')
  async updateRunnerJobStatus(
    jobId: string,
    runnerId: string,
    status: JobStatus,
    errorMessage?: string,
    resultMetadata?: string,
  ): Promise<Job> {
    if (!isUUID(jobId)) {
      throw new NotFoundException(`Job with ID ${jobId} not found`)
    }

    const now = new Date()
    // The pre-update status rides out of the same statement in a CTE, and the
    // row lock travels with it: `previous` locks the job FOR UPDATE and the
    // UPDATE joins it, so the transition is always judged against the locked
    // status. Two overlapping terminal callbacks serialize at that lock — the
    // second one's FOR UPDATE read blocks, then returns the first one's
    // committed status (EvalPlanQual re-evaluates the row), so its
    // `previousStatus` already equals the retried status — which is how the
    // dispatch gate below tells the retry from the transition. The row still
    // updates for the retry, so the runner's callback still succeeds. A
    // WITH..SELECT answers the bare row array (unlike a plain UPDATE, which
    // TypeORM wraps in [rows, affected]).
    const rows = (await this.jobRepository.query(
      `WITH previous AS (
         SELECT id, status FROM job WHERE id=$1 AND "runnerId"=$2 FOR UPDATE
       ), updated AS (
         UPDATE job AS j
         SET status=$3,
             "errorMessage"=COALESCE($4, "errorMessage"),
             "resultMetadata"=COALESCE($5, "resultMetadata"),
             "startedAt"=CASE
               WHEN $3='IN_PROGRESS' AND "startedAt" IS NULL THEN $6
               ELSE "startedAt"
             END,
             "completedAt"=CASE
               WHEN $3 IN ('COMPLETED', 'FAILED')
                 THEN COALESCE(j."completedAt", GREATEST($6, COALESCE(j."startedAt", $6)))
               ELSE "completedAt"
             END,
             payload=CASE
               WHEN $3 IN ('COMPLETED', 'FAILED') AND j.type='CREATE_BOX'
                 THEN CASE WHEN pg_input_is_valid(j.payload, 'jsonb')
                   THEN CASE WHEN jsonb_typeof(j.payload::jsonb)='object'
                     THEN CASE WHEN (j.payload::jsonb->'secretCredential') NOT IN (
                       'null'::jsonb, 'false'::jsonb, '0'::jsonb, '""'::jsonb
                     )
                     THEN (j.payload::jsonb - 'secretCredential')::text
                     ELSE j.payload END
                   ELSE j.payload END
                 ELSE j.payload END
               ELSE j.payload
             END,
             "updatedAt"=$6,
             version=j.version+1
         FROM previous
         WHERE j.id = previous.id
           AND (
             previous.status=$3
             OR (previous.status='PENDING' AND $3 IN ('IN_PROGRESS', 'FAILED'))
             OR (previous.status='IN_PROGRESS' AND $3 IN ('COMPLETED', 'FAILED'))
           )
         RETURNING j.*
       )
       SELECT updated.*, previous.status AS "previousStatus"
       FROM updated INNER JOIN previous ON previous.id = updated.id`,
      [jobId, runnerId, status, errorMessage || null, resultMetadata || null, now],
    )) as Array<Job & { previousStatus: JobStatus }>

    if (rows.length === 0) {
      const job = await this.jobRepository.findOneBy({ id: jobId })
      if (!job || job.runnerId !== runnerId) {
        throw new NotFoundException(`Job with ID ${jobId} not found`)
      }
      throw new ConflictException(`Invalid job status transition from ${job.status} to ${status} for job ${jobId}`)
    }

    const { previousStatus, ...returned } = rows[0]
    const updatedJob = Object.assign(Object.create(Job.prototype) as Job, returned)
    this.logger.debug(`Updated job ${jobId} status to ${status}`)

    // A terminal callback dispatches once per transition. The one exception
    // is a CREATE_BOX COMPLETED callback, which is delivered at-least-once:
    // its Box effects (the recovery/STARTED write) are conditional writes, so
    // a redelivery after they landed is a harmless no-op (the CTE whitelist
    // rejects the already-STARTED row), while a redelivery after a failed
    // effect write is the retry that un-sticks the box — swallowing it turned
    // a transient recovery-write failure permanent (the job row was already
    // COMPLETED, the box stayed ERROR with STARTED intent, sync skips ERROR
    // rows, and stalled-job recovery only sees IN_PROGRESS jobs, so nothing
    // ever retried the write).
    //
    // CREATE_BOX FAILED stays behind the gate like every other type: its
    // handler's ERROR write is unconditional — desired state is its only
    // guard — so a redelivery would overwrite a box that had since been
    // recovered or re-created under another job. The cost is that a FAILED
    // delivery whose handler threw is not retried, as for any gated type.
    //
    // Design history: an earlier revision gated every type to stop two
    // CONCURRENT callbacks from double-dispatching. That concurrency concern
    // is covered by `previous`'s FOR UPDATE — racing callbacks serialize and
    // the loser re-reads the committed status — but the gate also swallowed
    // the CREATE_BOX COMPLETED retry, so it was lifted for that case alone.
    // Widen the at-least-once case only to a handler whose writes are
    // conditional, and do not gate CREATE_BOX COMPLETED again.
    if (
      (status === JobStatus.COMPLETED || status === JobStatus.FAILED) &&
      (previousStatus !== status || (updatedJob.type === JobType.CREATE_BOX && status === JobStatus.COMPLETED))
    ) {
      // Fire and forget - don't block the response
      this.jobStateHandlerService.handleJobCompletion(updatedJob).catch((error) => {
        this.logger.error(`Error handling job completion for job ${jobId}:`, error)
      })
    }

    return updatedJob
  }

  async findPendingJobsForRunner(runnerId: string, limit = 10): Promise<Job[]> {
    return this.jobRepository.find({
      where: {
        runnerId,
        status: JobStatus.PENDING,
      },
      order: {
        createdAt: 'ASC',
      },
      take: limit,
    })
  }

  async findJobsForRunner(
    runnerId: string,
    status?: JobStatus,
    page = 1,
    limit = 100,
    afterId?: string,
  ): Promise<PaginatedList<JobDto>> {
    const [jobs, total] = await this.jobRepository.findAndCount({
      where: { runnerId, ...(status && { status }), ...(afterId && { id: MoreThan(afterId) }) },
      order: afterId ? { id: 'ASC' } : { createdAt: 'DESC' },
      skip: afterId ? 0 : (page - 1) * limit,
      take: limit,
    })

    return {
      items: jobs.map((job) => new JobDto(job)),
      total,
      page,
      totalPages: Math.ceil(total / limit),
    }
  }

  async findJobsByBoxId(boxId: string): Promise<Job[]> {
    return this.findJobsByResourceId(ResourceType.BOX, boxId)
  }

  async findJobsByResourceId(resourceType: ResourceType, resourceId: string): Promise<Job[]> {
    return this.jobRepository.find({
      where: {
        resourceType,
        resourceId,
      },
      order: {
        createdAt: 'DESC',
      },
    })
  }

  async waitJobCompletion(jobId: string, waitTimeout: number): Promise<Job | null> {
    const startTime = Date.now()
    const endTime = startTime + waitTimeout

    while (Date.now() < endTime) {
      const job = await this.findOne(jobId)
      if (!job) {
        return null
      }

      if (job.status === JobStatus.COMPLETED || job.status === JobStatus.FAILED) {
        return job
      }

      await new Promise((resolve) => setTimeout(resolve, 100))
    }

    throw new Error(`Job ${jobId} timed out after ${waitTimeout}ms`)
  }

  /**
   * Captures the current OpenTelemetry trace context in W3C Trace Context format
   * This allows distributed tracing across the API and runner services
   * @returns A map of trace context headers (traceparent, tracestate)
   */
  private captureTraceContext(): Record<string, string> | null {
    try {
      const carrier: Record<string, string> = {}

      // Extract current trace context into carrier object using W3C Trace Context format
      propagation.inject(otelContext.active(), carrier)

      // Return the carrier if it contains trace information
      if (Object.keys(carrier).length > 0) {
        this.logger.debug(`Captured trace context: ${JSON.stringify(carrier)}`)
        return carrier
      }
    } catch (error) {
      this.logger.warn(`Failed to capture trace context: ${error.message}`)
    }

    return null
  }

  private isValidStatusTransition(currentStatus: JobStatus, newStatus: JobStatus): boolean {
    if (currentStatus === newStatus) {
      return true
    }

    const allowedTransitions: Record<JobStatus, JobStatus[]> = {
      [JobStatus.PENDING]: [JobStatus.IN_PROGRESS, JobStatus.FAILED],
      [JobStatus.IN_PROGRESS]: [JobStatus.COMPLETED, JobStatus.FAILED],
      [JobStatus.COMPLETED]: [],
      [JobStatus.FAILED]: [],
    }

    return allowedTransitions[currentStatus]?.includes(newStatus) ?? false
  }

  /**
   * Cron job to check for stale jobs and mark them as failed
   * Runs every minute to find jobs that have been IN_PROGRESS for too long
   */
  @Cron(CronExpression.EVERY_MINUTE)
  async handleStaleJobs(): Promise<void> {
    try {
      const threshold = new Date(Date.now() - DEFAULT_STALE_TIMEOUT_MINUTES * 60 * 1000)
      const staleJobs = await this.jobRepository.find({
        where: {
          status: JobStatus.IN_PROGRESS,
          type: In(Object.values(JobType)),
          updatedAt: LessThan(threshold),
        },
        take: 500,
      })

      if (staleJobs.length === 0) {
        return
      }

      this.logger.warn(
        `Found ${staleJobs.length} stale jobs for timeout ${DEFAULT_STALE_TIMEOUT_MINUTES}m, marking as failed`,
      )

      for (const job of staleJobs) {
        try {
          await this.updateJobStatus(
            job.id,
            JobStatus.FAILED,
            `Job timed out - no update received for ${DEFAULT_STALE_TIMEOUT_MINUTES} minutes`,
          )

          this.logger.warn(
            `Marked job ${job.id} (type: ${job.type}, resource: ${job.resourceType} ${job.resourceId}) as failed due to timeout`,
          )
        } catch (error) {
          this.logger.error(`Error marking job ${job.id} as failed: ${error.message}`, error.stack)
        }
      }
    } catch (error) {
      this.logger.error(`Error handling stale jobs: ${error.message}`, error.stack)
    }
  }

  /**
   * Atomically claim pending jobs by updating their status to IN_PROGRESS
   * This prevents duplicate processing of the same job
   */
  private async claimPendingJobs(
    runnerId: string,
    limit: number,
    declaredCapabilities: string[] = [],
  ): Promise<JobDto[]> {
    // Find pending jobs. Mount-options eligibility is applied BEFORE the
    // limit window: gated jobs must not occupy the head of the queue and
    // starve the ordinary jobs queued behind them — a poll that cannot claim
    // the gated head would otherwise re-select the same gated window on
    // every tick and return nothing while eligible work waits.
    const pending = await this.jobRepository.find({
      where: {
        runnerId,
        status: JobStatus.PENDING,
      },
      order: {
        createdAt: 'ASC',
      },
    })

    if (pending.length === 0) {
      return []
    }

    // A runner id survives binary rollbacks, so the stored healthcheck report
    // can still advertise a capability the polling binary no longer has — the
    // report freshness window cannot tell which binary is on the other end of
    // the poll. Jobs that demand mount options therefore only go to a poll
    // that itself declares the capability; the rest stay pending for a binary
    // that can honor them.
    const gatedBoxIds = await this.boxIdsRequiringVolumeMountOptions(pending)
    const declaresMountOptions = declaredCapabilities.includes(VOLUME_MOUNT_OPTIONS_CAPABILITY)
    const eligibleJobs = pending.filter(
      (job) => job.resourceType !== ResourceType.BOX || !gatedBoxIds.has(job.resourceId) || declaresMountOptions,
    )
    if (eligibleJobs.length < pending.length) {
      this.logger.warn(
        `Runner ${runnerId} polled without ${VOLUME_MOUNT_OPTIONS_CAPABILITY}; ${
          pending.length - eligibleJobs.length
        } mount-options job(s) stay pending`,
      )
    }
    const claimableJobs = eligibleJobs.slice(0, limit)
    if (claimableJobs.length === 0) {
      return []
    }

    const now = new Date()
    // A single conditional UPDATE prevents a later-row error from leaving
    // earlier claims committed. The status predicate retains the compare-and-swap,
    // so a concurrent poll may still win a subset of these candidates.
    const claim = await this.jobRepository.update(
      {
        id: In(claimableJobs.map((job) => job.id)),
        status: JobStatus.PENDING,
      },
      {
        status: JobStatus.IN_PROGRESS,
        startedAt: now,
        updatedAt: now,
      },
      { returning: ['id'] },
    )
    const claimedIds = new Set((claim.raw as Array<Pick<Job, 'id'>>).map((row) => row.id))
    const claimedJobs: JobDto[] = []

    for (const job of claimableJobs) {
      if (!claimedIds.has(job.id)) {
        this.logger.debug(`Job ${job.id} was already claimed by a concurrent poll`)
        continue
      }

      job.status = JobStatus.IN_PROGRESS
      job.startedAt = now
      job.updatedAt = now
      claimedJobs.push(new JobDto(job))
    }

    if (claimedJobs.length > 0) {
      this.logger.debug(`Claimed ${claimedJobs.length} existing pending jobs for runner ${runnerId}`)
    }

    return claimedJobs
  }

  private async boxIdsRequiringVolumeMountOptions(jobs: Job[]): Promise<Set<string>> {
    const boxIds = jobs.filter((job) => job.resourceType === ResourceType.BOX).map((job) => job.resourceId)
    if (boxIds.length === 0) {
      return new Set()
    }
    // `Box.requiresVolumeMountOptions` is a transient create-time marker with
    // no column: a where-clause on it throws EntityPropertyNotFoundError in
    // TypeORM. Classify from the persisted volumes instead — the same
    // read-only rule start placement uses.
    const boxes = await this.boxRepository.find({
      where: { id: In(boxIds) },
      select: ['id', 'volumes'],
    })
    return new Set(boxes.filter((box) => requiresVolumeMountOptions(box.volumes)).map((box) => box.id))
  }
}
