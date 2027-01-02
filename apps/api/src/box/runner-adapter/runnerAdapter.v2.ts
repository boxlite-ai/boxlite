/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Inject, Injectable, Logger, Optional } from '@nestjs/common'
import axios from 'axios'
import { TypedConfigService } from '../../config/typed-config.service'
import { SecretCredentialService } from '../services/secret-credential.service'
import { InjectRepository } from '@nestjs/typeorm'
import { Repository, IsNull, EntityManager } from 'typeorm'
import {
  BootLimits,
  RunnerAdapter,
  RunnerCreateOptions,
  RunnerInfo,
  RunnerBoxInfo,
  StartBoxResponse,
} from './runnerAdapter'
import { Runner } from '../entities/runner.entity'
import { Box } from '../entities/box.entity'
import { memoryGiBOf } from '../utils/memory-allocation'
import { toRunnerVolumes } from '../utils/runner-volume-mount-options'
import { Job } from '../entities/job.entity'
import { JobDto } from '../dto/job.dto'
import { BoxState } from '../enums/box-state.enum'
import { JobType } from '../enums/job-type.enum'
import { JobStatus } from '../enums/job-status.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { JobService } from '../services/job.service'
import { RunnerCapabilityCacheService } from '../services/runner-capability-cache.service'
import { BoxRepository } from '../repositories/box.repository'
import {
  hasExtendedOutbound,
  supportsExtendedOutbound,
  outboundJobFields,
  requiresExtendedOutbound,
} from '../utils/extended-outbound'
import { RunnerState } from '../enums/runner-state.enum'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'

/**
 * Failures that provably never reached a direct-create intake that accepted the
 * job: the HTTP exchange never started (connection refused/unresolvable/
 * unroutable, failed TLS handshake or certificate verification), or the runner
 * answered 404 or 503 — the intake answers 404 only when the route does not
 * exist and 503 only when it refuses new work (stopping, capacity), so no
 * intake registered the job. In all of these the long-poll chain can take the
 * job over safely. Response-phase failures (ECONNABORTED request timeout,
 * ECONNRESET) and gateway 502/504 stay ambiguous — the runner may already be
 * executing, and the polled path does not deduplicate by job ID, so
 * requeueing them could start the work twice.
 */
const DIRECT_CREATE_FALLBACK_CODES = new Set([
  'ECONNREFUSED',
  'ENOTFOUND',
  'EAI_AGAIN',
  'EHOSTUNREACH',
  'ENETUNREACH',
  'EPROTO',
  'CERT_HAS_EXPIRED',
  'CERT_NOT_YET_VALID',
  'DEPTH_ZERO_SELF_SIGNED_CERT',
  'SELF_SIGNED_CERT_IN_CHAIN',
  'UNABLE_TO_GET_ISSUER_CERT_LOCALLY',
  'UNABLE_TO_VERIFY_LEAF_SIGNATURE',
  'ERR_TLS_CERT_ALTNAME_INVALID',
])

const DIRECT_CREATE_FALLBACK_STATUSES = new Set([404, 503])

type DirectCreateDispatchOutcome =
  | { kind: 'accepted' }
  | { kind: 'rejected'; message: string; cause: unknown }
  | { kind: 'fallback'; code: string; message: string; cause: unknown }
  | { kind: 'unknown'; cause: unknown }

/**
 * RunnerAdapterV2 implements RunnerAdapter for v2 runners.
 * Instead of making direct API calls to the runner, it creates jobs in the database
 * that the v2 runner polls and processes asynchronously.
 */
@Injectable()
export class RunnerAdapterV2 implements RunnerAdapter {
  @Inject(TypedConfigService)
  private readonly config: TypedConfigService

  @Inject(SecretCredentialService)
  private readonly credentials: SecretCredentialService
  private readonly logger = new Logger(RunnerAdapterV2.name)
  private runner: Runner

  @InjectRepository(Runner)
  private readonly runnerRepository: Repository<Runner>

