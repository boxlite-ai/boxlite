/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  ConflictException,
  Injectable,
  Logger,
  NotFoundException,
  OnModuleDestroy,
  Optional,
  ServiceUnavailableException,
} from '@nestjs/common'
import { JobConflictError } from '../errors/job-conflict.error'
import { BoxConflictError, BoxJobSnapshotConflictError } from '../errors/box-conflict.error'
import { InjectRepository } from '@nestjs/typeorm'
import { Repository, LessThan, MoreThan, In, EntityManager, Raw, Not } from 'typeorm'
import { isSha256Digest } from '../../image/utils/image-ref.util'
import {
  claimableOutbound,
  EXTENDED_OUTBOUND,
  extendedOutboundSql,
  hasExtendedOutbound,
} from '../utils/extended-outbound'
import { Box } from '../entities/box.entity'
import { Job } from '../entities/job.entity'
import { PROXY_JOB } from '../outbound-proxy/proxy-job'
import { ProxyWorkStore } from '../outbound-proxy/proxy-work.store'
import { JobDto, JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { canRunMigrationJob, migrationJobs, MIGRATION_CAPABILITY } from '../utils/runner-migration'
import { ResourceTypeForJobType } from '../dto/job-type-map.dto'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { InjectRedis } from '@nestjs-modules/ioredis'
import { Redis } from 'ioredis'
import { Cron, CronExpression } from '@nestjs/schedule'
import { JobStateHandlerService } from './job-state-handler.service'
import { migrationSecretDelivery } from './secret-credential.service'
import { requiresVolumeMountOptions, VOLUME_MOUNT_OPTIONS_CAPABILITY } from '../utils/runner-volume-mount-options'
import { isBoxOperationJobType, requiredBoxOperationCapability } from '../utils/runner-box-operations'
import { propagation, context as otelContext, ROOT_CONTEXT } from '@opentelemetry/api'
import { PaginatedList } from '../../common/interfaces/paginated-list.interface'
import { DEFAULT_STALE_TIMEOUT_MINUTES, STALE_JOB_ERROR_REASON } from '../constants/box.constants'
import { runnerJobQueueKey } from '../constants/runner-job-queue'
import { startTimedOperation, WithInstrumentation } from '../../common/decorators/otel.decorator'
import { jobStatusFlushConfig } from '../../config/configuration'
import { isUUID } from 'class-validator'

const REDIS_BLOCKING_COMMAND_TIMEOUT_BUFFER_MS = 3_000
const BOX_OPERATION_JOB_TYPES = Object.values(JobType).filter(isBoxOperationJobType)

function isTerminal(status: JobStatus): boolean {
  return status === JobStatus.COMPLETED || status === JobStatus.FAILED
}

// Internal work is intentionally absent from the public JobType enum.
function isProxyJob({ type }: { type: string }) {
  return type === PROXY_JOB
}

function canExpire(job: Job, threshold: Date): boolean {
  if (job.updatedAt >= threshold) return false
  return (
    job.status === JobStatus.IN_PROGRESS ||
    (job.status === JobStatus.PENDING && (isBoxOperationJobType(job.type) || hasExtendedOutbound(job)))
  )
}

function extendedStart(job: Job): boolean {
  return (job.type === JobType.START_BOX || job.type === JobType.CREATE_BOX) && hasExtendedOutbound(job)
}
export const JOB_STATUS_BATCH_MAX_WAIT_MS = 5
export const JOB_STATUS_BATCH_MAX_SIZE = 32

type RunnerStatusUpdate = {
  jobId: string
  runnerId: string
  status: JobStatus
  errorMessage?: string
  resultMetadata?: string
  // The digest the runner's create resolved, reported alongside a terminal
  // CREATE_BOX callback so completion can pin the build for this runner.
  reportedImageDigest?: string
}

type PendingRunnerStatusUpdate = RunnerStatusUpdate & {
  resolve: (job: Job) => void
  reject: (error: unknown) => void
}

type CreateJobOptions = {
  direct?: boolean
  boxSnapshot?: Pick<Box, 'id' | 'state' | 'desiredState' | 'pending' | 'runnerId' | 'creationAdmission' | 'updatedAt'>
}

function sameRunnerStatusPayload(a: RunnerStatusUpdate, b: RunnerStatusUpdate): boolean {
  // runnerId must match: the statement only validates the lead's runner, so a
  // different runner joining the same jobId would otherwise be resolved with
  // another runner's Job (leak) or drag the owner down with its rejection.
  return (
    a.runnerId === b.runnerId &&
    a.status === b.status &&
    a.errorMessage === b.errorMessage &&
    a.resultMetadata === b.resultMetadata &&
    a.reportedImageDigest === b.reportedImageDigest
  )
}

@Injectable()
export class JobService implements OnModuleDestroy {
  private readonly logger = new Logger(JobService.name)
  private readonly pendingRunnerStatusUpdates = new Map<string, PendingRunnerStatusUpdate[]>()
  private readonly settlingBoxes = new Set<string>()
  private runnerStatusFlush?: Promise<void>
  private runnerStatusTimer?: NodeJS.Timeout
  private destroyed = false
  private readonly batchFlushEnabled = jobStatusFlushConfig().batchEnabled

  constructor(
    @InjectRepository(Job)
    private readonly jobRepository: Repository<Job>,
    @InjectRepository(Box)
    private readonly boxRepository: Repository<Box>,
    @InjectRedis() private readonly redis: Redis,
    private readonly jobStateHandlerService: JobStateHandlerService,
    @Optional() private readonly proxyWork?: ProxyWorkStore,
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
    options: CreateJobOptions = {},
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

      if (options.boxSnapshot) {
        await this.insertJobAtSnapshot(repo, job, options.boxSnapshot)
      } else {
        await repo.insert(job)
      }

      // Log with context-specific info
      const contextInfo = resourceId ? `${resourceType} ${resourceId}` : 'N/A'

      this.logger.debug(`Created job ${job.id} of type ${type} for ${contextInfo} on runner ${runnerId}`)

      if (!manager && !options.direct) await this.notifyRunner(runnerId, job.id)

      return job
    } catch (error) {
      if (error instanceof BoxConflictError) throw error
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

  private async insertJobAtSnapshot(
    repo: Repository<Job>,
    job: Job,
    snapshot: NonNullable<CreateJobOptions['boxSnapshot']>,
  ): Promise<void> {
    // A speculative first dispatch snapshots the Box while it is still pending,
    // so the admission transition racing it (pending → admitted, which stamps
    // both columns with one shared DB timestamp) is the only concurrent write
    // that must not fence the insert. Every other path — an admitted or
    // rejected snapshot, a retry that re-read the row, a committed destroy —
    // keeps the exact-version predicate below.
    const allowAdmittedAdmission =
      job.type === JobType.CREATE_BOX &&
      snapshot.state === BoxState.UNKNOWN &&
      snapshot.desiredState === BoxDesiredState.STARTED &&
      snapshot.pending === true &&
      snapshot.creationAdmission === BoxCreationAdmission.PENDING
    const admissionPredicate = allowAdmittedAdmission
      ? `AND (
           ("creationAdmission" = $22
             AND "updatedAt" >= $23::timestamptz
             AND "updatedAt" < ($23::timestamptz + interval '1 millisecond'))
           OR ("creationAdmission" = 'admitted'
             AND "creationAdmissionUpdatedAt" IS NOT NULL
             AND "updatedAt" = "creationAdmissionUpdatedAt"
             AND "updatedAt" >= $23::timestamptz)
         )`
      : `AND "creationAdmission" = $22
         AND "updatedAt" >= $23::timestamptz
         AND "updatedAt" < ($23::timestamptz + interval '1 millisecond')`
    const rows = (await repo.query(
      `INSERT INTO job (
         id, version, type, status, "runnerId", "resourceType", "resourceId",
         payload, "resultMetadata", "traceContext", "errorMessage", "directDispatching",
         "startedAt", "completedAt", "createdAt", "updatedAt"
       )
       SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10::jsonb, $11, $12, $13, $14, $15, $16
       WHERE EXISTS (
         SELECT 1 FROM box
         WHERE id = $17
           AND state = $18
           AND "desiredState" = $19
           AND pending = $20
           AND "runnerId" = $21
           ${admissionPredicate}
       )
       RETURNING *`,
      [
        job.id,
        job.version,
        job.type,
        job.status,
        job.runnerId,
        job.resourceType,
        job.resourceId,
        job.payload,
        job.resultMetadata ?? null,
        job.traceContext === null ? null : JSON.stringify(job.traceContext),
        job.errorMessage,
        job.directDispatching,
        job.startedAt,
        job.completedAt,
        job.createdAt,
        job.updatedAt,
        snapshot.id,
        snapshot.state,
        snapshot.desiredState,
        snapshot.pending,
        snapshot.runnerId,
        snapshot.creationAdmission,
        snapshot.updatedAt,
      ],
    )) as Job[]
    if (rows.length !== 1) throw new BoxJobSnapshotConflictError()
    // PostgreSQL stores microseconds while Date carries milliseconds. Monotonic
    // Box writes advance by at least 1ms, so the half-open range above identifies
    // the committed snapshot without losing versions to timestamp truncation.
    // The admitted branch matches the admission transition itself, which stamps
    // "updatedAt" and "creationAdmissionUpdatedAt" from one DB-computed value.
    // The transition computes that stamp from the locked row, so it advances
    // past every write committed before it took the lock. Any later write
    // re-bumps updatedAt alone and breaks the equality, so the branch can
    // never admit past a destructive change. What it deliberately accepts:
    // concurrent writes to fields the predicate does not pin (autoStop,
    // autoDelete, autoResume, ...) that commit between the snapshot read and
    // the admission leave the job's copied values milliseconds stale — the
    // pinned lifecycle columns and the box row itself are current, and the
    // next sync corrects the rest.
    Object.assign(job, rows[0])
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
         AND j.type <> 'OUTBOUND_PROXY'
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
         AND j.type <> 'OUTBOUND_PROXY'
         AND j.status='IN_PROGRESS'
         AND j."directDispatching"=true`,
      [jobId, runnerId, new Date()],
    )
  }

  async findOne(jobId: string): Promise<Job | null> {
    const job = await this.jobRepository.findOneBy({ id: jobId })
    return job && isProxyJob(job) ? null : job
  }

  // A protected source can accept a new START only when its committed intent
  // has already invalidated this export. Check both owners and the job in one snapshot.
  async supersededExport(job: Job, runnerId: string): Promise<string | undefined> {
    if (job.type !== JobType.START_BOX || job.runnerId !== runnerId || job.status !== JobStatus.IN_PROGRESS)
      return undefined
    const [row] = await this.jobRepository.query<{ key: string | null }[]>(
      `SELECT m."operationId"::text || ':' || m."exportJobId"::text AS key
       FROM job j
       JOIN box b ON b.id = j."resourceId" AND b."runnerId"::text = j."runnerId"
       JOIN box_migration m ON m."boxId" = b.id AND m."sourceRunnerId" = b."runnerId"
       WHERE j.id = $1 AND j."runnerId" = $2 AND j."resourceId" = $3
         AND j.type = 'START_BOX' AND j."resourceType" = 'BOX'
         AND j.status = 'IN_PROGRESS' AND j."completedAt" IS NULL
         AND b."creationAdmission" = 'admitted' AND b.pending AND b."desiredState" = 'started'
         AND b.state IN ('stopped', 'starting') AND b."updatedAt" > m."updatedAt"
         AND m."arcPath" <> '' AND m.state IN ('pending_export', 'pending_import', 'pending_rollback')`,
      [job.id, runnerId, job.resourceId],
    )
    return row?.key ?? undefined
  }

  async ownsStartup(job: Job): Promise<boolean> {
    if (job.status !== JobStatus.IN_PROGRESS || (job.type !== JobType.START_BOX && job.type !== JobType.CREATE_BOX))
      return true
    return this.jobRepository.manager.existsBy(Box, {
      id: job.resourceId,
      runnerId: job.runnerId,
      desiredState: BoxDesiredState.STARTED,
    })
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

    // Redis BRPOP with zero would wait forever. A ready proxy ticket only
    // needs the immediate ordinary claim above.
    if (timeoutSeconds === 0) return []

    // STEP 2: No existing jobs - wait for notification via Redis BRPOP
    // Create a new dedicated Redis client for this BRPOP to support concurrent polling from multiple runners
    // Each runner gets its own connection, preventing blocking issues
    let blockingClient: Redis | null = null
    try {
      this.logger.debug(`No existing jobs, runner ${runnerId} starting BRPOP with timeout ${maxTimeout}s`)

      blockingClient = this.redis.duplicate({
        commandTimeout: maxTimeout * 1000 + REDIS_BLOCKING_COMMAND_TIMEOUT_BUFFER_MS,
        retryStrategy: () => null,
        // BRPOP blocks this socket for up to maxTimeout; auto-pipelining does
        // not exclude blocking commands, so any command queued behind a hung
        // BRPOP would silently wait for it.
        enableAutoPipelining: false,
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
    expiredBefore?: Date,
  ): Promise<Job> {
    // Captured inside the transaction for the dispatch decision after it
    // commits: a callback repeating the locked status is a redelivery.
    let previousStatus: JobStatus | undefined
    let afterCommit: (() => void) | undefined
    const updatedJob = await this.jobRepository.manager.transaction(async (manager) => {
      const job = await manager.findOne(Job, {
        where: { id: jobId },
        lock: { mode: 'pessimistic_write' },
      })
      if (!job || isProxyJob(job)) {
        throw new NotFoundException(`Job with ID ${jobId} not found`)
      }

      // A poll or direct acknowledgement may have won after the sweep read the row.
      if (expiredBefore && !canExpire(job, expiredBefore)) return job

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

      if (isTerminal(status) && !job.completedAt) {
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

      const saved = await manager.save(Job, job)
      if (previousStatus !== status && isTerminal(status) && isBoxOperationJobType(saved.type)) {
        afterCommit = await this.jobStateHandlerService.settleBoxOperation(manager, saved)
      }
      return saved
    })
    this.logger.debug(`Updated job ${jobId} status to ${status}`)
    // Every replica's stale sweep lists the same rows and races to expire
    // them under the row lock. Only the write that moved the row warns, so one
    // timeout raises one alert however many replicas swept it.
    if (expiredBefore && previousStatus !== undefined) {
      this.logger.warn(
        `Marked job ${updatedJob.id} (type: ${updatedJob.type}, resource: ${updatedJob.resourceType} ${updatedJob.resourceId}) as failed due to timeout`,
      )
    }
    if (isBoxOperationJobType(updatedJob.type)) {
      afterCommit?.()
      return updatedJob
    }

    // Handle job completion for v2 runners - update box, artifact, or backup state.
    // A callback repeating the status the job already carries is a redelivery,
    // not a transition: its completion was handled when the job first reached it.
    // The CREATE_BOX FAILED arm mirrors the runner batch path's at-least-once
    // exemption below: both of that type's handlers write their Box effects
    // through conditional statements, so a same-status failure redelivery is
    // either a harmless no-op or the retry that un-sticks the box after a lost
    // handler write. Unlike the runner batch path, the COMPLETED side stays
    // narrow: this path only fires on a transition the calling flow owns and
    // awaited — nothing here depends on a repeated call to retry a handler,
    // so the narrower gate just keeps duplicate runs out.
    const createBoxFailureRedelivery =
      status === JobStatus.FAILED && updatedJob.type === JobType.CREATE_BOX && previousStatus === status
    if (
      isTerminal(status) &&
      previousStatus !== undefined &&
      (previousStatus !== status || createBoxFailureRedelivery)
    ) {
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
      if (!job || isProxyJob(job)) {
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
   * Runner-scoped status update: the runner identity is part of the WHERE
   * clause, so a runner can only touch its own jobs and the read that
   * JobAccessGuard used to make is folded into the write. Updates queue into a
   * small batch flushed as one statement; each caller still resolves with its
   * own job or rejects with its own error.
   */
  @WithInstrumentation('box.job_status_update')
  async updateRunnerJobStatus(
    rawJobId: string,
    runnerId: string,
    status: JobStatus,
    errorMessage?: string,
    resultMetadata?: string,
    reportedImageDigest?: string,
  ): Promise<Job> {
    if (this.destroyed) {
      // No flush will ever run again: settle immediately instead of queueing a
      // waiter that onModuleDestroy would otherwise have to reject.
      throw new ServiceUnavailableException(`Job status flush stopped for job ${rawJobId}`)
    }
    if (!isUUID(rawJobId)) {
      throw new NotFoundException(`Job with ID ${rawJobId} not found`)
    }
    // PostgreSQL stores canonical lowercase UUIDs; normalizing keeps the
    // pending map, the batch input and the RETURNING matches in one casing.
    const jobId = rawJobId.toLowerCase()
    // PostgreSQL jsonb rejects NUL code points and lone UTF-16 surrogates, and
    // one invalid value would fail the whole batch statement, so normalize
    // both text fields to well-formed Unicode and strip NULs on entry. The DTO
    // allows explicit null (distinct from omitted): map it to undefined so it
    // follows the same COALESCE path as an omitted field.
    const sanitize = (value: string): string =>
      value
        .replace(/[\uD800-\uDBFF](?![\uDC00-\uDFFF])/g, '�')
        .replace(/(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/g, '�')
        .replace(/\0/g, '')
    const update: RunnerStatusUpdate = {
      jobId,
      runnerId,
      status,
      errorMessage: errorMessage == null ? undefined : sanitize(errorMessage),
      resultMetadata: resultMetadata == null ? undefined : sanitize(resultMetadata),
      reportedImageDigest: reportedImageDigest && isSha256Digest(reportedImageDigest) ? reportedImageDigest : undefined,
    }

    if (!this.batchFlushEnabled) {
      // Kill switch: bypass the shared queue and single-flight gate entirely
      // so concurrent updates keep their own statements and failure isolation.
      return new Promise<Job>((resolve, reject) => {
        const waiter: PendingRunnerStatusUpdate = { ...update, resolve, reject }
        this.flushRunnerStatusUpdateBatch([update], [waiter]).catch(reject)
      })
    }

    return new Promise<Job>((resolve, reject) => {
      const waiters = this.pendingRunnerStatusUpdates.get(jobId) ?? []
      waiters.push({ ...update, resolve, reject })
      this.pendingRunnerStatusUpdates.set(jobId, waiters)

      // Statement size is one row per job, so the distinct-job count is the
      // cap that matters. The flush starts synchronously — rescheduling the
      // pending timer on every arrival would push the 0ms (clamped >= 1ms)
      // timeout back forever under a burst. A slow flush keeps the remainder
      // queued and the flush slice bounds every statement.
      if (
        !this.destroyed &&
        this.pendingRunnerStatusUpdates.size >= JOB_STATUS_BATCH_MAX_SIZE &&
        !this.runnerStatusFlush
      ) {
        if (this.runnerStatusTimer) {
          clearTimeout(this.runnerStatusTimer)
          this.runnerStatusTimer = undefined
        }
        this.startRunnerStatusFlush()
        return
      }
      this.scheduleRunnerStatusFlush(JOB_STATUS_BATCH_MAX_WAIT_MS)
    })
  }

  private scheduleRunnerStatusFlush(delayMs: number): void {
    if (this.runnerStatusFlush || this.runnerStatusTimer || this.destroyed) return
    this.runnerStatusTimer = setTimeout(() => {
      this.runnerStatusTimer = undefined
      this.startRunnerStatusFlush()
    }, delayMs)
    this.runnerStatusTimer.unref()
  }

  // Starts the single-flight flush immediately and keeps the remainder queue
  // draining when it settles.
  private startRunnerStatusFlush(): void {
    if (this.runnerStatusFlush) return
    this.runnerStatusFlush = this.flushRunnerStatusUpdates()
      .catch((error) => this.logger.error(`Failed to flush job status batch: ${error}`))
      .finally(() => {
        this.runnerStatusFlush = undefined
        if (!this.destroyed && this.pendingRunnerStatusUpdates.size > 0) this.scheduleRunnerStatusFlush(0)
      })
  }

  onModuleDestroy(): void {
    this.destroyed = true
    if (this.runnerStatusTimer) {
      clearTimeout(this.runnerStatusTimer)
      this.runnerStatusTimer = undefined
    }
    // Queued callers can never settle once the flush stops running; reject
    // them instead of leaving their HTTP requests and spans open forever.
    for (const [jobId, waiters] of this.pendingRunnerStatusUpdates) {
      for (const waiter of waiters) {
        waiter.reject(new ServiceUnavailableException(`Job status flush stopped for job ${jobId}`))
      }
    }
    this.pendingRunnerStatusUpdates.clear()
  }

  // One statement carries at most one row per job: a contiguous leading prefix
  // of identical-payload (same runner) retries joins that row's waiters, while
  // everything after the first differing entry stays queued in arrival order
  // so sequential transitions apply in order across flushes. Jobs whose
  // updates were not served this round rotate to the tail so a backlog on
  // early jobs cannot starve later ones.
  private takeRunnerStatusBatch(): { rows: RunnerStatusUpdate[]; waiters: PendingRunnerStatusUpdate[] } {
    const rows: RunnerStatusUpdate[] = []
    const waiters: PendingRunnerStatusUpdate[] = []
    // Snapshot the entries: re-queuing a remainder below mutates the map, and
    // a delete+re-insert would be revisited by live iteration.
    for (const [jobId, queued] of [...this.pendingRunnerStatusUpdates]) {
      if (rows.length >= JOB_STATUS_BATCH_MAX_SIZE) break
      let split = 1
      while (split < queued.length && sameRunnerStatusPayload(queued[split], queued[0])) split += 1
      const joined = queued.slice(0, split)
      const remaining = queued.slice(split)
      this.pendingRunnerStatusUpdates.delete(jobId)
      if (remaining.length > 0) this.pendingRunnerStatusUpdates.set(jobId, remaining)
      rows.push(queued[0])
      waiters.push(...joined)
    }
    return { rows, waiters }
  }

  private async flushRunnerStatusUpdates(): Promise<void> {
    const batch = this.takeRunnerStatusBatch()
    if (batch.rows.length === 0) return
    await this.flushRunnerStatusUpdateBatch(batch.rows, batch.waiters)
  }

  private async flushRunnerStatusUpdateBatch(
    rows: RunnerStatusUpdate[],
    waiters: PendingRunnerStatusUpdate[],
  ): Promise<void> {
    const now = new Date()
    const input = rows.map(({ jobId, runnerId, status, errorMessage, resultMetadata, reportedImageDigest }) => ({
      jobId,
      runnerId,
      status,
      errorMessage: errorMessage || null,
      resultMetadata: resultMetadata || null,
      reportedImageDigest: reportedImageDigest || null,
      now,
    }))
    // The pre-update status rides out of the same statement, and the row lock
    // travels with it: `previous` locks every job FOR UPDATE (in id order, so
    // concurrent batches acquire locks deterministically) and the UPDATE joins
    // it, so the transition is always judged against the locked status. Two
    // overlapping terminal callbacks serialize at that lock — the second one's
    // FOR UPDATE read blocks, then returns the first one's committed status
    // (EvalPlanQual re-evaluates the row), so its `previousStatus` already
    // equals the retried status — which is how the dispatch gate below tells
    // the retry from the transition. The row still updates for the retry, so
    // the runner's callback still succeeds.
    type UpdatedJob = Job & { reportedImageDigest?: string | null }
    const updatedById = new Map<string, UpdatedJob>()
    const completions: UpdatedJob[] = []
    const afterCommit: Array<() => void> = []
    const persist = async (manager: EntityManager) => {
      const [updatedRows] = await manager.query<[Array<UpdatedJob & { previousStatus: JobStatus }>, number]>(
        `WITH input AS (
           SELECT * FROM jsonb_to_recordset($1::jsonb)
             AS v("jobId" uuid, "runnerId" text, status job_status_enum, "errorMessage" text, "resultMetadata" text, "reportedImageDigest" text, now timestamptz)
         ), previous AS (
           SELECT j.id, j.status, j."updatedAt", j."directDispatching",
                  j.type IN ('CREATE_BOX','START_BOX') AND ${extendedOutboundSql('j.payload')} AS startup
           FROM job AS j
           JOIN input AS v ON j.id=v."jobId" AND j."runnerId"=v."runnerId"
           WHERE j.type <> 'OUTBOUND_PROXY' AND CASE WHEN j.type IN ('CREATE_BOX','START_BOX') AND ${extendedOutboundSql('j.payload')}
             THEN v.status='IN_PROGRESS' AND j.status='IN_PROGRESS'
               AND j."directDispatching"
               AND EXISTS (SELECT 1 FROM box AS b WHERE b.id=j."resourceId" AND b."runnerId"::text=j."runnerId"
               AND b."desiredState"='started' FOR SHARE)
             ELSE true END
           ORDER BY j.id
           FOR UPDATE OF j
         )
         UPDATE job AS j
         SET status=v.status,
             "directDispatching"=CASE
               WHEN v.status='IN_PROGRESS' AND j."directDispatching" AND ${extendedOutboundSql('j.payload')}
               THEN false ELSE j."directDispatching" END,
             "errorMessage"=COALESCE(v."errorMessage", j."errorMessage"),
             "resultMetadata"=COALESCE(v."resultMetadata", j."resultMetadata"),
             "startedAt"=CASE
               WHEN v.status='IN_PROGRESS' AND "startedAt" IS NULL THEN v.now
               ELSE "startedAt"
             END,
             "completedAt"=CASE
               WHEN v.status IN ('COMPLETED', 'FAILED')
                 THEN COALESCE(j."completedAt", GREATEST(v.now, COALESCE(j."startedAt", v.now)))
               ELSE "completedAt"
             END,
             payload=CASE
               WHEN v.status IN ('COMPLETED', 'FAILED')
                 AND j.type='CREATE_BOX'
                 AND pg_input_is_valid(j.payload, 'jsonb')
               THEN CASE
                 WHEN jsonb_typeof(j.payload::jsonb)='object'
                   AND (j.payload::jsonb->'secretCredential') NOT IN (
                     'null'::jsonb, 'false'::jsonb, '0'::jsonb, '""'::jsonb
                   )
                 THEN (j.payload::jsonb - 'secretCredential')::text
                 ELSE j.payload
               END
               ELSE j.payload
             END,
             "updatedAt"=v.now,
             version=j.version+1
         FROM input AS v
         JOIN previous AS p ON p.id=v."jobId"
         WHERE j.id=v."jobId"
           AND j."runnerId"=v."runnerId"
           AND (NOT p.startup OR (p."directDispatching"
                AND p."updatedAt" > clock_timestamp() - make_interval(mins => ${DEFAULT_STALE_TIMEOUT_MINUTES})))
           AND (
             p.status=v.status
             OR (p.status='PENDING' AND v.status IN ('IN_PROGRESS', 'FAILED')
                 AND NOT ${extendedOutboundSql('j.payload')})
             OR (p.status='IN_PROGRESS' AND v.status IN ('COMPLETED', 'FAILED'))
           )
         RETURNING j.*, p.status AS "previousStatus", v."reportedImageDigest" AS "reportedImageDigest"`,
        [JSON.stringify(input.sort((a, b) => (a.jobId < b.jobId ? -1 : 1)))],
      )
      for (const { previousStatus, ...row } of updatedRows) {
        const job = Object.assign(Object.create(Job.prototype) as Job, row)
        updatedById.set(job.id, job)
        if (!isTerminal(job.status)) continue
        // Only conditional create and checkpoint handlers can safely retry.
        const exemptFromSameStatusGate = job.type === JobType.CREATE_BOX || job.type === JobType.EXPORT_CHECKPOINT
        if (previousStatus === job.status && !exemptFromSameStatusGate) continue
        if (isBoxOperationJobType(job.type)) {
          const notify = await this.jobStateHandlerService.settleBoxOperation(manager, job)
          if (notify) afterCommit.push(notify)
        } else {
          completions.push(job)
        }
      }
    }
    try {
      // The job type is known only after RETURNING. Claim-only batches need no Box writes.
      if (rows.some((row) => isTerminal(row.status))) await this.jobRepository.manager.transaction(persist)
      else await persist(this.jobRepository.manager)
    } catch (error) {
      // A batch whose statement failed is invisible otherwise: the runner
      // callback still answered success, so without this line the lost updates
      // surface only as missing job transitions.
      this.logger.error(
        `Failed to flush runner status update batch: ${error instanceof Error ? error.message : String(error)} (${rows.length} rows)`,
      )
      for (const waiter of waiters) waiter.reject(error)
      return
    }

    for (const notify of afterCommit) notify()
    const authorized = new Set<string>()
    for (const waiter of waiters) {
      const updatedJob = updatedById.get(waiter.jobId)
      // Defense in depth for the runner scoping above: the statement matches
      // only the lead's runner, so a waiter from another runner must never be
      // resolved with a Job it does not own.
      if (updatedJob && updatedJob.runnerId === waiter.runnerId) {
        // Batching may share a terminal result, but one claim permits one execution.
        if (waiter.status === JobStatus.IN_PROGRESS && extendedStart(updatedJob)) {
          if (authorized.has(updatedJob.id)) {
            waiter.reject(new ConflictException('Startup attempt already acknowledged'))
            continue
          }
          authorized.add(updatedJob.id)
        }
        this.logger.debug(`Updated job ${waiter.jobId} status to ${waiter.status}`)
        waiter.resolve(updatedJob)
      }
    }

    for (const updatedJob of completions) {
      const jobContext = propagation.extract(ROOT_CONTEXT, updatedJob.traceContext ?? {})
      otelContext.with(jobContext, () => {
        // Fire and forget - don't block the response. A callback without a
        // reported digest keeps the historical single-argument dispatch; only
        // a reported image extends the call.
        const handled = updatedJob.reportedImageDigest
          ? this.jobStateHandlerService.handleJobCompletion(updatedJob, updatedJob.reportedImageDigest)
          : this.jobStateHandlerService.handleJobCompletion(updatedJob)
        handled.catch((error) => {
          this.logger.error(`Error handling job completion for job ${updatedJob.id}:`, error)
        })
      })
    }

    // Rows the statement did not touch — or touched for another runner —
    // classify every unmatched waiter with one read so a slow lookup cannot
    // hold back the already-settled callers.
    const unmatched = waiters.filter((waiter) => {
      const updatedJob = updatedById.get(waiter.jobId)
      return !updatedJob || updatedJob.runnerId !== waiter.runnerId
    })
    if (unmatched.length === 0) return
    const missingIds = [...new Set(unmatched.map((waiter) => waiter.jobId))]
    let storedById: Map<string, Job>
    try {
      const stored = missingIds.length > 0 ? await this.jobRepository.findBy({ id: In(missingIds) }) : []
      storedById = new Map(stored.map((job) => [job.id, job]))
    } catch (error) {
      for (const waiter of unmatched) waiter.reject(error)
      return
    }
    // Each job contributes only one payload to this batch. Joined callbacks
    // share the commit result, including a rollback after an in-memory update.
    const startups = new Map<Job, PendingRunnerStatusUpdate[]>()
    for (const waiter of unmatched) {
      const job = storedById.get(waiter.jobId)
      if (!job || isProxyJob(job) || job.runnerId !== waiter.runnerId) {
        waiter.reject(new NotFoundException(`Job with ID ${waiter.jobId} not found`))
        continue
      }
      if (
        (waiter.status === JobStatus.COMPLETED || waiter.status === JobStatus.FAILED) &&
        (job.type === JobType.CREATE_BOX || job.type === JobType.START_BOX) &&
        hasExtendedOutbound(job)
      ) {
        const group = startups.get(job) ?? []
        if (group.length >= JOB_STATUS_BATCH_MAX_SIZE) {
          waiter.reject(new ServiceUnavailableException('Too many startup reports'))
          continue
        }
        group.push(waiter)
        startups.set(job, group)
        continue
      }
      waiter.reject(
        new ConflictException(
          `Invalid job status transition from ${job.status} to ${waiter.status} for job ${waiter.jobId}`,
        ),
      )
    }
    for (const [job, group] of startups) {
      void this.finishStartupReports(job, group)
    }
  }

  // A Box lock can outlive the shared flush. Keep a slot for ordinary work
  // where possible and let the Runner retry contention within its deadline.
  private async finishStartupReports(job: Job, group: PendingRunnerStatusUpdate[]): Promise<void> {
    const options = this.jobRepository.manager.connection?.options
    const poolSize = options?.extra?.max ?? options?.poolSize ?? 10
    const limit = Math.max(1, Math.min(4, poolSize - 1))
    if (this.destroyed || this.settlingBoxes.has(job.resourceId) || this.settlingBoxes.size >= limit) {
      for (const waiter of group) waiter.reject(new ServiceUnavailableException('Startup settlement busy'))
      return
    }
    this.settlingBoxes.add(job.resourceId)
    try {
      const settled = await this.settleRunnerStartup(job, group[0])
      for (const waiter of group) waiter.resolve(settled)
    } catch (error) {
      for (const waiter of group) waiter.reject(error)
    } finally {
      this.settlingBoxes.delete(job.resourceId)
    }
  }

  private async settleRunnerStartup(job: Job, reply: RunnerStatusUpdate): Promise<Job> {
    const matches = (row: Job) =>
      row.runnerId === reply.runnerId &&
      row.status === reply.status &&
      row.errorMessage === (reply.errorMessage || null) &&
      row.resultMetadata === (reply.resultMetadata || null)
    if (matches(job)) return job
    if (job.status !== JobStatus.IN_PROGRESS || job.directDispatching || job.resourceType !== ResourceType.BOX) {
      throw new ConflictException('Startup attempt is not active')
    }
    job.status = reply.status
    job.errorMessage = reply.errorMessage || null
    job.resultMetadata = reply.resultMetadata || null
    job.completedAt = new Date(Math.max(Date.now(), job.startedAt?.getTime() ?? 0))
    const payload = job.getPayload()
    if (job.type === JobType.CREATE_BOX && payload?.secretCredential) {
      delete payload.secretCredential
      job.payload = JSON.stringify(payload)
    }
    try {
      await this.jobStateHandlerService.settleStartup(
        job,
        async (manager) => {
          // Lock order is Box then job, the same as creating a successor.
          const current = await manager.findOne(Job, {
            where: { id: job.id, runnerId: job.runnerId, resourceId: job.resourceId, type: job.type },
            lock: { mode: 'pessimistic_write' },
          })
          if (
            !current ||
            current.status !== JobStatus.IN_PROGRESS ||
            current.directDispatching ||
            current.completedAt
          ) {
            throw new BoxConflictError()
          }
          job.version = current.version
          await manager.save(Job, job)
        },
        reply.reportedImageDigest,
      )
    } catch (error) {
      if (!(error instanceof BoxConflictError)) throw error
      const current = await this.jobRepository.findOneBy({ id: job.id })
      if (current && matches(current)) return current
      throw new ConflictException('Startup attempt has changed')
    }
    return job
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
    capabilities?: string[],
  ): Promise<PaginatedList<JobDto>> {
    // Recovery skips a direct dispatch while the POST may still be in flight.
    // Extended startups remain hidden until the Runner acknowledges the claim.
    // An unconfirmed dispatch converges through the stale-job sweep.
    const recoveryListing = status === JobStatus.IN_PROGRESS
    const extended = capabilities?.includes(EXTENDED_OUTBOUND)
    // A replacement binary can inherit jobs it cannot execute. Filter before pagination.
    const excludedTypes = recoveryListing
      ? Object.values(JobType).filter((type) => {
          const required = requiredBoxOperationCapability(type)
          if (required) return !capabilities?.includes(required)
          return capabilities !== undefined && migrationJobs.has(type) && !capabilities.includes(MIGRATION_CAPABILITY)
        })
      : []
    const where = {
      runnerId,
      ...(status && { status }),
      ...(afterId && { id: MoreThan(afterId) }),
      ...(recoveryListing && { directDispatching: false }),
      type: Not(In([...excludedTypes, PROXY_JOB as JobType])),
      ...(!extended && {
        payload: Raw(() => `NOT ${extendedOutboundSql('"payload"')}`),
      }),
    }
    const order = afterId ? { id: 'ASC' as const } : { createdAt: 'DESC' as const }
    const skip = afterId ? 0 : (page - 1) * limit
    // Only active work needs the same address parsing as polling. Filter before
    // pagination so an unsupported job cannot hide later jobs behind an empty page.
    if (recoveryListing && extended) {
      const active = await this.jobRepository.find({ where, order })
      const eligible = active.filter((job) => claimableOutbound(job, capabilities))
      return {
        items: eligible.slice(skip, skip + limit).map((job) => new JobDto(job)),
        total: eligible.length,
        page,
        totalPages: Math.ceil(eligible.length / limit),
      }
    }
    const [jobs, total] = await this.jobRepository.findAndCount({ where, order, skip, take: limit })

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
        type: Not(PROXY_JOB as JobType),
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

      if (isTerminal(job.status)) return job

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

  private async expireStartup(job: Job, threshold: Date): Promise<void> {
    // Called inside the Box transaction. Recheck the exact attempt after the
    // lock wait so a fresh acknowledgement rolls back the provisional Box write.
    const failAttempt = async (manager: EntityManager) => {
      const current = await manager.findOne(Job, {
        where: { id: job.id, runnerId: job.runnerId, resourceId: job.resourceId, type: job.type },
        lock: { mode: 'pessimistic_write' },
      })
      if (!current || current.completedAt || !extendedStart(current) || !canExpire(current, threshold)) {
        throw new BoxConflictError()
      }
      current.status = JobStatus.FAILED
      current.errorMessage = STALE_JOB_ERROR_REASON
      current.completedAt = new Date()
      const payload = current.getPayload()
      if (payload?.secretCredential) {
        delete payload.secretCredential
        current.payload = JSON.stringify(payload)
      }
      await manager.save(Job, current)
    }
    job.status = JobStatus.FAILED
    job.errorMessage = STALE_JOB_ERROR_REASON
    try {
      await this.jobStateHandlerService.settleStartup(job, failAttempt)
    } catch (error) {
      if (!(error instanceof BoxConflictError)) throw error
      // A displaced attempt still owns its old job slot, but no Box transition.
      await this.jobRepository.manager.transaction(async (manager) => {
        const [box] = await manager.query(
          'SELECT "runnerId", state, pending, "desiredState" FROM box WHERE id=$1 FOR UPDATE',
          [job.resourceId],
        )
        if (
          box?.runnerId === job.runnerId &&
          box.pending &&
          box.state !== BoxState.ERROR &&
          box.desiredState === BoxDesiredState.STARTED
        )
          throw error
        await failAttempt(manager)
      })
    }
  }

  /**
   * Cron job to check for stale jobs and mark them as failed
   * Includes unclaimed extended startups and Box operations that hold pending.
   */
  @Cron(CronExpression.EVERY_MINUTE)
  async handleStaleJobs(): Promise<void> {
    try {
      await this.proxyWork?.expireReservations()
    } catch {
      this.logger.error('Could not reconcile expired proxy reservations')
    }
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
      const pending = await this.jobRepository.find({
        where: [
          {
            status: JobStatus.PENDING,
            payload: Raw(() => extendedOutboundSql('"payload"')),
            updatedAt: LessThan(threshold),
          },
          {
            status: JobStatus.PENDING,
            type: In(BOX_OPERATION_JOB_TYPES),
            updatedAt: LessThan(threshold),
          },
        ],
        order: { updatedAt: 'ASC', id: 'ASC' },
        take: 500,
      })
      staleJobs.push(...pending)

      if (staleJobs.length === 0) {
        return
      }

      for (const job of staleJobs) {
        try {
          if (extendedStart(job)) await this.expireStartup(job, threshold)
          else await this.updateJobStatus(job.id, JobStatus.FAILED, STALE_JOB_ERROR_REASON, undefined, threshold)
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
    const eligibleJobs = pending.filter((job) => {
      if (!canRunMigrationJob(job, declaredCapabilities)) {
        return false
      }
      const requiredOpCap = requiredBoxOperationCapability(job.type)
      if (requiredOpCap && !declaredCapabilities.includes(requiredOpCap)) {
        return false
      }
      if (job.resourceType === ResourceType.BOX && gatedBoxIds.has(job.resourceId) && !declaresMountOptions) {
        return false
      }
      return claimableOutbound(job, declaredCapabilities)
    })
    if (eligibleJobs.length < pending.length) {
      this.logger.warn(
        `Runner ${runnerId} polled without a required capability; ${
          pending.length - eligibleJobs.length
        } job(s) stay pending`,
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
        // A lost poll reply must expire just like a lost direct dispatch.
        directDispatching: () =>
          `CASE WHEN type IN ('CREATE_BOX','START_BOX') AND ${extendedOutboundSql('payload')} THEN true ELSE false END`,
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
      const delivery = new JobDto(job)
      if (job.type === JobType.IMPORT_BOX && job.payload) {
        delivery.payload = await migrationSecretDelivery(this.jobRepository.manager, job)
      }
      claimedJobs.push(delivery)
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
