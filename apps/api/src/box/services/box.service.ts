/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { billingAdmission } from './billing-admission'
import { assertCpuAllocation } from '../utils/cpu-allocation'
import { requestedMemoryMib } from '../utils/memory-allocation'
import { resourceChanges } from '../utils/runner-box-operations'
import {
  BadGatewayException,
  BadRequestException,
  HttpException,
  InternalServerErrorException,
  ForbiddenException,
  Injectable,
  Logger,
  NotFoundException,
  ConflictException,
  ServiceUnavailableException,
} from '@nestjs/common'
import { InjectRepository } from '@nestjs/typeorm'
import { randomUUID } from 'crypto'
import {
  Not,
  Repository,
  LessThan,
  MoreThan,
  In,
  IsNull,
  JsonContains,
  FindOptionsWhere,
  ILike,
  EntityManager,
  Raw,
} from 'typeorm'
import { BoxPublicStatus, publicBoxStatus } from '../utils/box-public-status'
import { reportedBoxState } from '../utils/box-state.util'
import { boxExecSnapshotConfig } from '../../config/configuration'
import { Box } from '../entities/box.entity'
import { isBoxNameConflict, persistWithGeneratedBoxName } from '../utils/box-name-generator'
import { boxImageIsOrgOwned } from '../utils/image-ownership.util'
import { boxVolumeForDispatch } from '../utils/box-volume.util'
import { isFilestoreVolume } from '../entities/volume.entity'
import { CreateBoxDto } from '../dto/create-box.dto'
import { appForEnvironment } from './app-environment'
import { BoxState } from '../enums/box-state.enum'
import { isTerminalAgent, requireMayRun } from '../utils/terminal-agent'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxCreationLimitExceededError } from '../errors/box-creation-limit.error'
import { BoxConflictError } from '../errors/box-conflict.error'
import { isBoxCommerciallyAdmitted } from '../utils/box-admission.util'
import { noEffect } from '../../common/replay-no-effect'
import { BoxClass } from '../enums/box-class.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { chargedNativeTombstone, pendingDeletionTarget } from '../constants/checkpoint-deletion'
import { GetRunnerParams, RunnerService } from './runner.service'
import { BoxExitCodeService } from './box-exit-code.service'
import { BoxError } from '../../exceptions/box-error.exception'
import {
  BoxReadinessError,
  isControlPlaneTimeout,
  isRunnerVmReadinessTimeout,
  type BoxFailure,
} from '../errors/box-readiness.error'
import { LockCode, RedisLockProvider } from '../common/redis-lock.provider'
import { RunnerState } from '../enums/runner-state.enum'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { BadRequestError } from '../../exceptions/bad-request.exception'
import { Cron, CronExpression } from '@nestjs/schedule'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { ImageAdmissionService, type ColdPullTicket } from '../../image/services/image-admission.service'
import { ImagePreparationService } from '../../image/services/image-preparation.service'
import { ImagePullFailureService } from '../../image/services/image-pull-failure.service'
import { ImageResolverService } from '../../image/services/image-resolver.service'
import { ImageRegistrarService, ReportedImage } from '../../image/services/image-registrar.service'
import { BoxWarmPoolService } from './box-warm-pool.service'
import { EventEmitter2, OnEvent } from '@nestjs/event-emitter'
import { RunnerEvents } from '../constants/runner-events'
import { WarmPoolEvents } from '../constants/warmpool-events.constants'
import { WarmPoolTopUpRequested } from '../events/warmpool-topup-requested.event'
import { Runner } from '../entities/runner.entity'
import { Organization } from '../../organization/entities/organization.entity'
import { BoxEvents } from '../constants/box-events.constants'
import { BoxStateRequest, BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import { BoxResourcesUpdatedEvent } from '../events/box-resources-updated.event'
import { BoxDestroyedEvent } from '../events/box-destroyed.event'
import { BoxStartedEvent } from '../events/box-started.event'
import { BoxDesiredStateUpdatedEvent } from '../events/box-desired-state-updated.event'
import { BoxStoppedEvent } from '../events/box-stopped.event'
import { OrganizationService } from '../../organization/services/organization.service'
import { OrganizationEvents } from '../../organization/constants/organization-events.constant'
import { OrganizationSuspendedBoxStoppedEvent } from '../../organization/events/organization-suspended-box-stopped.event'
import { TypedConfigService } from '../../config/typed-config.service'
import { WarmPool } from '../entities/warm-pool.entity'
import { BoxDto, BoxDtoReads, BoxSecret, BoxVolume } from '../dto/box.dto'
import { type RunnerAdapter, RunnerAdapterFactory } from '../runner-adapter/runnerAdapter'
import {
  DISABLED_OUTBOUND_RULES_ERROR,
  hasDisabledOutboundRules,
  validateNetworkAllowList,
} from '../utils/network-validation.util'
import { NetworkMode } from '../enums/network-mode.enum'
import { networkMode } from '../utils/network-policy.util'
import { VolumeService } from './volume.service'
import { FilestoreInstanceResolver } from './filestore-instance.resolver'
import { PaginatedList } from '../../common/interfaces/paginated-list.interface'
import {
  BoxSortField,
  BoxSortDirection,
  DEFAULT_BOX_SORT_FIELD,
  DEFAULT_BOX_SORT_DIRECTION,
} from '../dto/list-boxes-query.dto'
import { createRangeFilter } from '../../common/utils/range-filter'
import { recordBoxRequested, recordWarmPoolClaim } from '../utils/box-business-event.util'
import { mutationFailureType, recordBusinessEvent } from '../../common/utils/business-event.util'
import { Context } from '../../common/context/context'
import { PlatformReason } from '../../common/context/platform-reason.enum'
import { LogExecution } from '../../common/decorators/log-execution.decorator'
import { nanoid } from 'nanoid'
import { startTimedOperation, WithInstrumentation } from '../../common/decorators/otel.decorator'
import { context as otelContext, trace as otelTrace } from '@opentelemetry/api'
import { validateMountPaths, validateSubpaths } from '../utils/volume-mount-path-validation.util'
import { BoxRepository, ProxyCoordinationRequired } from '../repositories/box.repository'
import type { ProxyCaller } from '../outbound-proxy/proxy-proof'
import { ProxyWorkStore, inspectRoute } from '../outbound-proxy/proxy-work.store'
import { readyForProxy } from '../utils/proxy-runner'
type RouteChange = (OutboundPolicy & { udp?: 'proxy' | 'blocked' }) | { proxy: string | null }

import { Job } from '../entities/job.entity'
import { JobService } from './job.service'
import { JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { RegionService } from '../../region/services/region.service'
import { BoxCreatedEvent } from '../events/box-create.event'
import { InjectRedis } from '@nestjs-modules/ioredis'
import { Redis } from 'ioredis'
import {
  BOX_LOOKUP_CACHE_TTL_MS,
  BOX_ORG_ID_CACHE_TTL_MS,
  boxLookupCacheKeyById,
  boxLookupCacheKeyByName,
  boxOrgIdCacheKeyById,
  boxOrgIdCacheKeyByName,
} from '../utils/box-lookup-cache.util'
import { BoxLookupCacheInvalidationService } from './box-lookup-cache-invalidation.service'
import { type FlightWaitOwner, Singleflight } from '../../common/utils/singleflight.util'
import { withPgOperation } from '../../common/utils/pg-operation'
import { copyEntity } from '../../common/utils/entity-copy.util'
import { Region } from '../../region/entities/region.entity'
import { BoxActivityService } from './box-activity.service'
import { BoxCreationQuotaService } from './box-creation-quota.service'
import { assertWithinPerBoxLimits, PerBoxLimits } from './per-box-limits'
import { OrganizationBoxLimitsService } from '../../organization/services/organization-box-limits.service'
import { requiresFreshBox } from '../utils/warm-pool-eligibility.util'
import { reserveBoxSecretTransfer } from './box-secret-cleanup.service'
import {
  probeVolumeMountOptions,
  requiresVolumeMountOptions,
  VOLUME_MOUNT_OPTIONS_CAPABILITY,
  VOLUME_MOUNT_OPTIONS_UNSUPPORTED_MESSAGE,
} from '../utils/runner-volume-mount-options'
import { SecretServerClient } from './secret-server-client'
import {
  extendedRequest,
  placement,
  DUAL_STACK,
  needsIPv6,
  storedDenies,
  requiresExtendedOutbound,
  supportsExtendedOutbound,
} from '../utils/extended-outbound'
import { assertOutboundFits, OutboundPolicy, setRunnerOutbound } from '../runner-adapter/network-policy'
import { isCuratedSelector, withoutRegistryProxy } from '../../image/utils/image-ref.util'
import { failureCodeOf, sanitizeBoxError } from '../utils/sanitize-error.util'
import {
  AUTO_DELETE_DISABLED,
  AUTO_STOP_DISABLED,
  DEFAULT_AUTO_STOP_SECONDS,
  DEFAULT_AUTO_RESUME,
  MIN_AUTO_STOP_SECONDS,
} from '../constants/box-lifecycle.constants'

// An image does not decide how large a box is. These once stood in for values
// the removed image subsystem supplied, and resolution is back now without
// them changing hands — deliberately, because the alternative is that rotating
// an image silently resizes every box booted from it. They are the contract,
// not a stopgap.
const DEFAULT_BOX_CPU = 1
const DEFAULT_BOX_MEM = 1
const DEFAULT_BOX_DISK = 10
const DEFAULT_BOX_GPU = 0

// Leave room inside the proxy's two-second delivery timeout.
const PREVIEW_ACTIVITY_TIMEOUT_MS = 1500
const ERROR_RETRY = { lockTtlSec: 30, maxAttempts: 2, windowSec: 900, cooldownSec: 15 } as const
const INCREMENT_WITH_TTL_SCRIPT =
  "local c=redis.call('incr',KEYS[1]);if c==1 or redis.call('ttl',KEYS[1])<0 then redis.call('expire',KEYS[1],ARGV[1]) end;return c"
const errorStartRetryKey = (boxId: string) => `box:error-start-retry:${boxId}`
const errorStartRetryCooldownKey = (boxId: string) => `box:error-start-retry-cooldown:${boxId}`

export type SpeculativeAdmissionWork = {
  maxCreatedBoxes: Promise<number | undefined>
  resourceLimits: Promise<PerBoxLimits>
  /** What the caller persisted this create as: fresh speculative boxes stay
   * PENDING until finalize commits, while warm-pool claims commit as already
   * ADMITTED (a STARTED pool box has no startup race to overlap). */
  persistedAdmission?: BoxCreationAdmission
  done: () => Promise<void>
}

export type BoxCreationOptions = {
  /** Cloud Apps can finish a deployment whose old Box is already being deleted. */
  checkBillingAdmission?: () => void
  onStarted?: () => void
  maxCreatedBoxes?: number
  /** Kicked off by the caller so admission resolves alongside the other create reads. */
  maxCreatedBoxesPromise?: Promise<number | undefined>
  speculativeAdmission?: SpeculativeAdmissionWork
  proxy?: string
  proxyCaller?: ProxyCaller
  udp?: 'blocked' | 'proxy'
  /** Authenticated creator, supplied by the caller rather than the request DTO. */
  createdBy?: string
  /** Internal transactional admission/ownership; never accepted from a public DTO. */
  onPersist?: (manager: EntityManager, box: Box) => Promise<void>
  /** Trusted Cloud App provisioning context, supplied independently of the public DTO. */
  appEnvironmentId?: string
}

export type ProxyAdmission = (box: Box, boxId: string) => void

function invalidSecretConfig(secret: BoxSecret, message: string) {
  return secret.secretId
    ? new BadGatewayException({ message, code: 'upstream_unavailable' })
    : new BadRequestException({ message, code: 'invalid_argument' })
}

export function validateSecrets(secrets: BoxSecret[] | undefined): void {
  const forbidden = new Set([
    'host',
    'connection',
    'proxy-connection',
    'proxy-authenticate',
    'proxy-authorization',
    'keep-alive',
    'te',
    'trailer',
    'upgrade',
    'content-length',
    'transfer-encoding',
  ])
  // RFC 9110 token syntax; the denied names are Go httputil hopHeaders
  // plus Host and Content-Length, matching the Rust create check.
  const token = /^[!#$%&'*+.^_`|~0-9A-Za-z-]+$/
  // HTTP field values deliberately reject these control bytes, except HTAB.
  // eslint-disable-next-line no-control-regex
  const controls = /[\x00-\x08\x0a-\x1f\x7f]/
  const seen = new Set<string>()

  for (const secret of secrets ?? []) {
    if (!secret.hosts?.length || secret.hosts.some((host) => !host)) {
      throw invalidSecretConfig(secret, `Secret ${secret.name} must list non-empty hosts`)
    }
    const headers = secret.headers
    if (!headers || typeof headers !== 'object' || Array.isArray(headers) || Object.keys(headers).length === 0) {
      throw invalidSecretConfig(
        secret,
        `secret ${JSON.stringify(secret.name)} has no headers; recreate the box with headers`,
      )
    }
    if (!secret.secretId && (typeof secret.value !== 'string' || controls.test(secret.value))) {
      throw invalidSecretConfig(secret, `Secret ${secret.name} has an invalid header value`)
    }
    const ownHeaders = new Set<string>()
    const hosts = new Set(secret.hosts.map((value) => value.toLowerCase()))
    for (const [header, template] of Object.entries(headers)) {
      const normalizedHeader = header.toLowerCase()
      if (!token.test(header) || forbidden.has(normalizedHeader) || ownHeaders.has(normalizedHeader)) {
        throw invalidSecretConfig(secret, `Secret ${secret.name} has an invalid or duplicate header name`)
      }
      ownHeaders.add(normalizedHeader)
      // Check template and value separately: braces in the value are literal,
      // and rendering cannot introduce a control byte absent from both inputs.
      if (typeof template !== 'string' || !/^[^{}]*\{value\}[^{}]*$/.test(template) || controls.test(template)) {
        throw invalidSecretConfig(secret, `Secret ${secret.name} has an invalid header template`)
      }
      for (const host of hosts) {
        const key = `${host}\0${normalizedHeader}`
        if (seen.has(key)) {
          throw new BadRequestException({
            message: `Conflicting secrets on host ${host} for header ${header}`,
            code: 'invalid_argument',
          })
        }
        seen.add(key)
      }
    }
  }
}

@Injectable()
export class BoxService {
  private readonly logger = new Logger(BoxService.name)
  // Coalesce concurrent misses without adding a result cache. The proxy
  // lifecycle lock and readiness gap check use PostgreSQL directly.
  private boxLookupSingleflight?: Singleflight

  constructor(
    private readonly boxRepository: BoxRepository,
    @InjectRepository(Runner)
    private readonly runnerRepository: Repository<Runner>,
    private readonly runnerService: RunnerService,
    private readonly boxExitCodeService: BoxExitCodeService,
    private readonly volumeService: VolumeService,
    private readonly configService: TypedConfigService,
    private readonly warmPoolService: BoxWarmPoolService,
    private readonly eventEmitter: EventEmitter2,
    private readonly organizationService: OrganizationService,
    private readonly runnerAdapterFactory: RunnerAdapterFactory,
    @InjectRedis() private readonly redis: Redis,
    private readonly regionService: RegionService,
    private readonly boxLookupCacheInvalidationService: BoxLookupCacheInvalidationService,
    private readonly boxActivityService: BoxActivityService,
    @InjectRepository(Job)
    private readonly jobRepository: Repository<Job>,
    private readonly jobService: JobService,
    private readonly imageAdmissionService: ImageAdmissionService,
    private readonly imageResolverService: ImageResolverService,
    private readonly imageRegistrarService: ImageRegistrarService,
    private readonly imagePreparationService: ImagePreparationService,
    private readonly imagePullFailureService: ImagePullFailureService,
    private readonly organizationBoxLimits: OrganizationBoxLimitsService,
    private readonly secretServerClient: SecretServerClient,
    private readonly filestoreInstanceResolver: FilestoreInstanceResolver,
    private readonly redisLockProvider: RedisLockProvider,
    private readonly creationQuota?: BoxCreationQuotaService,
    private readonly proxyBoots?: ProxyWorkStore,
  ) {}

  protected getLockKey(id: string): string {
    return `box:${id}:state-change`
  }

  /**
   * Assigns `box` to a schedulable runner, then persists it.
   *
   * Nothing locks the runner row across the gap between the candidate query —
   * which already filters out draining, unschedulable and non-READY runners —
   * and the insert. A drain landing inside that gap therefore wins the row but
   * not the box: the runner ends up marked draining with this box assigned to
   * it. That is the deliberate trade, and it is how schedulers usually settle
   * it: Nomad re-checks node eligibility only when the plan is applied
   * (`evaluateNodePlan`, nomad/plan_apply.go:837-861, over a read-only memdb
   * snapshot), and Kubernetes lets the kubelet reject a pod the scheduler
   * already bound (`predicateAdmitHandler.Admit`,
   * pkg/kubelet/lifecycle/predicate.go:118-207). A lock here buys a fence over
   * milliseconds and charges every create for it — waiting behind runner
   * lifecycle writers, and unable to tell "busy" from "unusable" when it loses.
   *
   * Draining is not a hard exclusion, it is "no new work, wait out the boxes
   * already here". A box that slips in is one more box to wait out:
   * `handleCheckDecommissionRunners` counts assignments before each transition
   * and resets its counter while any remain, so the runner keeps draining and
   * the box keeps running.
   */
  @WithInstrumentation('box.persist_available_runner')
  private async persistOnAvailableRunner(
    box: Box,
    runnerParams: GetRunnerParams,
    persist: (runner: Runner) => Promise<Box>,
  ): Promise<Box> {
    const runner = await this.runnerService.getRandomAvailableRunner({
      ...runnerParams,
      ...placement(box),
      ...(box.privileged ? { requiresPrivileged: true } : {}),
      ...(box.requiresVolumeMountOptions || requiresVolumeMountOptions(box.volumes)
        ? { requiredCapability: VOLUME_MOUNT_OPTIONS_CAPABILITY }
        : {}),
    })
    box.runnerId = runner.id
    otelTrace.getActiveSpan()?.setAttribute('box.runner_id', runner.id)
    return persist(runner)
  }

  private assertLifecycleStatesValid(box: Box): void {
    if (!Object.values(BoxState).includes(box.state) || !Object.values(BoxDesiredState).includes(box.desiredState)) {
      throw new InternalServerErrorException('Box has an invalid stored lifecycle state')
    }
  }

  private assertBoxNotErrored(box: Box): void {
    if (box.state === BoxState.ERROR) {
      throw new BoxReadinessError(box, box.id)
    }
  }

  /** A Box stays while the deletion it waits for is retried: one that failed, or one that cancelled a checkpoint. */
  private deletionPending(box: Partial<Pick<Box, 'state' | 'desiredState'>>): boolean {
    return box.state === BoxState.ERROR && box.desiredState === BoxDesiredState.DESTROYED
  }

  /**
   * The refusal for a Box that failed. `requestDestroy` leaves the cause of an
   * earlier failure on the row, so a deletion in progress still carries e.g. a
   * start error: the status of the Box's latest deletion job alone says whether
   * the deletion itself failed. Until a deletion job has failed, the Box is
   * reported as being deleted.
   */
  async readinessError(
    box: BoxFailure & Pick<Box, 'id'> & Partial<Pick<Box, 'state' | 'desiredState'>>,
    message?: string,
  ): Promise<HttpException> {
    if (!this.deletionPending(box)) return new BoxReadinessError(box, box.id, message)
    const job = await this.jobRepository.findOne({
      where: { resourceType: ResourceType.BOX, resourceId: box.id, type: JobType.DESTROY_BOX },
      order: { createdAt: 'DESC' },
    })
    if (job?.status !== JobStatus.FAILED) {
      return new ConflictException({ message: `Box ${box.id} is being deleted`, code: 'invalid_state', boxId: box.id })
    }
    // The job can finish before reconciliation replaces the previous failure on the Box.
    const failure = job.errorMessage ? sanitizeBoxError(job.errorMessage) : undefined
    const engineFailure = (failure ? failure.code : box.failureCode) === 'engine_unavailable'
    return new BoxReadinessError(
      {
        failureCode: engineFailure ? 'engine_unavailable' : 'internal',
        errorReason: failure?.errorReason,
        recoverable: failure?.recoverable,
      },
      box.id,
      message ?? 'Box deletion failed',
      job.status,
    )
  }

  /** Refuses a Box whose deletion is still due or failed; a caller who must not learn that reads the row without this check and hides the Box first. */
  async assertDeletionNotFailed(box: Box): Promise<void> {
    if (this.deletionPending(box)) throw await this.readinessError(box)
  }

  async createForWarmPool(warmPoolItem: WarmPool): Promise<Box> {
    assertCpuAllocation(warmPoolItem.cpu)
    // The far side of `requiresFreshBox`'s image rule. A warm box is created
    // with no organization and handed to whichever one claims it, so a pool row
    // naming a tenant's image would put that image's contents in front of
    // another tenant. Logged as well as thrown: a top-up arrives as an event, and
    // the loop that fires it collects rejections with `allSettled`, so a throw
    // alone would leave an operator with a pool that silently never fills.
    if (!isCuratedSelector(warmPoolItem.image)) {
      const message = `Warm pool ${warmPoolItem.id} names '${warmPoolItem.image}', which is not a curated image`
      this.logger.error(message)
      throw new BoxError(message)
    }

    const box = new Box(warmPoolItem.target)

    box.organizationId = BOX_WARM_POOL_UNASSIGNED_ORGANIZATION

    box.class = warmPoolItem.class
    box.image = warmPoolItem.image
    // Asserted curated a few lines up, so this is not a second opinion — it is
    // the same one, written down before the curated set can move under it.
    box.imageIsOrgOwned = false
    box.osUser = warmPoolItem.osUser
    box.env = warmPoolItem.env || {}

    box.cpu = warmPoolItem.cpu
    box.gpu = warmPoolItem.gpu
    box.mem = warmPoolItem.mem
    box.memoryMib = warmPoolItem.mem * 1024
    box.disk = warmPoolItem.disk

    box.pending = true

    return this.persistOnAvailableRunner(box, { regions: [box.region], boxClass: box.class }, () =>
      this.boxRepository.insert(box),
    )
  }

  @WithInstrumentation('box.service_create')
  async create(
    createBoxDto: CreateBoxDto,
    organization: Organization,
    ctx: Context,
    options: BoxCreationOptions = {},
  ): Promise<BoxDto> {
    const checkBillingAdmission =
      options.checkBillingAdmission ?? (() => billingAdmission.assertAllowed(organization.id))
    checkBillingAdmission()
    // Admission's Commerce plan read is the slowest leg; the caller starts it
    // so all four independent reads below resolve concurrently. The
    // speculative path carries the plan and per-box limits reads inside its
    // admission work instead, also started by the caller before dispatch.
    const speculative = options.speculativeAdmission !== undefined
    const admissionPromise = speculative
      ? Promise.resolve(undefined)
      : Promise.resolve(options.maxCreatedBoxesPromise ?? options.maxCreatedBoxes)
    const policyPromise = this.organizationService.readBoxCreationPolicy(organization.id, 'admission')
    const regionPromise = this.getValidatedOrDefaultRegion(organization, createBoxDto.target)
    const limitsPromise =
      options.speculativeAdmission?.resourceLimits ??
      this.organizationBoxLimits.resolve(organization, { forCreation: true })
    const [admission, policy, regionResult, limitsResult] = await Promise.allSettled([
      admissionPromise,
      policyPromise,
      regionPromise,
      limitsPromise,
    ])

    if (admission.status === 'rejected') throw admission.reason
    const maxCreatedBoxes = admission.value
    if (policy.status === 'rejected') throw policy.reason
    const outboundEnabled = createBoxDto.outboundEnabled ?? !organization.boxLimitedNetworkEgress
    const extended = extendedRequest(createBoxDto)
    const denies = this.resolveOutboundAllowNet(createBoxDto.outboundDenyNet ?? [])
    const stored = storedDenies(createBoxDto.outboundAllowNet, denies)
    const allows = this.resolveOutboundAllowNet(createBoxDto.outboundAllowNet ?? [])
    if (hasDisabledOutboundRules(outboundEnabled ? 'enabled' : 'disabled', createBoxDto.outboundAllowNet)) {
      throw new BadRequestError(DISABLED_OUTBOUND_RULES_ERROR)
    }
    assertOutboundFits({ mode: outboundEnabled ? 'enabled' : 'disabled', allow_net: allows ?? [], deny_net: denies })
    if (regionResult.status === 'rejected') throw regionResult.reason
    const region = regionResult.value
    const resolvedOptions = { ...options, maxCreatedBoxes }

    try {
      const boxClass = this.getValidatedOrDefaultClass(createBoxDto.class)

      const cpu = createBoxDto.cpu ?? DEFAULT_BOX_CPU
      const mem = createBoxDto.memory ?? DEFAULT_BOX_MEM
      const memoryMib = requestedMemoryMib(mem)
      const disk = createBoxDto.disk ?? DEFAULT_BOX_DISK
      const gpu = createBoxDto.gpu ?? DEFAULT_BOX_GPU
      // Check size before dispatch. Only the Box count can wait until startup.
      if (limitsResult.status === 'rejected') throw limitsResult.reason
      assertWithinPerBoxLimits(cpu, mem, disk, limitsResult.value)
      this.organizationService.assertOrganizationIsNotSuspended(organization)

      const entries = createBoxDto.secrets ?? []
      const secrets = entries.length ? await this.secretServerClient.resolveForBox(organization.id, entries) : []
      validateSecrets(secrets)

      // Admission decides whether this organization may boot from this image at
      // all; it is the gate that replaced "curated images only". It runs after
      // the suspension check, and before the resolver, so a refused image never
      // reaches the catalog query.
      await this.imageAdmissionService.assert(organization, createBoxDto.image)
      // Resolution turns what the caller asked for into the ref a runner is
      // given: the curated set answers its own selectors without a query, and
      // anything else is looked up in this organization's catalog — pinned to
      // the digest its catalog tag points at if the catalog knows it, passed
      // through as typed if it does not, which is how an image gets pulled the
      // first time. A repository the organization registered a login for is
      // handed over either way as a registry proxy ref, so that is what
      // `box.image` records for a private image.
      const resolvedImage = await this.imageResolverService.resolve(organization, createBoxDto.image)
      const image = resolvedImage.ref
      const appId =
        options.appEnvironmentId === undefined
          ? null
          : await appForEnvironment(this.boxRepository.manager, organization.id, options.appEnvironmentId)
      const needsFreshBox =
        options.proxy !== undefined ||
        appId !== null ||
        !!options.onPersist ||
        requiresFreshBox(
          extended && outboundEnabled
            ? { ...createBoxDto, outboundEnabled: undefined, outboundAllowNet: undefined }
            : createBoxDto,
          { ...policy.value, boxLimitedNetworkEgress: organization.boxLimitedNetworkEgress },
          resolvedImage,
        )

      if (createBoxDto.volumes && createBoxDto.volumes.length > 0) {
        const volumes = await this.volumeService.validateVolumes(
          organization.id,
          createBoxDto.volumes.map((v) => v.volumeId),
          options.appEnvironmentId,
        )
        // Replace the caller's selector with the volume it resolved to inside
        // this organization. A name is only unique per organization, but
        // everything downstream (the runner, the `boxlite-volume-<id>` bucket,
        // a filestore data directory `boxlite-filestore-<instance>/<id>`) reads
        // the stored value as a globally canonical id - see
        // VolumeService.validateVolumes. The filestore reference rides along
        // for the runner's mount dispatch with the address the API resolves
        // from its FILESTORE_INSTANCES configuration; the runner configures
        // no instances of its own. A name that left the configuration between
        // the volume's create and this dispatch fails loudly here.
        const resolvedVolumes = []
        for (const volume of createBoxDto.volumes) {
          const resolved = volumes.get(volume.volumeId)
          if (!resolved) {
            // validateVolumes keys every selector or throws, so this is
            // unreachable today. Fail closed anyway: the alternative fallback
            // is silently persisting the caller's own string, which is exactly
            // the tenant-controlled passthrough the resolution exists to stop.
            throw new BadRequestError(`Volume '${volume.volumeId}' could not be resolved`)
          }
          const instance = isFilestoreVolume(resolved)
            ? await this.filestoreInstanceResolver.resolve(resolved.instance, 'configured')
            : undefined
          resolvedVolumes.push(
            boxVolumeForDispatch({
              ...volume,
              volumeId: resolved.id,
              ...(instance
                ? { filestore: { instance: resolved.instance, server: instance.server, export: instance.export } }
                : {}),
            }),
          )
        }
        createBoxDto.volumes = resolvedVolumes
      } else if (image && !needsFreshBox) {
        //  No volumes requested — try to claim a pre-warmed box matching this image/spec
        //  before creating a fresh one.
        const skipWarmPool = (await this.redis.exists(`warm-pool:skip:${image}`)) === 1
        if (!skipWarmPool) {
          const warmPoolBox = await this.warmPoolService.fetchWarmPoolBox({
            ...(extended && { outbound: createBoxDto }),
            organizationId: organization.id,
            image,
            target: region.id,
            class: boxClass,
            cpu,
            mem,
            disk,
            gpu,
            osUser: createBoxDto.user || 'boxlite',
            env: createBoxDto.env || {},
            state: BoxState.STARTED,
          })

          const policyRunner =
            extended && warmPoolBox?.runnerId ? await this.runnerService.findOne(warmPoolBox.runnerId) : undefined
          if (warmPoolBox && (!extended || (policyRunner && supportsExtendedOutbound(policyRunner, createBoxDto)))) {
            checkBillingAdmission()
            try {
              const claimed = await this.assignWarmPoolBox(
                warmPoolBox,
                createBoxDto,
                organization,
                ctx,
                resolvedOptions,
                policyRunner ?? undefined,
              )
              if (claimed.runnerId) otelTrace.getActiveSpan()?.setAttribute('box.runner_id', claimed.runnerId)
              return claimed
            } catch (error) {
              if (!(error instanceof BoxConflictError || error instanceof NotFoundException)) throw error
              throw new ServiceUnavailableException({
                message: 'Warm pool Box is unavailable',
                code: 'upstream_unavailable',
              })
            }
          }
        }
      }

      const box = new Box(region.id, createBoxDto.name)

      box.organizationId = organization.id
      box.appId = appId
      box.environmentId = options.appEnvironmentId ?? null

      //  TODO: make configurable
      box.class = boxClass
      //  TODO: default user should be configurable
      box.osUser = createBoxDto.user || 'boxlite'
      // Only set when the caller actually asked. Collapsing "not supplied" into
      // a default here would hand every box a USER override its image may not
      // define — which is exactly what 16d9248bb removed.
      box.runAsUser = createBoxDto.runAsUser
      box.privileged = createBoxDto.privileged ?? false
      box.workingDir = createBoxDto.workingDir
      box.entrypoint = createBoxDto.entrypoint
      box.cmd = createBoxDto.cmd
      box.env = createBoxDto.env || {}
      box.labels = createBoxDto.labels || {}

      box.image = image
      // The resolver decided this, against the curated set as it stood when the
      // caller asked. Recomputing it later answers a different question.
      box.imageIsOrgOwned = resolvedImage.isOrgOwned
      box.cpu = cpu
      box.gpu = gpu
      box.mem = Math.ceil(mem)
      box.memoryMib = memoryMib
      box.disk = disk

      // POL-205: unset inbound access on the internal create DTO defaults disabled.
      box.inboundEnabled = createBoxDto.inboundEnabled ?? false

      // An explicit request wins; otherwise the organization's limited-egress
      // default decides.
      box.outboundEnabled = outboundEnabled
      box.outboundDenyNet = stored

      if (createBoxDto.outboundAllowNet !== undefined) {
        box.outboundAllowNet = allows
      }

      const lifecyclePolicy = this.resolveLifecyclePolicy({
        autoStop: createBoxDto.autoStop,
        autoDelete: createBoxDto.autoDelete,
        autoResume: createBoxDto.autoResume,
      })
      box.autoStop = lifecyclePolicy.autoStop
      box.autoDelete = lifecyclePolicy.autoDelete
      box.autoResume = lifecyclePolicy.autoResume

      if (createBoxDto.volumes !== undefined) {
        box.volumes = this.resolveVolumes(createBoxDto.volumes)
      }
      box.requiresVolumeMountOptions = createBoxDto.typedMountsRequested

      box.pending = true
      box.creationAdmission = speculative ? BoxCreationAdmission.PENDING : BoxCreationAdmission.ADMITTED
      box.creationAdmissionUpdatedAt = new Date()
      // Tell the controller what this create persisted as: fresh speculative
      // boxes stay PENDING until the deferred admission finalizes, while the
      // warm-pool claim below commits as already ADMITTED.
      if (speculative) options.speculativeAdmission!.persistedAdmission = BoxCreationAdmission.PENDING

      // Complete local validation before transferring values. Only references
      // may reach insertion, transactional callbacks, or creation events.
      const inline = secrets.filter((secret) => !secret.secretId)
      if (this.secretServerClient.enabled) this.secretServerClient.validateInline(inline)
      checkBillingAdmission()
      const claim =
        inline.length && this.secretServerClient.enabled
          ? await reserveBoxSecretTransfer(this.boxRepository.manager, organization.id, box.id)
          : undefined
      const initialize = claim
        ? async (manager: EntityManager) => {
            await claim(manager)
            const stored = await this.secretServerClient.storeBoxSecrets(
              box.id,
              organization.id,
              options.createdBy,
              inline,
            )
            let inlineIndex = 0
            box.secrets = secrets.map((secret) => (secret.secretId ? secret : stored[inlineIndex++]))
          }
        : undefined
      box.secrets = claim ? [] : secrets

      // No caller-provided name -> assign a fun default (e.g. "cozy-otter"),
      // falling back to "cozy-otter-{boxId}" if it collides with the per-org
      // @Unique(['organizationId', 'name']) constraint. Only the insert retries:
      // the chosen runner is still fine, it was the name that collided.
      //
      // Spend the cold-pull budget only after placement and refund only a
      // synchronous quota rejection with the ticket returned by that spend.
      let coldPullTicket: ColdPullTicket | undefined
      const insertedBox = await this.persistOnAvailableRunner(
        box,
        { regions: [region.id], boxClass, ...(options.proxy !== undefined ? { accepts: readyForProxy } : {}) },
        async (runner) => {
          checkBillingAdmission()
          let onPersist = options.onPersist
          const proxy = options.proxy
          if (proxy !== undefined) {
            const boots = this.proxyBoots
            if (!boots || speculative) throw new ServiceUnavailableException('Proxy admission unavailable')
            if (!readyForProxy(runner)) throw new ServiceUnavailableException('Proxy runner unavailable')
            onPersist = async (tx, inserted) => {
              await boots.reserveBoot(
                tx,
                {
                  boxId: inserted.id,
                  organizationId: inserted.organizationId,
                  runnerId: runner.id,
                  caller: options.proxyCaller,
                },
                proxy,
                options.udp,
              )
              await options.onPersist?.(tx, inserted)
            }
          }
          coldPullTicket = await this.imageAdmissionService.spendColdPullBudget(organization, resolvedImage)
          const insert = () =>
            initialize
              ? this.boxRepository.insert(box, resolvedOptions.maxCreatedBoxes, onPersist, initialize)
              : onPersist
                ? this.boxRepository.insert(box, resolvedOptions.maxCreatedBoxes, onPersist)
                : this.boxRepository.insert(box, resolvedOptions.maxCreatedBoxes)
          return createBoxDto.name
            ? insert()
            : persistWithGeneratedBoxName(box.id, (name) => {
                box.name = name
                return insert()
              })
        },
      ).catch(async (error: unknown) => {
        if (error instanceof BoxCreationLimitExceededError && coldPullTicket) {
          await this.imageAdmissionService.refundColdPullBudget(organization, resolvedImage, coldPullTicket)
        }
        throw error
      })

      if (insertedBox.runnerId) otelTrace.getActiveSpan()?.setAttribute('box.runner_id', insertedBox.runnerId)
      if (options.proxy !== undefined && insertedBox.runnerId)
        void this.jobService.notifyRunner(insertedBox.runnerId, insertedBox.id)
      recordBoxRequested('box.create', insertedBox, ctx)

      this.eventEmitter
        .emitAsync(
          BoxEvents.CREATED,
          new BoxCreatedEvent(
            copyEntity(insertedBox),
            { checkpointState: null },
            new BoxStateRequest(insertedBox, ctx),
          ),
        )
        .catch((err) => this.logger.error('Failed to emit BoxCreatedEvent', err))

      if (insertedBox.state === BoxState.STARTED) options.onStarted?.()
      return this.toBoxDto(insertedBox, { lastActivityAt: insertedBox.updatedAt, preparingImage: false })
    } catch (error) {
      if (error.code === 'BS001') throw new ConflictException('Referenced secret is being deleted or has been deleted')
      if (createBoxDto.name && isBoxNameConflict(error)) {
        throw new ConflictException({
          message: `Box with name ${createBoxDto.name} already exists`,
          code: 'already_exists',
        })
      }
      if (error.code === '23505') {
        throw new ServiceUnavailableException('Could not allocate a unique box name, please retry')
      }

      throw error
    }
  }

  @WithInstrumentation('box.warm_pool_claim')
  private async assignWarmPoolBox(
    warmPoolBox: Box,
    createBoxDto: CreateBoxDto,
    organization: Organization,
    ctx: Context,
    options: BoxCreationOptions,
    policyRunner?: Runner,
  ): Promise<BoxDto> {
    const { maxCreatedBoxes, onStarted } = options
    const speculative = options.speculativeAdmission !== undefined
    // Finish Commerce checks before taking an already running pool Box.
    if (!warmPoolBox.runnerId) {
      // Pure check on the picked entity; before the reservation below so a
      // malformed pick cannot orphan its own quota reservation for a minute.
      throw new InternalServerErrorException('Runner not found for warm pool box')
    }
    otelTrace.getActiveSpan()?.setAttribute('box.runner_id', warmPoolBox.runnerId)
    let reservedLimit: number | undefined
    if (speculative) {
      const [limit, limits] = await Promise.all([
        options.speculativeAdmission!.maxCreatedBoxes,
        options.speculativeAdmission!.resourceLimits,
      ])
      assertWithinPerBoxLimits(warmPoolBox.cpu, warmPoolBox.mem, warmPoolBox.disk, limits)
      reservedLimit = limit
    }
    const now = new Date()
    const updateData: Partial<Box> = {
      // POL-205: same default as the fresh-box path — see the comment there.
      inboundEnabled: createBoxDto.inboundEnabled ?? false,
      labels: createBoxDto.labels || {},
      organizationId: organization.id,
      createdAt: now,
      ...(speculative ? { creationAdmission: BoxCreationAdmission.ADMITTED, creationAdmissionUpdatedAt: now } : {}),
    }

    const lifecyclePolicy = this.resolveLifecyclePolicy({
      autoStop: createBoxDto.autoStop,
      autoDelete: createBoxDto.autoDelete,
      autoResume: createBoxDto.autoResume,
    })
    updateData.autoStop = lifecyclePolicy.autoStop
    updateData.autoDelete = lifecyclePolicy.autoDelete
    updateData.autoResume = lifecyclePolicy.autoResume

    if (createBoxDto.outboundEnabled !== undefined) {
      updateData.outboundEnabled = createBoxDto.outboundEnabled
    }

    if (createBoxDto.outboundAllowNet !== undefined) {
      updateData.outboundAllowNet = this.resolveOutboundAllowNet(createBoxDto.outboundAllowNet)
    }

    // Pool identity the claim's optimistic guard pins regardless of what the
    // (possibly re-read) row currently says: cleanup tombstones a pool Box in
    // place — pending=true, desiredState=destroyed, state left standing — so
    // pinning the re-read row's own values would happily claim a tombstone.
    const poolLifecycle = {
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      pending: false,
      ...(policyRunner && { runnerId: policyRunner.id }),
    }
    // Reserve as the last step before the claim, after every check that can
    // refuse the request: a refusal raised between the reservation and the
    // claim would pin a slot for the reservation grace window. No release
    // when the reservation itself fails: a limit rejection already restored
    // the count inside ACQUIRE, and a same-id conflict means another claim
    // owns the reservation — releasing it would break that claim.
    const quota = this.creationQuota
    const redisLimit = reservedLimit ?? (quota?.enabled ? maxCreatedBoxes : undefined)
    const pgLimit = redisLimit === undefined ? maxCreatedBoxes : undefined
    let reservation: string | undefined
    if (policyRunner && redisLimit !== undefined) {
      if (!quota) throw new BoxConflictError()
      reservation = await quota.reserveWarm(organization.id, warmPoolBox.id, redisLimit)
    } else if (reservedLimit !== undefined) {
      await quota?.reserveExisting(organization.id, warmPoolBox.id, reservedLimit)
    }
    let updatedBox: Box
    const claimData = policyRunner
      ? {
          ...updateData,
          inboundEnabled: false,
          outboundEnabled: warmPoolBox.outboundEnabled,
          outboundAllowNet: warmPoolBox.outboundAllowNet,
          creationAdmission: BoxCreationAdmission.PENDING,
          creationAdmissionUpdatedAt: now,
        }
      : updateData
    const pendingClaim = {
      organizationId: organization.id,
      runnerId: warmPoolBox.runnerId,
      creationAdmission: BoxCreationAdmission.PENDING,
      creationAdmissionUpdatedAt: now,
    }
    try {
      // Resolve the name at persist time. A caller-provided name updates in one
      // shot (reusing the pre-fetched entity). A generated default falls back to
      // "{name}-{boxId}" on collision and omits `entity` so each attempt re-reads
      // the row — reusing the mutated entity would corrupt the optimistic-update
      // guard.
      updatedBox = createBoxDto.name
        ? await this.boxRepository.update(warmPoolBox.id, {
            updateData: { ...claimData, name: createBoxDto.name },
            entity: warmPoolBox,
            maxCreatedBoxes: policyRunner ? pgLimit : maxCreatedBoxes,
            whereOrganizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
            whereLifecycle: poolLifecycle,
          })
        : await persistWithGeneratedBoxName(warmPoolBox.id, (name) =>
            this.boxRepository.update(warmPoolBox.id, {
              updateData: { ...claimData, name },
              maxCreatedBoxes: policyRunner ? pgLimit : maxCreatedBoxes,
              whereOrganizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
              whereLifecycle: poolLifecycle,
            }),
          )
      if (policyRunner) {
        const allow = updateData.outboundAllowNet ?? []
        const deny = this.resolveOutboundAllowNet(createBoxDto.outboundDenyNet ?? []) ?? []
        await setRunnerOutbound(policyRunner, warmPoolBox.id, { mode: 'enabled', allow_net: allow, deny_net: deny })
        if (reservation && quota) await quota.pinWarm(organization.id, warmPoolBox.id, reservation)
        updatedBox = await this.boxRepository.updateWhere(warmPoolBox.id, {
          whereCondition: { ...pendingClaim, ...poolLifecycle, inboundEnabled: false },
          warmAdmission: pgLimit === undefined ? undefined : { organizationId: organization.id, limit: pgLimit },
          updateData: {
            outboundEnabled: true,
            outboundAllowNet: allow.length ? allow : null,
            outboundDenyNet: storedDenies(allow, deny),
            inboundEnabled: updateData.inboundEnabled,
            creationAdmission: BoxCreationAdmission.ADMITTED,
            creationAdmissionUpdatedAt: new Date(),
          },
        })
        if (reservation && quota) await quota.trackCommitted(organization.id, warmPoolBox.id)
      }
    } catch (error) {
      if (policyRunner) {
        // A lost commit reply must never release a winner's quota or repeat its PUT.
        await this.boxRepository
          .updateWhere(warmPoolBox.id, {
            whereCondition: pendingClaim,
            updateData: {
              creationAdmission: BoxCreationAdmission.REJECTED,
              creationAdmissionUpdatedAt: new Date(),
              creationAdmissionReason: 'Warm policy could not be confirmed',
            },
          })
          .catch((rejection) => {
            if (!(rejection instanceof BoxConflictError)) {
              this.logger.warn(`Warm claim cleanup pending for Box ${warmPoolBox.id}`)
            }
          })
        if (reservation && quota && (await this.claimAdmissionCommitted(warmPoolBox.id, organization.id)) === false) {
          await quota.releaseWarm(organization.id, warmPoolBox.id, reservation)
        }
        throw error
      }
      if (reservedLimit !== undefined) {
        // The reservation in our quota hash is still exclusively ours: a
        // same-organization concurrent claim conflicts at reserveExisting before
        // any row claim, and a different organization's winner reserves in its
        // own hash — leaving the reservation behind would 429 real creates.
        //
        // A lost CAS proves the claim transaction rolled back, so its
        // reservation is released without a further check. Any other failure
        // does not prove a rollback: a connection lost after COMMIT was sent
        // leaves the outcome unknown, and releasing then would hand an already
        // admitted Box's slot to the next create (over-admitting by one until
        // reconciliation re-adds the Box). This error path therefore confirms
        // the admission first — one indexed SELECT — and releases only a
        // reservation whose admission provably never committed. When the
        // confirmation itself fails, the slot stays: a rolled-back claim's
        // stale reservation expires through the reservation grace, the same
        // window a keep already costs.
        if (error instanceof BoxConflictError) {
          await this.creationQuota?.releaseExisting(organization.id, warmPoolBox.id)
        } else {
          const committed = await this.claimAdmissionCommitted(warmPoolBox.id, organization.id)
          const outcome = error instanceof Error ? `${error.name}: ${error.message}` : String(error)
          if (committed === false) {
            this.logger.warn(
              `Releasing the quota reservation of warm-pool Box ${warmPoolBox.id} after a claim failure that left the admission uncommitted: ${outcome}`,
            )
            await this.creationQuota?.releaseExisting(organization.id, warmPoolBox.id)
          } else {
            this.logger.warn(
              `Keeping the quota reservation of warm-pool Box ${warmPoolBox.id} after a claim failure whose admission had ${
                committed === true ? 'already committed' : 'not been provably left uncommitted'
              }: ${outcome}`,
            )
          }
        }
      }
      throw error
    }
    // The claim committed: the repository hook converted the reservation, so
    // the deferred admission in the controller must not run for this box.
    if (speculative) options.speculativeAdmission!.persistedAdmission = BoxCreationAdmission.ADMITTED

    // Defensive invalidation of orgId cache since the box moved from unassigned to a real organization
    this.boxLookupCacheInvalidationService.invalidateOrgId({
      id: warmPoolBox.id,
      organizationId: organization.id,
      name: warmPoolBox.name,
      previousOrganizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
    })

    recordWarmPoolClaim(updatedBox, ctx)

    // Treat this as a newly started box
    this.eventEmitter.emit(
      BoxEvents.STATE_UPDATED,
      new BoxStateUpdatedEvent(updatedBox, BoxState.STARTED, BoxState.STARTED, {
        reason: 'warm_pool_claim',
        actorKind: ctx.actorKind,
      }),
    )
    if (updatedBox.state === BoxState.STARTED) onStarted?.()
    return this.toBoxDto(updatedBox, { lastActivityAt: updatedBox.updatedAt, preparingImage: false })
  }

  /** Error-path-only admission check for a claim whose acknowledgement was
   * lost: the committed row itself says whether the claim's ADMITTED write
   * landed. Null when the check fails — the caller then keeps the slot, the
   * conservative side of the trade, since a kept stale reservation expires
   * through the reservation grace while a released committed one
   * over-admits. */
  private async claimAdmissionCommitted(boxId: string, organizationId: string): Promise<boolean | null> {
    try {
      const box = await this.boxRepository.findOne({
        where: { id: boxId, organizationId, creationAdmission: BoxCreationAdmission.ADMITTED },
        select: { id: true },
      })
      return box !== null
    } catch (error) {
      this.logger.warn(
        `Failed to check the committed admission of warm-pool Box ${boxId} after its claim failure: ${
          error instanceof Error ? `${error.name}: ${error.message}` : String(error)
        }`,
      )
      return null
    }
  }

  /** Tenant-facing reads and mutations must never reach a Box that has not
   * cleared commercial admission; the data plane refuses the same rows. The
   * refusal precedes every effect, so a keyed request may retry it. */
  assertCommerciallyAdmitted(box: Pick<Box, 'creationAdmission'>): void {
    if (!isBoxCommerciallyAdmitted(box)) {
      throw noEffect(new ConflictException('Box is not commercially admitted'))
    }
  }

  /** Return at most pageSize + 1 visible matches after an immutable ID, before enrichment. */
  async findInventory(
    organizationId: string,
    query: { pageSize: number; status?: BoxPublicStatus; after?: string },
  ): Promise<Box[]> {
    // Enumerate the persisted enum domains through the same projection the response uses.
    // An empty match (paused/failed today) must never become TypeORM's unfiltered where: [].
    const where: FindOptionsWhere<Box>[] = []
    for (const state of Object.values(BoxState)) {
      for (const desiredState of Object.values(BoxDesiredState)) {
        if (state === BoxState.DESTROYED || (state === BoxState.ERROR && desiredState === BoxDesiredState.DESTROYED))
          continue
        if (query.status && publicBoxStatus(reportedBoxState({ state, desiredState })) !== query.status) continue
        where.push({
          organizationId,
          creationAdmission: BoxCreationAdmission.ADMITTED,
          state,
          desiredState,
          ...(query.after ? { id: MoreThan(query.after) } : {}),
        })
      }
    }
    if (!where.length) return []
    return this.boxRepository.find({ where, order: { id: 'ASC' }, take: query.pageSize + 1 })
  }

  async findAllDeprecated(
    organizationId: string,
    labels?: { [key: string]: string },
    includeErroredDestroyed?: boolean,
  ): Promise<Box[]> {
    const baseFindOptions: FindOptionsWhere<Box> = {
      organizationId,
      ...(labels ? { labels: JsonContains(labels) } : {}),
    }

    const where: FindOptionsWhere<Box>[] = [
      {
        ...baseFindOptions,
        state: Not(In([BoxState.DESTROYED, BoxState.ERROR])),
      },
      {
        ...baseFindOptions,
        state: BoxState.ERROR,
        ...(includeErroredDestroyed ? {} : { desiredState: Not(BoxDesiredState.DESTROYED) }),
      },
    ]

    return this.boxRepository.find({ where })
  }

  async findAll(
    organizationId: string,
    page = 1,
    limit = 10,
    filters?: {
      id?: string
      name?: string
      labels?: { [key: string]: string }
      includeErroredDestroyed?: boolean
      states?: BoxState[]
      regionIds?: string[]
      minCpu?: number
      maxCpu?: number
      minMemoryGiB?: number
      maxMemoryGiB?: number
      minDiskGiB?: number
      maxDiskGiB?: number
      lastEventAfter?: Date
      lastEventBefore?: Date
    },
    sort?: {
      field?: BoxSortField
      direction?: BoxSortDirection
    },
  ): Promise<PaginatedList<Box>> {
    const pageNum = Number(page)
    const limitNum = Number(limit)

    const {
      id,
      name,
      labels,
      includeErroredDestroyed,
      states,
      regionIds,
      minCpu,
      maxCpu,
      minMemoryGiB,
      maxMemoryGiB,
      minDiskGiB,
      maxDiskGiB,
      lastEventAfter,
      lastEventBefore,
    } = filters || {}

    const { field: sortField = DEFAULT_BOX_SORT_FIELD, direction: sortDirection = DEFAULT_BOX_SORT_DIRECTION } =
      sort || {}

    const baseFindOptions: FindOptionsWhere<Box> = {
      organizationId,
      // Tenant listings never expose Boxes that have not cleared commercial
      // admission; internal reads (waiters, compensation, runners) use their
      // own queries.
      creationAdmission: BoxCreationAdmission.ADMITTED,
      ...(labels ? { labels: JsonContains(labels) } : {}),
      ...(regionIds ? { region: In(regionIds) } : {}),
    }

    baseFindOptions.cpu = createRangeFilter(minCpu, maxCpu)
    if (minMemoryGiB !== undefined || maxMemoryGiB !== undefined) {
      baseFindOptions.memoryMib = Raw(
        (alias) => {
          const legacy = `${alias.slice(0, alias.lastIndexOf('.') + 1)}mem`
          const gib = `COALESCE(${alias}, ${legacy} * 1024) / 1024.0`
          return [
            minMemoryGiB !== undefined && `${gib} >= :minMemoryGiB`,
            maxMemoryGiB !== undefined && `${gib} <= :maxMemoryGiB`,
          ]
            .filter(Boolean)
            .join(' AND ')
        },
        { minMemoryGiB, maxMemoryGiB },
      )
    }
    baseFindOptions.disk = createRangeFilter(minDiskGiB, maxDiskGiB)
    baseFindOptions.updatedAt = createRangeFilter(lastEventAfter, lastEventBefore)

    const statesToInclude = (states || Object.values(BoxState)).filter((state) => state !== BoxState.DESTROYED)
    const errorStates = [BoxState.ERROR]

    const nonErrorStatesToInclude = statesToInclude.filter((state) => !errorStates.includes(state))
    const errorStatesToInclude = statesToInclude.filter((state) => errorStates.includes(state))

    const where: FindOptionsWhere<Box>[] = []
    const searchFindOptions = this.getBoxSearchFindOptions(baseFindOptions, id, name)

    if (nonErrorStatesToInclude.length > 0) {
      where.push(
        ...searchFindOptions.map((findOptions) => ({
          ...findOptions,
          state: In(nonErrorStatesToInclude),
        })),
      )
    }

    if (errorStatesToInclude.length > 0) {
      where.push(
        ...searchFindOptions.map((findOptions) => ({
          ...findOptions,
          state: In(errorStatesToInclude),
          ...(includeErroredDestroyed ? {} : { desiredState: Not(BoxDesiredState.DESTROYED) }),
        })),
      )
    }

    const [items, total] = await this.boxRepository.findAndCount({
      where,
      order: {
        [sortField]: {
          direction: sortDirection,
          nulls: 'LAST',
        },
        ...(sortField !== BoxSortField.CREATED_AT && { createdAt: 'DESC' }),
      },
      skip: (pageNum - 1) * limitNum,
      take: limitNum,
    })

    return {
      items,
      total,
      page: pageNum,
      totalPages: Math.ceil(total / limitNum),
    }
  }

  private getBoxSearchFindOptions(
    baseFindOptions: FindOptionsWhere<Box>,
    id?: string,
    name?: string,
  ): FindOptionsWhere<Box>[] {
    const nameFilter = name ? { name: ILike(`${name}%`) } : {}

    if (!id) {
      return [
        {
          ...baseFindOptions,
          ...nameFilter,
        },
      ]
    }

    const idFilter = ILike(`${id}%`)
    return [
      {
        ...baseFindOptions,
        ...nameFilter,
        id: idFilter,
      },
      {
        ...baseFindOptions,
        ...nameFilter,
        name: idFilter,
      },
    ]
  }

  private getExpectedDesiredStateForState(state: BoxState): BoxDesiredState | undefined {
    switch (state) {
      case BoxState.STARTED:
        return BoxDesiredState.STARTED
      case BoxState.STOPPED:
        return BoxDesiredState.STOPPED
      case BoxState.DESTROYED:
        return BoxDesiredState.DESTROYED
      default:
        return undefined
    }
  }

  private hasValidDesiredState(state: BoxState): boolean {
    return this.getExpectedDesiredStateForState(state) !== undefined
  }

  private getStartupJobTypeForState(state: BoxState): JobType | undefined {
    switch (state) {
      case BoxState.CREATING:
        return JobType.CREATE_BOX
      case BoxState.STARTING:
        return JobType.START_BOX
      default:
        return undefined
    }
  }

  /**
   * The box's own startup job, if it was claimed by its runner and has since
   * stopped making progress.
   *
   * "Stalled" is measured from when the runner claimed the job, because that
   * is what a lost completion callback looks like from here: claimed, never
   * closed. A job still within the window is assumed to be running normally,
   * and an unclaimed (PENDING) job has no runner to have lost anything.
   */
  private async findStalledStartupJob(box: Box): Promise<Job | null> {
    const startupJobType = this.getStartupJobTypeForState(box.state)
    if (!startupJobType || !box.runnerId) {
      return null
    }

    const stallSeconds = this.configService.getOrThrow('boxSync.startConfirmationStallSeconds')
    const claimedBefore = new Date(Date.now() - stallSeconds * 1000)

    return this.jobRepository.findOne({
      where: {
        runnerId: box.runnerId,
        resourceType: ResourceType.BOX,
        resourceId: box.id,
        type: startupJobType,
        status: JobStatus.IN_PROGRESS,
        startedAt: LessThan(claimedBefore),
      },
      order: { createdAt: 'DESC' },
    })
  }

  async findByRunnerId(runnerId: string, states?: BoxState[], skipReconcilingBoxes?: boolean): Promise<Box[]> {
    const where: FindOptionsWhere<Box> = { runnerId }
    if (states && states.length > 0) {
      // Only the skip filter needs a state to have a corresponding desired
      // state — it is defined as "state already matches desired state". Asking
      // for a transitional state is a legitimate query on its own (a runner
      // reconciling a startup whose job completion was lost does exactly
      // that), so the requirement belongs to the filter, not to the parameter.
      if (skipReconcilingBoxes) {
        states.forEach((state) => {
          if (!this.hasValidDesiredState(state)) {
            throw new BadRequestError(`State ${state} does not have a corresponding desired state`)
          }
        })
      }
      where.state = In(states)
    }

    let boxes = await this.boxRepository.find({ where })

    if (skipReconcilingBoxes) {
      boxes = boxes.filter((box) => {
        const expectedDesiredState = this.getExpectedDesiredStateForState(box.state)
        return expectedDesiredState !== undefined && expectedDesiredState === box.desiredState
      })
    }

    return boxes
  }

  // POST exec needs only this admission projection. Callers that need the
  // complete entity must keep using findOneByIdOrName instead.
  @WithInstrumentation('box.exec_snapshot_lookup')
  async findStartedExecAdmissionById(boxId: string, organizationId: string): Promise<Box | null> {
    if (!boxExecSnapshotConfig().readEnabled) {
      otelTrace.getActiveSpan()?.setAttribute('cache.result', 'bypass')
      return null
    }
    const snapshot = await this.boxLookupCacheInvalidationService.getStartedExecSnapshot(boxId, organizationId)
    otelTrace.getActiveSpan()?.setAttribute('cache.result', snapshot ? 'hit' : 'miss')
    if (!snapshot) return null
    return this.boxRepository.manager.create(Box, { ...snapshot, updatedAt: new Date(snapshot.updatedAt) })
  }

  // Only the create request knows this pending identity. Public reads must still
  // enforce admission and must never fall back to a name for a missing attempt.
  async findCreatingBox(id: string, organizationId: string): Promise<Box> {
    if (!id || !organizationId) throw new NotFoundException('Missing startup identity')
    const box = await withPgOperation({ name: 'box.creating_lookup_pg_query' }, () =>
      this.boxRepository.findOne({
        where: { id, organizationId, state: Not(BoxState.DESTROYED) },
        cache: false,
      }),
    )
    if (!box) throw new NotFoundException(`Box ${id} not found`)
    await this.assertDeletionNotFailed(box)
    return box
  }

  @WithInstrumentation('box.lookup')
  async findOneByIdOrName(
    boxIdOrName: string,
    organizationId?: string,
    returnDestroyed?: boolean,
    lockTimeoutMs?: number,
    useCache = true,
    lookup: 'id' | 'id-or-name' = 'id-or-name',
    caller?: FlightWaitOwner,
  ): Promise<Box> {
    // A locked lookup runs with cache:false and carries its own lock budget;
    // coalescing it would hand one read/lock window to every waiter that
    // arrived while it was in flight, so only identical cacheable reads share
    // a lane.
    const cacheable = useCache && lockTimeoutMs === undefined
    const load = () =>
      this.loadOneByIdOrName(boxIdOrName, organizationId, returnDestroyed, lockTimeoutMs, cacheable, lookup)
    if (!cacheable) {
      otelTrace.getActiveSpan()?.setAttributes({ 'cache.result': 'bypass', 'singleflight.shared': false })
      return load()
    }

    const key = JSON.stringify([boxIdOrName, organizationId, returnDestroyed, lookup])
    const singleflight = (this.boxLookupSingleflight ??= new Singleflight())
    const box = await singleflight.run(key, load, 'box.lookup_sf_wait', otelTrace.getActiveSpan(), caller)
    return copyEntity(box)
  }

  private async loadOneByIdOrName(
    boxIdOrName: string,
    organizationId: string | undefined,
    returnDestroyed: boolean | undefined,
    lockTimeoutMs: number | undefined,
    useCache: boolean,
    lookup: 'id' | 'id-or-name',
  ): Promise<Box> {
    const stateFilter = returnDestroyed ? {} : { state: Not(BoxState.DESTROYED) }
    const organizationFilter = organizationId ? { organizationId } : {}

    let box = await this.boxRepository.findOne({
      lockTimeoutMs,
      where: {
        id: boxIdOrName,
        ...organizationFilter,
        ...stateFilter,
      },
      cache: useCache
        ? {
            id: boxLookupCacheKeyById({ organizationId, returnDestroyed, id: boxIdOrName }),
            milliseconds: BOX_LOOKUP_CACHE_TTL_MS,
          }
        : undefined,
    })

    if (!box && lookup === 'id-or-name') {
      box = await this.boxRepository.findOne({
        lockTimeoutMs,
        where: {
          name: boxIdOrName,
          ...organizationFilter,
          ...stateFilter,
        },
        cache: useCache
          ? {
              id: boxLookupCacheKeyByName({ organizationId, returnDestroyed, boxName: boxIdOrName }),
              milliseconds: BOX_LOOKUP_CACHE_TTL_MS,
            }
          : undefined,
      })
    }

    if (!box) {
      throw new NotFoundException(`Box with ID or name ${boxIdOrName} not found`)
    }
    if (organizationId) this.assertCommerciallyAdmitted(box)
    if (!returnDestroyed) await this.assertDeletionNotFailed(box)

    return box
  }

  async findOne(boxId: string, returnDestroyed?: boolean): Promise<Box> {
    const box = await this.boxRepository.findOne({
      where: {
        id: boxId,
        ...(returnDestroyed ? {} : { state: Not(BoxState.DESTROYED) }),
      },
    })

    if (!box) {
      throw new NotFoundException(`Box with ID ${boxId} not found`)
    }
    if (!returnDestroyed) await this.assertDeletionNotFailed(box)

    return box
  }

  async getOrganizationId(boxIdOrName: string, organizationId?: string): Promise<string> {
    const organizationFilter = organizationId ? { organizationId: organizationId } : {}

    let box = await this.boxRepository.findOne({
      where: {
        id: boxIdOrName,
        ...organizationFilter,
      },
      select: ['organizationId'],
      cache: {
        id: boxOrgIdCacheKeyById({ organizationId, id: boxIdOrName }),
        milliseconds: BOX_ORG_ID_CACHE_TTL_MS,
      },
    })

    if (!box && organizationId) {
      box = await this.boxRepository.findOne({
        where: {
          name: boxIdOrName,
          organizationId: organizationId,
        },
        select: ['organizationId'],
        cache: {
          id: boxOrgIdCacheKeyByName({ organizationId, boxName: boxIdOrName }),
          milliseconds: BOX_ORG_ID_CACHE_TTL_MS,
        },
      })
    }

    if (!box || !box.organizationId) {
      throw new NotFoundException(`Box with ID or name ${boxIdOrName} not found`)
    }

    return box.organizationId
  }

  async getRunnerId(boxIdOrName: string): Promise<string | null> {
    const box = await this.boxRepository.findOne({
      where: [{ id: boxIdOrName }, { name: boxIdOrName }],
      select: ['runnerId'],
      loadEagerRelations: false,
    })

    if (!box) {
      throw new NotFoundException(`Box with ID or name ${boxIdOrName} not found`)
    }

    return box.runnerId || null
  }

  async getRegionId(boxIdOrName: string): Promise<string> {
    const box = await this.boxRepository.findOne({
      where: [{ id: boxIdOrName }, { name: boxIdOrName }],
      select: ['region'],
      loadEagerRelations: false,
    })

    if (!box) {
      throw new NotFoundException(`Box with ID or name ${boxIdOrName} not found`)
    }

    return box.region
  }

  async getNetworkTunnelUrl(boxIdOrName: string, organizationId: string, port: number): Promise<string> {
    if (port < 1 || port > 65535) {
      throw new BadRequestError('Invalid port')
    }

    const proxyDomain = this.configService.getOrThrow('proxy.domain')
    const proxyProtocol = this.configService.getOrThrow('proxy.protocol')
    const box = await this.findOneByIdOrName(boxIdOrName, organizationId)
    const endpointId = encodeDirectPreviewBoxId(box.id)

    let url = `${proxyProtocol}://${port}-${endpointId}.${proxyDomain}`
    const region = await this.regionService.findOne(box.region, true)
    if (region?.proxyUrl) {
      url = region.proxyUrl.replace(/(https?:\/)(\/)/, `$1/${port}-${endpointId}.`)
    }
    return url
  }

  private async lifecycleBox(
    id: string,
    organizationId: string | undefined,
    lookup: 'id' | 'id-or-name',
    lockTimeoutMs?: number,
  ) {
    if (lookup === 'id-or-name') return this.findOneByIdOrName(id, organizationId, undefined, lockTimeoutMs)
    const box = await this.findOne(id, true)
    if (!organizationId || box.organizationId !== organizationId || box.state === BoxState.DESTROYED) {
      throw new NotFoundException(`Box with ID ${id} not found`)
    }
    return box
  }

  async destroy(
    boxIdOrName: string,
    organizationId: string | undefined,
    ctx: Context,
    lookup: 'id' | 'id-or-name' = 'id-or-name',
    poolRunnerId?: string,
  ): Promise<Box> {
    const selected = await this.lifecycleBox(boxIdOrName, organizationId, lookup)
    const { box, checkpointState } = await this.boxRepository.findWithCheckpointState(
      selected.id,
      selected.organizationId,
    )
    if (
      poolRunnerId &&
      (box.runnerId !== poolRunnerId ||
        box.organizationId !== BOX_WARM_POOL_UNASSIGNED_ORGANIZATION ||
        box.desiredState === BoxDesiredState.DESTROYED ||
        checkpointState?.activeJobId)
    )
      throw new BoxConflictError()
    const waitingFilestoreRestart =
      box.state === BoxState.STOPPED &&
      box.desiredState === BoxDesiredState.STARTED &&
      box.volumes?.some((volume) => volume.filestore)
    if (box.pending && !checkpointState?.activeJobId && !waitingFilestoreRestart) {
      await this.assertDeletionNotFailed(box)
      throw new ConflictException('Box state change in progress')
    }

    const updatedBox = checkpointState?.activeJobId
      ? await this.boxRepository.deleteCheckpointTarget(box, checkpointState, ctx.actorKind)
      : poolRunnerId
        ? await this.boxRepository.requestDestroy(box, poolRunnerId)
        : await this.boxRepository.requestDestroy(box)

    recordBoxRequested('box.delete', updatedBox, ctx)

    const committedCheckpointState = checkpointState?.activeJobId
      ? { ...checkpointState, activeJobId: null, sequence: checkpointState.sequence + 1 }
      : checkpointState
    this.eventEmitter.emit(
      BoxEvents.DESTROYED,
      new BoxDestroyedEvent(
        updatedBox,
        { checkpointState: committedCheckpointState },
        new BoxStateRequest(updatedBox, ctx),
      ),
    )
    return updatedBox
  }

  async start(
    boxIdOrName: string,
    organization: Organization,
    ctx: Context,
    options?: { idOnly?: boolean; checkBillingAdmission?: () => void },
  ): Promise<Box> {
    const box = options?.idOnly
      ? await this.lifecycleBox(boxIdOrName, organization.id, 'id')
      : await this.findOneByIdOrName(boxIdOrName, organization.id)
    if (box.organizationId !== organization.id) throw new NotFoundException('Box not found')
    if (options?.idOnly) await this.assertDeletionNotFailed(box)
    this.assertCommerciallyAdmitted(box)

    const region = await this.regionService.findOne(box.region)
    if (!region) {
      this.logger.error(`Region ${box.region} for Box ${box.id} not found`)
      throw new InternalServerErrorException('Box region not found')
    }

    if (box.state === BoxState.STARTED && box.desiredState === BoxDesiredState.STARTED) {
      return box
    }

    if (box.state === BoxState.ERROR) {
      this.organizationService.assertOrganizationIsNotSuspended(organization)
      if (options?.checkBillingAdmission) options.checkBillingAdmission()
      else billingAdmission.assertAllowed(box.organizationId)

      const { box: resultBox, started } = await this.startFromError(box)
      if (!started) return resultBox

      recordBoxRequested('box.start', resultBox, ctx)
      this.eventEmitter.emit(BoxEvents.STARTED, new BoxStartedEvent(resultBox, new BoxStateRequest(resultBox, ctx)))
      return resultBox
    }

    this.assertBoxNotErrored(box)

    if (String(box.state) !== String(box.desiredState)) {
      this.assertLifecycleStatesValid(box)
      throw new ConflictException('State change in progress')
    }

    if (box.state !== BoxState.STOPPED) {
      this.assertLifecycleStatesValid(box)
      throw new ConflictException('Box is not in valid state')
    }

    if (box.pending) {
      throw new ConflictException('Box state change in progress')
    }

    this.organizationService.assertOrganizationIsNotSuspended(organization)

    const updateData: Partial<Box> = {
      pending: true,
      desiredState: BoxDesiredState.STARTED,
      authToken: nanoid(32).toLocaleLowerCase(),
    }

    if (options?.checkBillingAdmission) options.checkBillingAdmission()
    else billingAdmission.assertAllowed(box.organizationId)
    const updatedBox = await this.boxRepository.updateWhere(box.id, {
      updateData,
      whereCondition: { pending: false, state: box.state },
    })

    recordBoxRequested('box.start', updatedBox, ctx)

    this.eventEmitter.emit(BoxEvents.STARTED, new BoxStartedEvent(updatedBox, new BoxStateRequest(updatedBox, ctx)))

    return updatedBox
  }

  /**
   * Submit or join a proxy-triggered Start intent.
   *
   * Only a stable STOPPED box performs the conditional update. Transitional
   * states are returned unchanged so the caller can wait and retry. Unexpected
   * database errors propagate; AutoResume must never proxy before readiness.
   */
  @WithInstrumentation('box.proxy_start')
  async ensureStartedForProxy(
    boxIdOrName: string,
    organization: Organization,
    admit?: ProxyAdmission,
    activeReplacement = false,
  ): Promise<Box> {
    this.organizationService.assertOrganizationIsNotSuspended(organization)
    let box = await this.findOneByIdOrName(boxIdOrName, organization.id, undefined, undefined, false)

    // Check the freshly read state inside the caller's lifecycle lock.
    admit?.(box, boxIdOrName)

    if (box.state === BoxState.ERROR) {
      if (!activeReplacement) billingAdmission.assertAllowed(box.organizationId)
      const { box: fresh, checkpointState } = await this.boxRepository.findWithCheckpointState(box.id, organization.id)
      box = fresh.state === BoxState.ERROR ? await this.prepareErrorStartRetry(fresh, checkpointState) : fresh
    }

    if (box.state !== BoxState.STOPPED || box.desiredState !== BoxDesiredState.STOPPED || box.pending) {
      return box
    }

    if (!activeReplacement) billingAdmission.assertAllowed(box.organizationId)
    const updated = await this.boxRepository.conditionalStartForProxy(box.id, organization.id)
    if (!updated) {
      return this.findOneByIdOrName(box.id, organization.id, undefined, undefined, false)
    }

    const ctx = Context.platform(PlatformReason.AUTO_RESUME)
    recordBoxRequested('box.start', updated, ctx)

    this.eventEmitter.emit(BoxEvents.STARTED, new BoxStartedEvent(updated, new BoxStateRequest(updated, ctx)))
    this.eventEmitter.emit(
      BoxEvents.DESIRED_STATE_UPDATED,
      new BoxDesiredStateUpdatedEvent(updated, BoxDesiredState.STOPPED, BoxDesiredState.STARTED),
    )
    return updated
  }

  async stop(
    boxIdOrName: string,
    organizationId: string | undefined,
    ctx: Context,
    force?: boolean,
    lookup: 'id' | 'id-or-name' = 'id-or-name',
  ): Promise<Box> {
    const box = await this.lifecycleBox(boxIdOrName, organizationId, lookup, ctx.lockTimeoutMs)

    this.assertCommerciallyAdmitted(box)
    await this.assertDeletionNotFailed(box)
    if (box.state === BoxState.ERROR) {
      // A stop never repairs a failed Box: STOPPED would restart disk billing
      // for a Box nobody can use. A failed stop keeps its readiness answer
      // because the Runner's outcome is still unconfirmed; anything else
      // failed on the way to another state and is a plain conflict.
      if (box.desiredState !== BoxDesiredState.STOPPED) {
        throw noEffect(new ConflictException(`Box ${box.id} failed before it could be stopped`))
      }
      this.assertBoxNotErrored(box)
    }

    this.assertLifecycleStatesValid(box)
    // A stop that already took effect is answered as the same request again:
    // no second job, event or billing period.
    if (box.state === BoxState.STOPPED && box.desiredState === BoxDesiredState.STOPPED) {
      this.logger.log(`Stop of box ${box.id} from state ${box.state}: no job dispatched (already stopped)`)
      return box
    }

    // Each refusal below is proven to precede every write and every event, so
    // the same Idempotency-Key may be retried once the Box has moved on.
    if (String(box.state) !== String(box.desiredState)) {
      throw noEffect(new ConflictException('State change in progress'))
    }

    if (box.state !== BoxState.STARTED) {
      throw noEffect(new ConflictException('Box is not started'))
    }

    if (box.pending) {
      throw noEffect(new ConflictException('Box state change in progress'))
    }

    const updateData: Partial<Box> = {
      pending: true,
      desiredState: BoxDesiredState.STOPPED,
    }

    const updatedBox = await this.boxRepository.updateWhere(box.id, {
      updateData,
      whereCondition: { pending: false, state: box.state, organizationId: box.organizationId },
      lockTimeoutMs: ctx.lockTimeoutMs,
    })

    recordBoxRequested('box.stop', updatedBox, ctx)

    this.eventEmitter.emit(
      BoxEvents.STOPPED,
      new BoxStoppedEvent(updatedBox, force, new BoxStateRequest(updatedBox, ctx)),
    )
    this.logger.log(`Stop requested for box ${box.id} from state ${box.state}/${box.desiredState}`)

    return updatedBox
  }

  async recover(boxIdOrName: string, organization: Organization, ctx: Context): Promise<Box> {
    const box = await this.findOneByIdOrName(boxIdOrName, organization.id)
    // The order is deliberate: recover() checks billing before commercial
    // admission, the inverse of the admission-first order the
    // controller/checkpoint/ws-attach sites use — not a missing check.
    billingAdmission.assertAllowed(box.organizationId)
    this.assertCommerciallyAdmitted(box)

    if (box.state !== BoxState.ERROR) {
      throw new BadRequestError('Box must be in error state to recover')
    }
    // Recovery starts the Box on its Runner first. Nobody can join while the Box is in error.
    await requireMayRun(this.boxRepository.manager, box)

    if (box.pending) {
      throw new BoxError('Box state change in progress')
    }

    // Validate runner exists
    if (!box.runnerId) {
      throw new NotFoundException(`Box with ID ${box.id} does not have a runner`)
    }
    const runner = await this.runnerService.findOneOrFail(box.runnerId)

    if (runner.apiVersion === '2') {
      // TODO: we need "recovering" state that can be set after calling recover
      // Once in recovering, we abort further processing and let the manager/job handler take care of it
      throw new ForbiddenException('Recovering boxes with runner API version 2 is not supported')
    }

    const runnerAdapter = await this.runnerAdapterFactory.create(runner)

    // The live probe decides: a stored capability row lags a runner upgrade,
    // so rejecting recovery on the stored row alone would strand the box
    // until the next heartbeat. Unsupported stays forbidden; a probe that
    // cannot run keeps recovery retryable.
    if (requiresVolumeMountOptions(box.volumes)) {
      const probe = await probeVolumeMountOptions(
        runnerAdapter,
        this.configService.getOrThrow('runnerHealthTimeout') * 1000,
      )
      if (probe.status === 'unsupported') {
        this.logger.warn(`Runner ${runner.id} cannot recover box ${box.id}: missing ${VOLUME_MOUNT_OPTIONS_CAPABILITY}`)
        throw new ForbiddenException(VOLUME_MOUNT_OPTIONS_UNSUPPORTED_MESSAGE)
      }
      if (probe.status === 'unavailable') {
        this.logger.warn(
          `Runner ${runner.id} mount-options probe failed; recovery remains retryable: ${probe.error.message}`,
        )
        throw new ServiceUnavailableException('VOLUME_MOUNT_OPTIONS_PROBE_UNAVAILABLE')
      }
    }

    try {
      await runnerAdapter.recoverBox(box)
    } catch (error) {
      if (error instanceof Error && error.message.includes('storage cannot be further expanded')) {
        const errorMsg = `Box storage cannot be further expanded. Maximum expansion of ${(box.disk * 0.1).toFixed(2)}GB (10% of original ${box.disk.toFixed(2)}GB) has been reached. Please contact support for further assistance.`
        throw new ForbiddenException(errorMsg)
      }
      throw error
    }

    const updateData: Partial<Box> = {
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STOPPED,
      errorReason: null,
      failureCode: null,
      recoverable: false,
    }

    await this.boxRepository.updateWhere(box.id, {
      updateData,
      whereCondition: { state: BoxState.ERROR },
      cause: { actorKind: ctx.actorKind, reason: ctx.reason },
    })

    // Now that box is in STOPPED state, use the normal start flow
    // This handles state validation and event emission.
    try {
      return await this.start(box.id, organization, ctx)
    } catch (error) {
      await this.stopRefusedRecovery(box, runnerAdapter)
      throw error
    }
  }

  /** The Runner has the recovered Box running already, so a refused start would leave it running as a stopped one. */
  private async stopRefusedRecovery({ id, organizationId }: Box, runnerAdapter: RunnerAdapter): Promise<void> {
    try {
      const { desiredState } = await this.findOneByIdOrName(id, organizationId)
      if (desiredState === BoxDesiredState.STOPPED) await runnerAdapter.stopBox(id)
    } catch (error) {
      this.logger.warn(`Recovered box ${id} may still run on its runner: ${error.message}`)
    }
  }

  async updateInboundEnabled(boxIdOrName: string, inboundEnabled: boolean, organizationId?: string): Promise<Box> {
    const box = await this.findOneByIdOrName(boxIdOrName, organizationId)
    this.assertCommerciallyAdmitted(box)

    const updateData: Partial<Box> = {
      inboundEnabled,
    }

    return await this.boxRepository.update(box.id, {
      updateData,
      entity: box,
    })
  }

  isTerminalAgent(boxId: string): Promise<boolean> {
    return isTerminalAgent(this.boxRepository.manager, boxId)
  }

  async updateLastActivityAt(
    boxId: string,
    lastActivityAt: Date,
    previewOpen = false,
    source: 'request' | 'heartbeat' = 'request',
  ): Promise<void> {
    if (source === 'heartbeat')
      return this.boxActivityService.updateLastActivityAt(boxId, lastActivityAt, undefined, source)
    if (!previewOpen) return this.boxActivityService.updateLastActivityAt(boxId, lastActivityAt)
    return this.observePreviewOpen(boxId, lastActivityAt)
  }

  private async observePreviewOpen(boxId: string, lastActivityAt: Date): Promise<void> {
    const attributes = { component: BoxService.name, method: 'observePreviewOpen' }
    const timed = startTimedOperation('box.activity_update', attributes, attributes)
    const controller = new AbortController()
    const { signal } = controller
    let operation = 'update_activity'
    let timeout: ReturnType<typeof setTimeout>
    const observe = async () => {
      await this.boxActivityService.updateLastActivityAt(boxId, lastActivityAt, signal)
      signal.throwIfAborted()
      operation = 'deduplicate'
      const first = await this.redis.set(`box:preview-open:${boxId}`, '1', 'EX', 60, 'NX')
      signal.throwIfAborted()
      if (first !== 'OK') return
      operation = 'load_box'
      const box = await this.findOne(boxId)
      signal.throwIfAborted()
      operation = 'record_event'
      recordBusinessEvent({
        name: 'box.open',
        outcome: 'success',
        correlationId: box.id,
        organizationId: box.organizationId,
      })
    }
    try {
      await otelContext.with(timed.ctx, () =>
        Promise.race([
          observe(),
          new Promise<never>((_, reject) => {
            timeout = setTimeout(() => {
              const error = new Error('Preview activity deadline exceeded')
              controller.abort(error)
              reject(error)
            }, PREVIEW_ACTIVITY_TIMEOUT_MS)
          }),
        ]),
      )
      timed.finish()
    } catch (error) {
      // Preserve activity-buffer failures; only preview observation/timeouts fail closed.
      if (operation === 'update_activity' && !signal.aborted) {
        timed.finish('error', error)
        throw error
      }
      timed.finish(signal.aborted ? 'timeout' : 'error', error)
      this.logger.warn('Preview activity observation could not be recorded', {
        boxId,
        operation,
        errorType: signal.aborted ? 'timeout' : mutationFailureType(error),
      })
    } finally {
      clearTimeout(timeout)
    }
  }

  /**
   * Last activity is metadata about the box rather than part of it, so the read
   * degrades to absent instead of failing the conversion: create() has already
   * persisted the box by the time it converts, and a rejection there would read
   * to the client as a failed creation and invite a duplicate on retry. The
   * auto-lifecycle paths keep reading it directly, where the distinction
   * between "unknown" and "idle" decides whether a box is stopped.
   * Pass null to preserve a missing activity timestamp from a snapshot.
   * An undefined timestamp triggers a fresh activity read.
   */
  async toBoxDto(box: Box, options: Pick<BoxDtoReads, 'lastActivityAt' | 'preparingImage'> = {}): Promise<BoxDto> {
    const reads = await this.resolveDtoMetadata(box, options.lastActivityAt, options.preparingImage)
    return BoxDto.fromBox(box, reads)
  }

  /**
   * The out-of-entity values every single-box conversion needs, read together.
   * The preparation read is here rather than in {@link toBoxDto} alone because
   * a caller polling a creating box reads it through
   * {@link toBoxDtoWithExitCode}, and that is the caller progress is for.
   */
  private async resolveDtoMetadata(box: Box, activityAt?: Date | null, preparingImage?: boolean): Promise<BoxDtoReads> {
    const [lastActivityAt, preparing] = await Promise.all([
      activityAt === undefined
        ? this.boxActivityService.getLastActivityAt(box.id).catch((err) => {
            this.logger.warn(`Failed to read last activity for box ${box.id}: ${err}`)
            return null
          })
        : Promise.resolve(activityAt),
      preparingImage === undefined
        ? this.imagePreparationService.preparingImage([box]).catch((err) => {
            this.logger.warn(`Failed to read image preparation for box ${box.id}: ${err}`)
            return new Set<string>()
          })
        : Promise.resolve(new Set<string>()),
    ])
    return { lastActivityAt, preparingImage: preparingImage ?? preparing.has(box.id) }
  }

  /**
   * A box as a tenant asked to read it, with the main command's exit code.
   *
   * Separate from {@link toBoxDto} because the code comes from the box's
   * runner, and that is a cross-service call. `toBoxDto` is on the event path:
   * every `BoxEvents.STATE_UPDATED` converts through it
   * (`NotificationService`), as does every resolution in
   * `BoxStateWaiterService`. A box reaching STOPPED is exactly what fires
   * those, so reading there would put a runner round trip in front of every
   * stop notification — and make each one wait out the timeout precisely when
   * the runner is the thing that went wrong.
   *
   * Only the two endpoints that answer a tenant's read use this.
   */
  async toBoxDtoWithExitCode(box: Box): Promise<BoxDto> {
    const [reads, exitCode] = await Promise.all([
      this.resolveDtoMetadata(box),
      this.boxExitCodeService.getExitCode(box),
    ])
    return BoxDto.fromBox(box, { ...reads, exitCode })
  }

  /**
   * Degrades a failed activity read to absent, as {@link toBoxDto} does.
   *
   * Exit codes are deliberately left out here. Reading one means asking the
   * runner that owns the box, so a list would fan out to one call per box; the
   * field is optional in the spec, so omitting it on a list is conformant. A
   * client that needs it reads the box itself.
   */
  async toBoxDtos(boxes: Box[]): Promise<BoxDto[]> {
    const [activityMap, preparing] = await Promise.all([
      this.boxActivityService.getLastActivityAtMany(boxes.map((s) => s.id)).catch((err) => {
        this.logger.warn(`Failed to read last activity for ${boxes.length} boxes: ${err}`)
        return new Map<string, Date>()
      }),
      this.imagePreparationService.preparingImage(boxes).catch((err) => {
        this.logger.warn(`Failed to read image preparation for ${boxes.length} boxes: ${err}`)
        return new Set<string>()
      }),
    ])
    return boxes.map((s) => {
      return BoxDto.fromBox(s, { lastActivityAt: activityMap.get(s.id), preparingImage: preparing.has(s.id) })
    })
  }

  private async getValidatedOrDefaultRegion(organization: Organization, regionIdOrName?: string): Promise<Region> {
    regionIdOrName = regionIdOrName?.trim()

    if (!regionIdOrName) {
      const defaultRegionId = organization.defaultRegionId || this.configService.getOrThrow('defaultRegion.id')
      const region = await this.regionService.findOne(defaultRegionId)
      if (!region) {
        this.logger.error(`Default Region ${defaultRegionId} for organization ${organization.id} not found`)
        throw new InternalServerErrorException('Default region not found')
      }
      return region
    }

    const region =
      (await this.regionService.findOneByName(regionIdOrName, organization.id)) ??
      (await this.regionService.findOneByName(regionIdOrName, null)) ??
      (await this.regionService.findOne(regionIdOrName))

    if (!region) {
      throw new NotFoundException('Region not found')
    }

    return region
  }

  private getValidatedOrDefaultClass(boxClass: BoxClass): BoxClass {
    if (!boxClass) {
      return BoxClass.SMALL
    }

    if (Object.values(BoxClass).includes(boxClass)) {
      return boxClass
    } else {
      throw new BadRequestError('Invalid class')
    }
  }

  @Cron(CronExpression.EVERY_SECOND, { name: 'cleanup-destroyed-boxes' })
  @LogExecution('cleanup-destroyed-boxes')
  @WithInstrumentation()
  async cleanupDestroyedBoxes() {
    const twentyFourHoursAgo = new Date()
    twentyFourHoursAgo.setHours(twentyFourHoursAgo.getHours() - 24)

    const retained = chargedNativeTombstone(this.configService.get('ci.githubClientId'))
    const destroyedBoxs = await this.boxRepository
      .createQueryBuilder()
      .delete()
      .where({ state: BoxState.DESTROYED, updatedAt: LessThan(twentyFourHoursAgo) })
      .andWhere(`NOT ${retained.sql}`, retained.parameters)
      .andWhere(`NOT EXISTS (SELECT FROM box_migration m WHERE m."boxId" = "box"."id" AND m.state <> 'completed')`)
      .execute()

    if (destroyedBoxs.affected > 0) {
      this.logger.debug(`Cleaned up ${destroyedBoxs.affected} destroyed boxes`)
    }
  }

  @Cron(CronExpression.EVERY_SECOND, { name: 'cleanup-stale-error-boxes' })
  @LogExecution('cleanup-stale-error-boxes')
  @WithInstrumentation()
  async cleanupStaleErrorBoxes() {
    const sevenDaysAgo = new Date()
    sevenDaysAgo.setDate(sevenDaysAgo.getDate() - 7)

    const target = pendingDeletionTarget(this.configService.get('ci.githubClientId'))
    const result = await this.boxRepository
      .createQueryBuilder()
      .delete()
      .where({ state: BoxState.ERROR, desiredState: BoxDesiredState.DESTROYED, updatedAt: LessThan(sevenDaysAgo) })
      .andWhere(`NOT ${target.sql}`, target.parameters)
      .andWhere(`NOT EXISTS (SELECT FROM box_migration m WHERE m."boxId" = "box"."id" AND m.state <> 'completed')`)
      .execute()

    if (result.affected > 0) {
      this.logger.debug(`Cleaned up ${result.affected} stale error boxes`)
    }
  }

  async updateNetworkSettings(
    boxIdOrName: string,
    outboundEnabled?: boolean,
    outboundAllowNet?: string[],
    organizationId?: string,
  ): Promise<Box> {
    const box = await this.findOneByIdOrName(boxIdOrName, organizationId)

    const updateData: Partial<Box> = {}

    if (outboundEnabled !== undefined) {
      updateData.outboundEnabled = outboundEnabled
    }

    if (outboundAllowNet !== undefined) {
      updateData.outboundAllowNet = this.resolveOutboundAllowNet(outboundAllowNet)
    }

    const updatedBox = await this.boxRepository.update(box.id, { updateData, entity: box })

    // Update network settings on the runner
    if (box.runnerId) {
      const runner = await this.runnerService.findOne(box.runnerId)
      if (runner) {
        const runnerAdapter = await this.runnerAdapterFactory.create(runner)
        await runnerAdapter.updateNetworkSettings(box.id, updateData.outboundEnabled, updateData.outboundAllowNet)
      }
    }

    return updatedBox
  }

  async setOutboundNetwork(
    boxIdOrName: string,
    change: RouteChange,
    organizationId: string,
    caller?: ProxyCaller,
  ): Promise<Box> {
    const resolved = 'proxy' in change ? change : this.resolveOutboundPolicy(change)
    if (!('proxy' in resolved)) assertOutboundFits(resolved)
    const box = await this.findOneByIdOrName(boxIdOrName, organizationId)
    this.assertCommerciallyAdmitted(box)
    if (!('proxy' in resolved) && !('udp' in change)) {
      try {
        return await this.boxRepository.replaceOutbound(box.id, organizationId, resolved, async (locked, next) => {
          const runner = await this.runnerService.findOne(locked.runnerId)
          if (!runner) throw new ConflictException('Box runner is unavailable')
          if (
            (requiresExtendedOutbound(locked) ||
              next.deny_net !== undefined ||
              next.allow_net.length > 10 ||
              next.allow_net.some((rule) => rule.includes(':'))) &&
            !supportsExtendedOutbound(runner)
          ) {
            throw new ConflictException('Extended outbound policy requires a capable v2 runner')
          }
          const fields = { outboundAllowNet: next.allow_net, outboundDenyNet: next.deny_net }
          if (
            next.mode !== 'disabled' &&
            (needsIPv6(fields) || (locked.outboundEnabled !== false && needsIPv6(locked))) &&
            !runner.capabilities?.includes(DUAL_STACK)
          ) {
            throw new ConflictException('Native IPv6 requires a dual-stack v2 runner')
          }
          await setRunnerOutbound(runner, locked.id, next)
        })
      } catch (error) {
        if (!(error instanceof ProxyCoordinationRequired)) throw error
      }
    }
    if (!this.proxyBoots || !box.runnerId) throw new ServiceUnavailableException('Proxy control unavailable')
    const runner = await this.runnerService.findOneUncachedOrFail(box.runnerId)
    const proof = await inspectRoute(runner, box.id)
    const update = 'proxy' in resolved ? resolved : { rules: resolved, udp: 'udp' in change ? change.udp : undefined }
    const ticket = await this.proxyBoots.reserveUpdate(
      { boxId: box.id, organizationId, runnerId: runner.id, caller },
      update,
      proof,
    )
    void this.jobService.notifyRunner(ticket.runnerId, ticket.attempt)
    return this.proxyBoots.waitForUpdate(ticket, runner, 'proxy' in resolved && resolved.proxy === null)
  }

  private resolveOutboundPolicy(policy: OutboundPolicy): OutboundPolicy {
    if (hasDisabledOutboundRules(policy.mode, policy.allow_net)) {
      throw new BadRequestError(DISABLED_OUTBOUND_RULES_ERROR)
    }
    const allowNet = this.resolveOutboundAllowNet(policy.allow_net) ?? []
    return {
      ...policy,
      allow_net: allowNet,
      ...(policy.deny_net !== undefined && { deny_net: this.resolveOutboundAllowNet(policy.deny_net) ?? [] }),
    }
  }

  // used by internal services to update the state of a box to resolve domain and runner state mismatch
  // notably, when a box instance stops or errors on the runner, the domain state needs to be updated to reflect the actual state
  async updateState(
    boxId: string,
    newState: BoxState,
    recoverable = false,
    errorReason?: string,
    reportedImage?: ReportedImage,
    snapshot?: Box,
    reportedResources?: { cpu?: number; memoryMib?: number; disk?: number },
    callerRunnerId?: string,
  ): Promise<void> {
    if (snapshot && snapshot.id !== boxId) throw new NotFoundException(`Box with ID ${boxId} not found`)
    const box =
      snapshot ??
      (await this.boxRepository.findOne({
        where: { id: boxId },
      }))

    if (!box) {
      throw new NotFoundException(`Box with ID ${boxId} not found`)
    }

    // Before any state handling, and deliberately not inside it: this is a fact
    // about the box's image, not a transition. The runner may well be telling
    // us a state we already have — the control plane also learns a box is up by
    // polling the runner — and the early returns below would drop the report.
    //
    // Only a report that says the box is up: a failed pull reports ERROR, and
    // an image that never booted must not appear in the catalog as if it had.
    // It is the report that is filtered, not the outcome — the state machine
    // below may still refuse this transition, and a box that pulled an image
    // and started it did so either way.
    if (reportedImage && newState === BoxState.STARTED && box.image) {
      try {
        await this.imageRegistrarService.onBoxStarted(
          box.organizationId,
          { ref: box.image, isOrgOwned: boxImageIsOrgOwned(box), runnerId: box.runnerId },
          reportedImage,
        )
      } catch (error) {
        // A lost registration costs the next create one re-resolution, which
        // is the documented trade; one refused for the image limit leaves the
        // name unrecorded, so admission refuses the next create of it. Failing
        // the state update instead would leave the control plane believing a
        // running box is still starting.
        this.logger.error(`Failed to register image for box ${boxId}: ${error}`)
      }
    }

    if (box.state === newState) {
      if ((newState === BoxState.STARTED || newState === BoxState.STOPPED) && !box.pending && reportedResources) {
        const specUpdate = resourceChanges(box, reportedResources)
        if (Object.keys(specUpdate).length > 0) {
          try {
            const updated = await this.boxRepository.updateWhere(box.id, {
              updateData: specUpdate,
              whereCondition: { pending: false, state: newState, runnerId: box.runnerId },
            })
            this.eventEmitter.emit(BoxEvents.RESOURCES_UPDATED, new BoxResourcesUpdatedEvent(updated))
          } catch (error) {
            if (!(error instanceof BoxConflictError)) throw error
          }
        }
      }
      this.logger.debug(`Box ${boxId} is already in state ${newState}`)
      return
    }

    if (await this.proxyBoots?.blocksOrdinaryLifecycle(boxId)) {
      if (box.state === BoxState.STARTED && [BoxState.STOPPED, BoxState.ERROR].includes(newState)) {
        await this.proxyBoots.requestExitCheck(box)
      }
      return
    }

    // A stale runner snapshot can say a box that is already up is still
    // creating: a configured-but-never-booted local record folds into
    // Creating. Believing it walks STARTED back to CREATING, leaves
    // desiredState at STARTED, and the pending invariant then blocks destroy
    // with "state change in progress". The report is stale, not the box —
    // acknowledge it without writing, so an older runner gains nothing from
    // retrying. Real runtime exits (STOPPED, ERROR) are unaffected below.
    if (box.state === BoxState.STARTED && newState === BoxState.CREATING) {
      this.logger.debug(`Ignoring stale creating report for started box ${boxId}`)
      return
    }

    if (box.state === BoxState.ERROR) {
      await this.reconcileErrorStateFromRunner(boxId, newState, callerRunnerId)
      return
    }

    //  only allow updating the state of started | stopped boxes
    if (![BoxState.STARTED, BoxState.STOPPED].includes(box.state)) {
      // One exception: a runner reporting STARTED for a box we still show as
      // coming up. That means its startup job finished on the runner but the
      // completion never reached us. Believe it only once the job has stopped
      // making progress on its own — until then the normal callback is still
      // the better answer, and we say nothing rather than reject a runner that
      // is telling the truth.
      if (newState !== BoxState.STARTED || box.desiredState !== BoxDesiredState.STARTED) {
        throw new BadRequestError('Box is not in a valid state to be updated')
      }

      // Extended startups require the result of this job, not a guest observed running.
      if (requiresExtendedOutbound(box)) return
      const stalledStartupJob = await this.findStalledStartupJob(box)
      if (!stalledStartupJob) {
        this.logger.debug(`Box ${boxId} start not yet confirmable; startup job still progressing`)
        return
      }

      // Completing the job is what moves the box: the normal completion
      // handler owns the STARTED transition, the pending flag, the activity
      // stamp, the state-change event, and releasing the box's Redis lock.
      // Doing any of that here instead would fork that logic.
      this.logger.warn(
        `Completing stalled startup job ${stalledStartupJob.id} for box ${boxId} from runner-reported state`,
      )
      await this.jobService.updateJobStatus(stalledStartupJob.id, JobStatus.COMPLETED)
      return
    }

    if (box.desiredState == BoxDesiredState.DESTROYED) {
      this.logger.debug(`Box ${boxId} is already DESTROYED, skipping state update`)
      return
    }

    const oldState = box.state
    const oldDesiredState = box.desiredState

    const updateData: Partial<Box> = {
      state: newState,
      recoverable: false,
    }

    // A runner reporting ERROR is the origin of the box's failure, so the row
    // records the marker on the same write: the create recovery keys on its
    // false side, and a box that crashed right after start must not be
    // resurrected by a CREATE_BOX completion arriving late. Other transitions
    // leave the marker alone — it answers whose words the errorReason carries,
    // which only an error write changes here.
    if (newState === BoxState.ERROR) {
      updateData.runnerReported = true
    }

    if (errorReason !== undefined) {
      // The runner's words, which can name the registry proxy ref it pulled.
      updateData.errorReason = withoutRegistryProxy(errorReason)
      if (newState === BoxState.ERROR) {
        const reported = updateData.errorReason
        const reason = await this.imagePullFailureService.reasonFor(box, reported)
        updateData.errorReason = reason
        updateData.recoverable = recoverable
        updateData.failureCode = failureCodeOf({ recoverable }, Boolean(reason) && reason !== reported) ?? null
      }
    } else if (newState === BoxState.ERROR) {
      updateData.failureCode = null
    }

    //  we need to update the desired state to match the new state
    const desiredState = this.getExpectedDesiredStateForState(newState)
    if (desiredState) {
      updateData.desiredState = desiredState
    }

    if (newState === BoxState.STOPPED) {
      if (box.pending) throw new BoxConflictError()
      await this.boxRepository.update(box.id, { updateData, entity: box })
      return
    }
    await this.boxRepository.updateWhere(box.id, {
      updateData,
      whereCondition: { pending: false, state: oldState, desiredState: oldDesiredState, runnerId: box.runnerId },
    })
  }

  @OnEvent(BoxEvents.STATE_UPDATED)
  private async clearTransientStartRetryBudget(event: BoxStateUpdatedEvent): Promise<void> {
    if (event.newState !== BoxState.STARTED || event.oldState === BoxState.CREATING) return
    try {
      await this.redis.del(errorStartRetryKey(event.box.id), errorStartRetryCooldownKey(event.box.id))
    } catch (error) {
      this.logger.warn(`Failed to clear transient start retry keys for ${event.box.id}: ${error}`)
    }
  }

  private canExitErrorState(box: Box, checkpointState: BoxCheckpointState | null): boolean {
    return (
      box.state === BoxState.ERROR &&
      !box.pending &&
      box.desiredState !== BoxDesiredState.DESTROYED &&
      box.creationAdmission === BoxCreationAdmission.ADMITTED &&
      Boolean(box.runnerId) &&
      !checkpointState?.activeJobId
    )
  }

  private async findLatestSettledBoxJob(boxId: string): Promise<Job | null> {
    const incomplete = await this.jobRepository.findOne({
      where: { resourceType: ResourceType.BOX, resourceId: boxId, completedAt: IsNull() },
    })
    if (incomplete) return null
    const latest = await this.jobRepository.findOne({
      where: { resourceType: ResourceType.BOX, resourceId: boxId },
      order: { createdAt: 'DESC' },
    })
    return latest?.completedAt ? latest : null
  }

  private async withErrorStateLock<T>(
    boxId: string,
    fn: () => Promise<T>,
    onUnavailable?: (reason: 'busy' | 'redis') => T,
  ): Promise<T> {
    const lockKey = this.getLockKey(boxId)
    const lockCode = new LockCode(randomUUID())
    let acquired = false
    try {
      acquired = await this.redisLockProvider.lock(lockKey, ERROR_RETRY.lockTtlSec, lockCode)
    } catch (error) {
      this.logger.warn(`Failed to acquire state-change lock for error box ${boxId}: ${error}`)
      return (onUnavailable?.('redis') ?? undefined) as T
    }
    if (!acquired) return (onUnavailable?.('busy') ?? undefined) as T
    try {
      return await fn()
    } finally {
      await this.redisLockProvider
        .releaseLease(lockKey, lockCode)
        .catch((error) => this.logger.warn(`Failed to release state-change lock for box ${boxId}: ${error}`))
    }
  }

  private async reconcileErrorStateFromRunner(boxId: string, newState: BoxState, runnerId?: string): Promise<void> {
    if (!runnerId || (newState !== BoxState.STARTED && newState !== BoxState.STOPPED)) return
    await this.withErrorStateLock(boxId, async () => {
      const loaded = await this.boxRepository.findWithCheckpointState(boxId).catch((error) => {
        if (error instanceof NotFoundException) return null
        throw error
      })
      if (!loaded || !this.canExitErrorState(loaded.box, loaded.checkpointState) || loaded.box.runnerId !== runnerId) {
        return
      }
      if (newState === BoxState.STARTED && requiresExtendedOutbound(loaded.box)) return
      if (newState === BoxState.STOPPED && !isControlPlaneTimeout(loaded.box.errorReason)) return
      const job = await this.findLatestSettledBoxJob(loaded.box.id)
      if (!job || (job.type !== JobType.STOP_BOX && job.type !== JobType.START_BOX)) return
      await this.boxRepository.reconcileFromError(loaded.box.id, loaded.box.desiredState, runnerId, newState)
    })
  }

  private async startFromError(box: Box): Promise<{ box: Box; started: boolean }> {
    return this.withErrorStateLock(
      box.id,
      async () => {
        const { box: fresh, checkpointState } = await this.boxRepository.findWithCheckpointState(
          box.id,
          box.organizationId,
        )
        if (fresh.state === BoxState.STARTED && fresh.desiredState === BoxDesiredState.STARTED) {
          return { box: fresh, started: false }
        }
        if (fresh.pending) throw new ConflictException('Box state change in progress')

        let startable = fresh
        if (fresh.state === BoxState.ERROR) {
          startable = await this.prepareErrorStartRetry(fresh, checkpointState)
        } else if (String(fresh.state) !== String(fresh.desiredState)) {
          this.assertLifecycleStatesValid(fresh)
          throw new ConflictException('State change in progress')
        } else if (fresh.state !== BoxState.STOPPED) {
          this.assertLifecycleStatesValid(fresh)
          throw new ConflictException('Box is not in valid state')
        }

        const updatedBox = await this.boxRepository.updateWhere(startable.id, {
          updateData: {
            pending: true,
            desiredState: BoxDesiredState.STARTED,
            authToken: nanoid(32).toLocaleLowerCase(),
          },
          whereCondition: { pending: false, state: BoxState.STOPPED },
        })
        return { box: updatedBox, started: true }
      },
      (reason) => {
        throw reason === 'busy'
          ? new ConflictException('Box state change in progress')
          : new BoxReadinessError(box, box.id)
      },
    )
  }

  /** Caller must already hold `box:<id>:state-change`. Transitions a retryable VM-readiness ERROR box to STOPPED or throws BoxReadinessError. */
  private async prepareErrorStartRetry(box: Box, checkpointState: BoxCheckpointState | null): Promise<Box> {
    const fail: () => never = () => {
      throw new BoxReadinessError(box, box.id)
    }
    if (!this.canExitErrorState(box, checkpointState) || !isRunnerVmReadinessTimeout(box.errorReason)) fail()
    const runner = await this.runnerService.findOne(box.runnerId)
    if (!runner || runner.state !== RunnerState.READY || runner.draining) fail()
    const latestJob = await this.findLatestSettledBoxJob(box.id)
    if (!latestJob || latestJob.type !== JobType.START_BOX || latestJob.status !== JobStatus.FAILED) fail()

    let attempts: number
    try {
      const ok = await this.redis.set(errorStartRetryCooldownKey(box.id), '1', 'EX', ERROR_RETRY.cooldownSec, 'NX')
      if (!ok) fail()
      const key = errorStartRetryKey(box.id)
      attempts = Number(await this.redis.eval(INCREMENT_WITH_TTL_SCRIPT, 1, key, ERROR_RETRY.windowSec))
    } catch (error) {
      if (error instanceof BoxReadinessError) throw error
      this.logger.warn(`Failed to check transient start retry budget for box ${box.id}: ${error}`)
      fail()
    }
    if (!Number.isFinite(attempts) || attempts > ERROR_RETRY.maxAttempts) fail()

    const r = await this.boxRepository.reconcileFromError(box.id, box.desiredState, box.runnerId, BoxState.STOPPED)
    return r ?? fail()
  }

  @OnEvent(WarmPoolEvents.TOPUP_REQUESTED)
  private async createWarmPoolBox(event: WarmPoolTopUpRequested) {
    await this.createForWarmPool(event.warmPool)
  }

  @OnEvent(RunnerEvents.DRAINING_STARTED)
  private async reclaimDrainingPool(runnerId: string) {
    await this.reclaimPoolBoxes([runnerId])
  }

  @Cron(CronExpression.EVERY_MINUTE, { name: 'handle-unschedulable-runners' })
  @LogExecution('handle-unschedulable-runners')
  @WithInstrumentation()
  private async handleUnschedulableRunners() {
    const runners = await this.runnerRepository.find({ where: [{ unschedulable: true }, { draining: true }] })
    if (runners.length) await this.reclaimPoolBoxes(runners.map((runner) => runner.id))
  }

  private async reclaimPoolBoxes(runnerIds: string[]) {
    const boxes = await this.boxRepository.find({
      where: {
        runnerId: In(runnerIds),
        organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
        pending: false,
        desiredState: Not(BoxDesiredState.DESTROYED),
      },
    })
    const destroyPromises = boxes.map((box) =>
      this.destroy(
        box.id,
        BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
        Context.platform(PlatformReason.WARM_POOL),
        'id',
        box.runnerId,
      ),
    )
    const results = await Promise.allSettled(destroyPromises)

    // Log any failed box destructions
    results.forEach((result, index) => {
      if (result.status === 'rejected') {
        this.logger.error(`Failed to destroy box ${boxes[index].id}: ${result.reason}`)
      }
    })
  }

  async getInboundMode(boxId: string): Promise<NetworkMode> {
    const box = await this.boxRepository.findOne({
      where: { id: boxId },
    })

    if (!box) {
      throw new NotFoundException(`Box with ID ${boxId} not found`)
    }

    return networkMode(box.inboundEnabled)
  }

  @OnEvent(OrganizationEvents.SUSPENDED_BOX_STOPPED)
  async handleSuspendedBoxStopped(event: OrganizationSuspendedBoxStoppedEvent) {
    await this.stop(event.boxId, undefined, Context.platform(PlatformReason.ORG_SUSPENSION)).catch((error) => {
      //  log the error for now, but don't throw it as it will be retried
      this.logger.error(`Error stopping box from suspended organization. BoxId: ${event.boxId}: `, error)
    })
  }

  private resolveLifecyclePolicy(input: { autoStop?: number; autoDelete?: number; autoResume?: boolean }): {
    autoStop: number
    autoDelete: number
    autoResume: boolean
  } {
    const autoStop = input.autoStop ?? DEFAULT_AUTO_STOP_SECONDS
    const autoDelete = input.autoDelete ?? AUTO_DELETE_DISABLED
    const autoResume = input.autoResume ?? DEFAULT_AUTO_RESUME

    if (!Number.isInteger(autoStop) || autoStop < AUTO_STOP_DISABLED) {
      throw new BadRequestError('Auto-stop interval must be a non-negative integer number of seconds')
    }
    if (autoStop !== AUTO_STOP_DISABLED && autoStop < MIN_AUTO_STOP_SECONDS) {
      throw new BadRequestError(
        `Auto-stop interval must be 0 (disabled) or at least ${MIN_AUTO_STOP_SECONDS} seconds; shorter windows cannot be kept alive by proxy traffic`,
      )
    }
    if (!Number.isInteger(autoDelete) || autoDelete < AUTO_DELETE_DISABLED) {
      throw new BadRequestError('Auto-delete interval must be a non-negative integer number of seconds')
    }

    return { autoStop, autoDelete, autoResume }
  }

  private resolveOutboundAllowNet(allowNet: string[]): string[] | undefined {
    try {
      validateNetworkAllowList(allowNet)
    } catch (error) {
      throw new BadRequestError(error instanceof Error ? error.message : 'Invalid network allow list')
    }

    const entries = allowNet.map((entry) => entry.trim()).filter(Boolean)
    return entries.length > 0 ? entries : undefined
  }

  private resolveVolumes(volumes: BoxVolume[]): BoxVolume[] {
    // Canonicalize before validation: legacy "/" and "." spellings describe
    // mounts the old Runner accepted, and every later path must validate the
    // same persisted contract it will dispatch.
    const canonicalVolumes = volumes.map(boxVolumeForDispatch)
    try {
      validateMountPaths(canonicalVolumes)
    } catch (error) {
      throw new BadRequestError(error instanceof Error ? error.message : 'Invalid volume mount configuration')
    }

    try {
      validateSubpaths(canonicalVolumes)
    } catch (error) {
      throw new BadRequestError(error instanceof Error ? error.message : 'Invalid volume subpath configuration')
    }

    return canonicalVolumes
  }
}

function encodeDirectPreviewBoxId(boxId: string): string {
  return `d-${Buffer.from(boxId, 'utf8').toString('hex')}`
}