  // Optional so direct constructions (unit tests) keep working; production
  // instances come from ModuleRef.create and always resolve the cache.
  @Optional()
  @Inject(RunnerCapabilityCacheService)
  private readonly capabilityCache?: RunnerCapabilityCacheService

  constructor(
    private readonly boxRepository: BoxRepository,
    @InjectRepository(Job)
    private readonly jobRepository: Repository<Job>,
    private readonly jobService: JobService,
  ) {}

  async init(runner: Runner): Promise<void> {
    this.runner = runner
  }

  async healthCheck(_signal?: AbortSignal): Promise<void> {
    throw new Error('healthCheck is not supported for V2 runners')
  }

  // Bypassing the local cache also skips any in-flight read from before a heartbeat.
  private loadRunnerReport(useCache = true): Promise<Runner | null> {
    const loader = () => this.runnerRepository.findOne({ where: { id: this.runner.id }, cache: false })
    return useCache && this.capabilityCache ? this.capabilityCache.get(this.runner.id, loader) : loader()
  }

  async runnerInfo(signal?: AbortSignal, options?: { cache?: boolean }): Promise<RunnerInfo> {
    const report = await this.loadRunnerReport(options?.cache)
    signal?.throwIfAborted()
    const age = Date.now() - (report?.lastChecked?.getTime() ?? NaN)
    const fresh = report?.state === RunnerState.READY && age >= 0 && age <= 60_000
    return {
      nestedVirtualizationEnabled: fresh && report.nestedVirtualizationEnabled === true,
      // The report row is the v2 healthcheck projection. Requiring freshness
      // prevents a runner that stopped advertising mount options from staying
      // eligible through a stale capability, while preserving "unknown" as
      // retryable rather than collapsing it into explicit non-support.
      capabilities: fresh ? (report.capabilities ?? []) : [],
      capabilitiesKnown: fresh,
    }
  }

  async boxInfo(boxId: string): Promise<RunnerBoxInfo> {
    // Query the box entity
    const box = await this.boxRepository.findOne({
      where: { id: boxId },
    })

    if (!box) {
      throw new Error(`Box ${boxId} not found`)
    }

    // An incomplete job takes precedence over a previous terminal result.
    const where = { resourceType: ResourceType.BOX, resourceId: boxId }
    const order = { createdAt: 'DESC' } as const
    const incompleteJob = await this.jobRepository.findOne({
      where: { ...where, completedAt: IsNull() },
      order,
    })
    const job = incompleteJob ?? (await this.jobRepository.findOne({ where, order }))
    const failedDestroy = !incompleteJob && job?.type === JobType.DESTROY_BOX && job.status === JobStatus.FAILED
    const restrictedStartup =
      job &&
      job.runnerId === this.runner.id &&
      hasExtendedOutbound(job) &&
      (job.type === JobType.CREATE_BOX || job.type === JobType.START_BOX)
    return {
      state:
        restrictedStartup &&
        job.status === JobStatus.FAILED &&
        (box.state === BoxState.STARTING || box.state === BoxState.CREATING)
          ? BoxState.ERROR
          : job
            ? this.inferStateFromJob(job, box)
            : box.state,
      ...(restrictedStartup && incompleteJob && { awaitingOutboundJob: true as const }),
      daemonVersion: job?.getResultMetadata()?.daemonVersion,
      ...(failedDestroy && { failedDestroyJob: true }),
    }
  }

  private inferStateFromJob(job: Job, box: Box): BoxState {
    // Map job types to transitional states
    switch (job.type) {
      case JobType.CREATE_BOX:
        // COMPLETED means STARTED and a still-running create keeps its
        // transitional CREATING. A terminal FAILED create reports the box
        // row's own state: the failure verdict is already durable in the job
        // row, so the row is the source of truth — ERROR once the guarded
        // failure write landed, or its pre-failure transitional state in the
        // window before it does. Reporting CREATING for a FAILED create parks
        // the box in the start wait loop until the fifteen-minute activity
        // timeout overwrites the runner's real failure reason with the
        // generic timeout.
        if (job.status === JobStatus.COMPLETED) return BoxState.STARTED
        if (job.status === JobStatus.FAILED) return box.state
        return BoxState.CREATING
      case JobType.START_BOX:
        if (job.status === JobStatus.COMPLETED) return BoxState.STARTED
        if (job.status === JobStatus.FAILED) return box.state
        return BoxState.STARTING
      case JobType.STOP_BOX:
        if (job.status === JobStatus.COMPLETED) return BoxState.STOPPED
        if (job.status === JobStatus.FAILED) return box.state
        return BoxState.STOPPING
      case JobType.DESTROY_BOX:
        return job.status === JobStatus.COMPLETED ? BoxState.DESTROYED : BoxState.DESTROYING
      default:
        // For other job types (backup, etc.), return current box state
        return box.state
    }
  }

