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
   * With null, queued insertion commits before this method notifies the runner.
   * Direct CREATE_BOX insertion starts IN_PROGRESS and leaves dispatch to the caller.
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
    options: { direct?: boolean } = {},
  ): Promise<Job> {
    // Use provided manager if available, otherwise use default repository
    const repo = manager ? manager.getRepository(Job) : this.jobRepository

    // Capture current OpenTelemetry trace context for distributed tracing
    const traceContext = this.captureTraceContext()

    const encodedPayload = typeof payload === 'string' ? payload : payload ? JSON.stringify(payload) : undefined

    try {
      const now = new Date()
      const job = new Job({
        type,
        runnerId,
        resourceType,
        resourceId,
        status: options.direct ? JobStatus.IN_PROGRESS : JobStatus.PENDING,
        payload: encodedPayload,
        traceContext,
      })
      if (options.direct) {
        job.startedAt = now
        job.updatedAt = now
        // IN_PROGRESS at insert, but invisible to the startup recovery listing
        // until the dispatch resolves; see directDispatching on the entity.
        job.directDispatching = true
      }

      await repo.insert(job)

      // Log with context-specific info
      const contextInfo = resourceId ? `${resourceType} ${resourceId}` : 'N/A'

      this.logger.debug(`Created job ${job.id} of type ${type} for ${contextInfo} on runner ${runnerId}`)

      if (!manager && !options.direct) await this.notifyRunner(runnerId, job.id)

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

  /**
   * Requeues a direct-created CREATE_BOX whose dispatch provably never reached the
   * runner: IN_PROGRESS returns to PENDING with startedAt cleared, so the long-poll
   * chain can claim it again. Returns false when the job is no longer IN_PROGRESS on
   * this runner and must not be requeued.
   */
  async requeueDirectCreateJob(jobId: string, runnerId: string): Promise<boolean> {
    const [rows] = (await this.jobRepository.query(
      `UPDATE job AS j
       SET status='PENDING',
           "startedAt"=NULL,
           "directDispatching"=false,
           "updatedAt"=$3,
           version=j.version+1
       WHERE j.id=$1
         AND j."runnerId"=$2
         AND j.status='IN_PROGRESS'
       RETURNING j.id`,
      [jobId, runnerId, new Date()],
    )) as [Job[], number]
    return rows.length > 0
  }

  /**
   * Returns a dispatched CREATE_BOX to ordinary claimed semantics once the
   * intake has answered 202 (or the outcome stayed ambiguous): the row leaves
   * the direct dispatching state, so a startup scan that runs from here on
   * replays it like any other IN_PROGRESS job; one that already ran skips it,
   * see findJobsForRunner. Fails silently — the stale sweep or the terminal
   * callback still owns a row that changed underneath us.
   */
  async markDirectCreateAccepted(jobId: string, runnerId: string): Promise<void> {
    await this.jobRepository.query(
      `UPDATE job AS j
       SET "directDispatching"=false,
           "updatedAt"=$3,
           version=j.version+1
       WHERE j.id=$1
         AND j."runnerId"=$2
         AND j.status='IN_PROGRESS'
         AND j."directDispatching"=true`,
      [jobId, runnerId, new Date()],
    )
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
    if (status === JobStatus.COMPLETED || status === JobStatus.FAILED) {
      // Fire and forget - don't block the response
      this.jobStateHandlerService.handleJobCompletion(updatedJob).catch((error) => {
        this.logger.error(`Error handling job completion for job ${jobId}:`, error)
      })
    }

    return updatedJob
  }

  /**
   * Marks a job FAILED under the same transactional transition guard as
   * updateJobStatus, but does not fire the completion handlers. The direct
   * dispatch rejection surfaces through the sync loop's catch, which already
   * writes the Box error state and releases its lock, so exactly one writer
   * owns that transition; firing handleJobCompletion here would race it on the
   * Box row and the state-change lock. The FAILED row still clears the box's
   * incomplete-job slot on its own, because that slot is keyed on the job's
   * completedAt.
   */
  async failJobWithoutCompletion(jobId: string, errorMessage: string): Promise<Job> {
    const failedJob = await this.jobRepository.manager.transaction(async (manager) => {
      const job = await manager.findOne(Job, {
        where: { id: jobId },
        lock: { mode: 'pessimistic_write' },
      })
      if (!job) {
        throw new NotFoundException(`Job with ID ${jobId} not found`)
      }

      if (!this.isValidStatusTransition(job.status, JobStatus.FAILED)) {
        throw new ConflictException(`Invalid job status transition from ${job.status} to FAILED for job ${jobId}`)
      }

      job.status = JobStatus.FAILED
      if (errorMessage) {
        job.errorMessage = errorMessage
      }
      if (!job.completedAt) {
        job.completedAt = new Date()
        if (job.type === JobType.CREATE_BOX) {
          const payload = job.getPayload()
          if (payload?.secretCredential) {
            delete payload.secretCredential
            job.payload = JSON.stringify(payload)
          }
        }
      }

      return manager.save(Job, job)
    })
    this.logger.debug(`Marked job ${jobId} FAILED without completion handling`)

    return failedJob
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
    const [rows] = (await this.jobRepository.query(
      `UPDATE job AS j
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
       WHERE j.id=$1
         AND "runnerId"=$2
         AND (
           j.status=$3
           OR (j.status='PENDING' AND $3 IN ('IN_PROGRESS', 'FAILED'))
           OR (j.status='IN_PROGRESS' AND $3 IN ('COMPLETED', 'FAILED'))
         )
       RETURNING j.*`,
      [jobId, runnerId, status, errorMessage || null, resultMetadata || null, now],
    )) as [Job[], number]

    if (rows.length === 0) {
      const job = await this.jobRepository.findOneBy({ id: jobId })
      if (!job || job.runnerId !== runnerId) {
        throw new NotFoundException(`Job with ID ${jobId} not found`)
      }
      throw new ConflictException(`Invalid job status transition from ${job.status} to ${status} for job ${jobId}`)
    }

    const updatedJob = Object.assign(Object.create(Job.prototype) as Job, rows[0])
    this.logger.debug(`Updated job ${jobId} status to ${status}`)

    if (status === JobStatus.COMPLETED || status === JobStatus.FAILED) {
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
    // IN_PROGRESS is only listed for the startup recovery replay (the poll
    // claims through PENDING). A direct dispatch whose POST may still be in
    // flight stays invisible to it: claiming such a row would race the intake,
    // and the secret-bearing recovery path would fail a healthy create. Every
    // dispatch exit clears directDispatching, so once the dispatch has
    // resolved the row replays normally after a restart, however fresh.
    //
    // Accepted trade-off: the replay lists once per runner process, so a scan
    // that runs while the flag is still set skips that row for good. It takes
    // a runner replaced inside the dispatch window (the 10s POST timeout plus
    // the clearing UPDATE), or a flag that never clears because the API
    // process died before the dispatch exit or that UPDATE failed. The job
    // then converges through the callback or the stale-job sweep instead of a
    // replay.
    const recoveryListing = status === JobStatus.IN_PROGRESS
    const [jobs, total] = await this.jobRepository.findAndCount({
      where: {
        runnerId,
        ...(status && { status }),
        ...(afterId && { id: MoreThan(afterId) }),
        ...(recoveryListing && { directDispatching: false }),
      },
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
  private async claimPendingJobs(runnerId: string, limit: number, declaredCapabilities: string[] = []): Promise<JobDto[]> {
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