  // A filestore volume needs runner-side NFS mount support. apiVersion 2 alone
  // does not imply it: v2 predates filestore, so an un-upgraded v2 runner
  // drops the filestore reference and mounts a bucket that does not exist.
  // The runner declares the capability in its healthcheck; refusing here —
  // instead of dispatching — keeps the failure at the API with the real
  // cause instead of a misleading bucket error on the runner.
  async assertFilestoreVolumeSupport(box: Box): Promise<void> {
    if (!box.volumes?.some((volume) => volume.filestore)) return

    // A stale denial can put a new Box in ERROR before any job is dispatched.
    const runner = await this.loadRunnerReport(false)
    if (runner?.capabilities?.includes('filestore')) return

    const filestoreVolumes = box.volumes?.filter((volume) => volume.filestore) ?? []
    const lastChecked = runner?.lastChecked
    const lastHealthcheckAgeSeconds = lastChecked
      ? Math.max(0, Math.floor((Date.now() - lastChecked.getTime()) / 1000))
      : undefined
    const diagnostics = [
      `runnerRecordFound=${runner !== null}`,
      `runnerState=${runner?.state ?? 'unknown'}`,
      `apiVersion=${runner?.apiVersion ?? 'unknown'}`,
      `appVersion=${runner?.appVersion ?? 'unknown'}`,
      `capabilities=${JSON.stringify(runner?.capabilities ?? [])}`,
      `volumeIds=${JSON.stringify(filestoreVolumes.map((volume) => volume.volumeId))}`,
      `filestoreInstances=${JSON.stringify(filestoreVolumes.map((volume) => volume.filestore?.instance ?? 'unknown'))}`,
      `lastChecked=${lastChecked?.toISOString() ?? 'never'}`,
      ...(lastHealthcheckAgeSeconds === undefined ? [] : [`lastHealthcheckAgeSeconds=${lastHealthcheckAgeSeconds}`]),
    ].join('; ')
    const error = Object.assign(
      new Error(
        `FILESTORE_CAPABILITY_MISSING: Box ${box.id} requires a runner with the filestore capability, but runner ${this.runner.id} has not declared it (${diagnostics}). No Box job was dispatched. If the healthcheck is recent, inspect why the running binary omitted filestore; otherwise inspect healthcheck delivery to the API.`,
      ),
      { code: 'FILESTORE_CAPABILITY_MISSING' },
    )
    this.logger.error(
      {
        event: 'box.dispatch_rejected',
        boxId: box.id,
        runnerId: this.runner.id,
        runnerRecordFound: runner !== null,
        runnerState: runner?.state,
        runnerApiVersion: runner?.apiVersion,
        runnerAppVersion: runner?.appVersion,
        runnerCapabilities: runner?.capabilities ?? [],
        volumeIds: filestoreVolumes.map((volume) => volume.volumeId),
        filestoreInstances: filestoreVolumes.map((volume) => volume.filestore?.instance ?? 'unknown'),
        runnerLastChecked: lastChecked,
        lastHealthcheckAgeSeconds,
        code: error.code,
        err: error,
      },
      'Filestore Box dispatch rejected',
    )
    throw error
  }

  private supportsDirectCreate(): boolean {
    return Boolean(
      this.config.get('runnerDirectCreate.enabled') &&
      this.runner.state === RunnerState.READY &&
      this.runner.apiUrl &&
      this.runner.capabilities?.includes('direct-create-v1'),
    )
  }

  private createCreateBoxJob(
    manager: EntityManager | null,
    box: Box,
    payload: Record<string, any>,
    direct: boolean,
    fenceCommittedSnapshot: boolean,
  ): Promise<Job> {
    if (fenceCommittedSnapshot) {
      return this.jobService.createJob(manager, JobType.CREATE_BOX, this.runner.id, ResourceType.BOX, box.id, payload, {
        ...(direct ? { direct: true } : {}),
        boxSnapshot: box,
      })
    }
    if (direct) {
      return this.jobService.createJob(manager, JobType.CREATE_BOX, this.runner.id, ResourceType.BOX, box.id, payload, {
        direct: true,
      })
    }
    return this.jobService.createJob(manager, JobType.CREATE_BOX, this.runner.id, ResourceType.BOX, box.id, payload)
  }

  /**
   * Posts a fresh CREATE_BOX to the runner. A rejection the runner itself
   * answered — a status other than 202, 404, 502, 503, and 504 — marks the job
   * FAILED through the same transactional transition guard as normal
   * completion handling, which frees the box's incomplete-job slot at once;
   * the Box error transition is left entirely to the sync loop's catch, and
   * the error thrown to the caller carries neither internal identifiers nor
   * the raw AxiosError, because the box error reason is tenant-visible. If
   * persisting the FAILED row itself fails, the job stays IN_PROGRESS and this
   * method resolves, leaving convergence to the callback or the stale-job
   * sweep instead of writing a Box ERROR with no job to converge it. A
   * fallback failure — the connection never established, a failed TLS
   * handshake or certificate verification, or the runner answering 404 or 503
   * — provably left no intake behind: the job returns to PENDING for the
   * long-poll chain. A timeout, reset, or gateway 502/504 after the request
   * left this process is ambiguous — the runner may already be executing, and
   * the polled path does not deduplicate by job ID — so the job stays
   * IN_PROGRESS for the stale-job sweep or runner recovery and this method
   * resolves without failing the Box, which then advances to CREATING and
   * converges through the callback or the sweep. For ordinary jobs in every non-rejected
   * outcome the row leaves the direct-dispatching state, so a runner that
   * restarts after the dispatch resolves replays it like any other
   * IN_PROGRESS job; the startup replay lists once per process, so a restart
   * inside the dispatch window does not (see JobService.findJobsForRunner).
   */
  private async dispatchDirectCreate(job: Job): Promise<void> {
    const outcome = await this.postDirectCreate(job)
    // A 202 only confirms intake. The extended executor must acknowledge
    // IN_PROGRESS before starting, so a lost dispatch remains eligible for expiry.
    if (hasExtendedOutbound(job) && (outcome.kind === 'accepted' || outcome.kind === 'unknown')) return
    if (outcome.kind === 'accepted') {
      // The intake owns the job now: back to ordinary claimed semantics, so a
      // restart replays it normally. A row that changed underneath us — the
      // sweep won — stays owned by the sweep.
      await this.jobService.markDirectCreateAccepted(job.id, this.runner.id).catch((error) => {
        this.logger.warn(`Could not clear direct-dispatching on accepted job ${job.id}: ${error}`)
      })
      return
    }
    if (outcome.kind === 'fallback') {
      const requeued = await this.jobService.requeueDirectCreateJob(job.id, this.runner.id).catch((error) => {
        this.logger.warn(
          {
            event: 'box.direct_create_fallback',
            jobId: job.id,
            runnerId: this.runner.id,
            code: outcome.code,
            err: error,
          },
          `Could not requeue the job ${job.id}`,
        )
        return false
      })
      if (!requeued) {
        // The job left IN_PROGRESS underneath us — a terminal transition already
        // ran, or the sweep owns it now. Do not fail the Box this create is
        // about to advance to CREATING.
        this.logger.warn(
          {
            event: 'box.direct_create_fallback',
            jobId: job.id,
            runnerId: this.runner.id,
            code: outcome.code,
          },
          `Direct CREATE_BOX ${job.id} could not return to PENDING; leaving it to the callback or sweep`,
        )
        return
      }
      this.logger.warn(
        {
          event: 'box.direct_create_fallback',
          jobId: job.id,
          runnerId: this.runner.id,
          code: outcome.code,
        },
        `Direct CREATE_BOX dispatch fell back to the long-poll chain for job ${job.id}`,
      )
      // The PENDING row alone is enough: the next poll claims it from the
      // database even without the Redis wake-up.
      await this.jobService.notifyRunner(job.runnerId, job.id).catch((error) => {
        this.logger.warn(
          {
            event: 'box.direct_create_fallback',
            jobId: job.id,
            runnerId: this.runner.id,
            err: error,
          },
          `Could not notify the runner about the requeued job ${job.id}`,
        )
      })
      return
    }
    if (outcome.kind === 'rejected') {
      // Deliberately failJobWithoutCompletion: the rejection path skips
      // handleJobCompletion and with it recordBoxJobOutcome, so the box.create
      // metric records runner-reported outcomes only (single-writer design,
      // accepted in the #3278 review). The create call surfaces the failure to
      // the tenant through the Box error the sync loop's catch writes.
      const failed = await this.jobService.failJobWithoutCompletion(job.id, outcome.message).catch((error) => {
        this.logger.warn(`Could not mark the rejected job ${job.id} FAILED: ${error}`)
        return undefined
      })
      if (!failed) {
        // Persisting the failure failed, so the job stays IN_PROGRESS: the
        // callback or the stale-job sweep must own its convergence, and
        // writing a Box ERROR now would recreate the delete block against a
        // live incomplete job.
        this.logger.warn(
          { event: 'box.direct_create_rejected', jobId: job.id, runnerId: this.runner.id },
          `Could not persist the rejected job ${job.id} failure; leaving it to the callback or sweep`,
        )
        return
      }
      // The message alone reaches the logs and the cause stays a plain Error:
      // a raw AxiosError cause would let a future serializer expand
      // cause.config with the runner Authorization header and the job payload.
      throw new Error('Direct CREATE_BOX dispatch rejected by the runner', { cause: new Error(outcome.message) })
    }
    // Ambiguous outcome: the runner may already be executing the job, so it
    // must stay IN_PROGRESS and neither the job nor the Box is failed here.
    // It still leaves the direct-dispatching state — a restart from here on
    // replays it like any other IN_PROGRESS job. Only safe scalars are logged:
    // the raw AxiosError would carry the runner Authorization header and the
    // serialized job payload with its secrets.
    const axiosCause = axios.isAxiosError(outcome.cause) ? outcome.cause : undefined
    await this.jobService.markDirectCreateAccepted(job.id, this.runner.id).catch((error) => {
      this.logger.warn(`Could not clear direct-dispatching on ambiguous job ${job.id}: ${error}`)
    })
    this.logger.warn(
      {
        event: 'box.direct_create_unknown',
        jobId: job.id,
        runnerId: this.runner.id,
        code: axiosCause?.code,
        errorName: axiosCause
          ? axiosCause.name
          : outcome.cause instanceof Error
            ? outcome.cause.name
            : typeof outcome.cause,
      },
      `Direct CREATE_BOX dispatch outcome unknown; job ${job.id} stays IN_PROGRESS for the sweep or callback`,
    )
  }

  private async postDirectCreate(job: Job): Promise<DirectCreateDispatchOutcome> {
    try {
      const response = await axios.post(
        `${this.runner.apiUrl!.replace(/\/+$/, '')}/internal/jobs/${encodeURIComponent(job.id)}/direct-create`,
        new JobDto(job),
        {
          headers: { Authorization: `Bearer ${this.runner.apiKey}` },
          timeout: 10_000,
          // The request carries the runner credential and the job payload;
          // never let a misconfigured apiUrl redirect them elsewhere.
          maxRedirects: 0,
        },
      )
      if (response.status === 202) return { kind: 'accepted' }
      return this.httpOutcome(response.status)
    } catch (error) {
      if (axios.isAxiosError(error) && error.response !== undefined) {
        return this.httpOutcome(error.response.status, error)
      }
      const code = axios.isAxiosError(error) ? (error.code ?? '') : ''
      if (DIRECT_CREATE_FALLBACK_CODES.has(code)) {
        const message = `Runner unreachable (${code})`
        return { kind: 'fallback', code, message, cause: error }
      }
      return { kind: 'unknown', cause: error }
    }
  }

  /**
   * Classifies an answered status. The direct-create intake never leaves work
   * behind when it answers 404 (route missing, e.g. a rolled-back binary) or 503
   * (stopping, capacity), so those fall back to the long-poll chain. A 502 or
   * 504 can only come from a proxy answering while the runner is already
   * executing, so it stays ambiguous. Every other status is a rejection the
   * runner itself produced.
   */
  private httpOutcome(status: number, cause?: unknown): DirectCreateDispatchOutcome {
    if (DIRECT_CREATE_FALLBACK_STATUSES.has(status)) {
      const message = `Runner answered HTTP ${status}`
      return { kind: 'fallback', code: `HTTP_${status}`, message, cause: cause ?? new Error(message) }
    }
    if (status === 502 || status === 504) {
      return { kind: 'unknown', cause: cause ?? new Error(`Gateway answered HTTP ${status}`) }
    }
    const message = `Runner returned HTTP ${status}`
    return { kind: 'rejected', message, cause: cause ?? new Error(message) }
  }

  private async prepareCreate(
    box: Box,
    image: string,
    metadata: Record<string, string> | undefined,
    { nestedVirtualization, nativeVmm, bootLimits, runtimeLogsEnabled = false }: RunnerCreateOptions,
  ) {
    if (!image) {
      throw new Error(`Box ${box.id} has no image; cannot create on runner`)
    }

    if (box.privileged && !this.runner.supportsPrivileged) {
      throw new Error(`Runner ${this.runner.id} does not support privileged Boxes`)
    }
    const enabled = this.config.get('secretServer.enabled')
    const secrets = box.secrets ?? []
    if (!enabled && secrets.some((secret) => secret.secretId !== undefined)) {
      throw new Error('Secret references require Secret Server to be enabled')
    }
    if (enabled && secrets.some((secret) => !secret.secretId)) {
      throw new Error('Secret Server requires secret references; migrate inline secrets before enabling')
    }

    await this.assertFilestoreVolumeSupport(box)
    const extended = requiresExtendedOutbound(box)
    if (extended && !supportsExtendedOutbound(this.runner, box)) {
      throw new Error('Extended outbound policy requires a capable v2 runner')
    }
    const payload = {
      id: box.id,
      ...(nativeVmm ? { nativeVmm: true } : {}),
      ...(nestedVirtualization ? { nestedVirtualization: true } : {}),
      ...(runtimeLogsEnabled ? { runtimeLogsEnabled: true } : {}),
      image,
      osUser: box.osUser,
      cpuQuota: box.cpu,
      bootLimits,
      gpuQuota: box.gpu,
      memoryQuota: memoryGiBOf(box),
      storageQuota: box.disk,
      env: box.env,
      runAsUser: box.runAsUser,
      privileged: box.privileged,
      workingDir: box.workingDir,
      entrypoint: box.entrypoint,
      cmd: box.cmd,
      volumes: toRunnerVolumes(box.volumes),
      secrets: box.secrets?.map((secret) => ({
        name: secret.name,
        ...(!enabled ? { value: secret.value } : {}),
        hosts: secret.hosts,
        placeholder: secret.placeholder,
        headers: secret.headers,
      })),
      ...(extended
        ? outboundJobFields(box)
        : { outboundEnabled: box.outboundEnabled, outboundAllowNet: box.outboundAllowNet ?? undefined }),
      metadata,
      authToken: box.authToken,
      organizationId: box.organizationId,
      regionId: box.region,
    }

    return { payload, enabled, secrets }
  }

  // The payload never enters Job or the fallback queue. Secret issuance
  // shares the locked grant transaction with the proxy authorization.
  async proxyCreatePayload(
    manager: EntityManager,
    box: Box,
    image: string,
    metadata: Record<string, string>,
    options: RunnerCreateOptions,
  ) {
    const { payload, enabled, secrets } = await this.prepareCreate(box, image, metadata, options)
    if (!enabled || !secrets.length) return payload
    const secretCredential = await this.credentials.issue(
      {
        runnerId: this.runner.id,
        boxId: box.id,
        organizationId: box.organizationId,
        secretIds: secrets.map((secret) => secret.secretId),
      },
      manager,
    )
    return { ...payload, secretCredential }
  }

  @WithInstrumentation('box.runner_create_dispatch')
  async createBox(
    box: Box,
    image: string,
    metadata?: { [key: string]: string },
    { fenceCommittedSnapshot = false, ...options }: RunnerCreateOptions = {},
  ): Promise<StartBoxResponse | undefined> {
    const { payload, enabled, secrets } = await this.prepareCreate(box, image, metadata, options)
    const direct = this.supportsDirectCreate()
    if (enabled && secrets.length) {
      const job = await this.jobRepository.manager.transaction(async (manager) => {
        const secretCredential = await this.credentials.issue(
          {
            runnerId: this.runner.id,
            boxId: box.id,
            organizationId: box.organizationId,
            secretIds: secrets.map((secret) => secret.secretId),
          },
          manager,
        )
        return this.createCreateBoxJob(manager, box, { ...payload, secretCredential }, direct, fenceCommittedSnapshot)
      })
      if (direct) {
        await this.dispatchDirectCreate(job)
      } else {
        await this.jobService.notifyRunner(job.runnerId, job.id)
      }
    } else {
      const job = await this.createCreateBoxJob(null, box, payload, direct, fenceCommittedSnapshot)
      if (direct) await this.dispatchDirectCreate(job)
    }

    this.logger.debug(`Created CREATE_BOX job for box ${box.id} on runner ${this.runner.id}`)

    //  Daemon version is set in the job result metadata once the runner completes the job.
    return undefined
  }

  async startBox(
    boxId: string,
    authToken: string,
    metadata: Record<string, string>,
    boxSnapshot: Box,
    bootLimits?: BootLimits,
    runtimeLogsEnabled = false,
  ): Promise<StartBoxResponse | undefined> {
    await this.jobService.createJob(
      null,
      JobType.START_BOX,
      this.runner.id,
      ResourceType.BOX,
      boxId,
      {
        authToken,
        metadata,
        bootLimits,
        ...outboundJobFields(boxSnapshot),
        ...(runtimeLogsEnabled ? { runtimeLogsEnabled: true } : {}),
      },
      { boxSnapshot },
    )
    return undefined
  }

  async stopBox(boxId: string, force?: boolean): Promise<void> {
    await this.jobService.createJob(null, JobType.STOP_BOX, this.runner.id, ResourceType.BOX, boxId, {
      force,
    })

    this.logger.debug(`Created STOP_BOX job for box ${boxId} on runner ${this.runner.id}`)
  }

  async destroyBox(boxId: string, boxSnapshot?: Box): Promise<void> {
    if (boxSnapshot) {
      await this.jobService.createJob(null, JobType.DESTROY_BOX, this.runner.id, ResourceType.BOX, boxId, undefined, {
        boxSnapshot,
      })
    } else {
      await this.jobService.createJob(null, JobType.DESTROY_BOX, this.runner.id, ResourceType.BOX, boxId)
    }

    this.logger.debug(`Created DESTROY_BOX job for box ${boxId} on runner ${this.runner.id}`)
  }

  async recoverBox(): Promise<void> {
    throw new Error('Recovering boxes with runner API version 2 is not supported')
  }

  async updateNetworkSettings(
    _boxId: string,
    _outboundEnabled?: boolean,
    _outboundAllowNet?: string[],
    _networkLimitEgress?: boolean,
  ): Promise<void> {
    throw new Error('Live network settings updates with runner API version 2 are not supported')
  }
}
