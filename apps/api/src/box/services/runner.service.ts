/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  BadRequestException,
  ConflictException,
  HttpException,
  HttpStatus,
  Inject,
  Injectable,
  Logger,
  NotFoundException,
  Optional,
  ServiceUnavailableException,
} from '@nestjs/common'
import { DUAL_STACK, supportsExtendedOutbound } from '../utils/extended-outbound'
import { InjectRepository } from '@nestjs/typeorm'
import { Cron, CronExpression } from '@nestjs/schedule'
import { randomUUID } from 'crypto'
import { trace } from '@opentelemetry/api'
import { DataSource, FindOptionsWhere, In, IsNull, MoreThanOrEqual, Not, Repository, UpdateResult } from 'typeorm'
import { Box } from '../entities/box.entity'
import { Runner } from '../entities/runner.entity'
import { CreateRunnerInternalDto } from '../dto/create-runner-internal.dto'
import { BoxClass } from '../enums/box-class.enum'
import { RunnerState } from '../enums/runner-state.enum'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { BoxState } from '../enums/box-state.enum'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { Job } from '../entities/job.entity'
import { ResourceType } from '../enums/resource-type.enum'
import { RunnerAdapterFactory, RunnerInfo } from '../runner-adapter/runnerAdapter'
import { VOLUME_MOUNT_OPTIONS_CAPABILITY } from '../utils/runner-volume-mount-options'
import { RedisLockProvider } from '../common/redis-lock.provider'
import { TypedConfigService } from '../../config/typed-config.service'
import { LogExecution } from '../../common/decorators/log-execution.decorator'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'
import { RegionService } from '../../region/services/region.service'
import { RUNNER_NAME_REGEX } from '../constants/runner-name-regex.constant'
import { RegionType } from '../../region/enums/region-type.enum'
import { RunnerDto } from '../dto/runner.dto'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { RunnerEvents } from '../constants/runner-events'
import { RunnerStateUpdatedEvent } from '../events/runner-state-updated.event'
import { RunnerDeletedEvent } from '../events/runner-deleted.event'
import { generateApiKeyValue } from '../../common/utils/api-key'
import { RunnerFullDto } from '../dto/runner-full.dto'
import { InjectRedis } from '@nestjs-modules/ioredis'
import Redis from 'ioredis'
import { runnerLookupCacheKeyById, RUNNER_LOOKUP_CACHE_TTL_MS } from '../utils/runner-lookup-cache.util'
import { BoxRepository } from '../repositories/box.repository'
import { RunnerServiceInfo } from '../common/runner-service-info'
import { BoxMigration } from '../entities/box-migration.entity'
import { migrationSecretBlock, ownsMigrationVolumes } from '../utils/migration-bindings'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import {
  canReceive,
  DRAIN_AFTER_SECONDS,
  exportBlockReason,
  expireMigrationProbes,
  migrationImageChecks,
  migrationAgentTarget,
  MIGRATION_CAPABILITY,
  IMAGE_BLOCK,
  MOUNT_BLOCK,
} from '../utils/runner-migration'
import { BoxMigrationState } from '../enums/box-migration-state.enum'
import { isDiskCapacityExpandable, RunnerDataDiskRef } from '../common/runner-data-disk-ref'
import { validUsage } from './runner-disk-expansion-policy'
import { Singleflight } from '../../common/utils/singleflight.util'
import { TtlLruCache } from '../../common/utils/ttl-lru-cache.util'
import { copyEntity } from '../../common/utils/entity-copy.util'
import { RunnerCapabilityCacheService } from './runner-capability-cache.service'

/** Disk usage at or above this percentage is logged as critical pressure. */
const RUNNER_DISK_CRITICAL_THRESHOLD = 90

/** FNV-1a 32-bit; enough spread to decorrelate API replica starting offsets. */
function fnv1a32(text: string): number {
  let hash = 0x811c9dc5
  for (let i = 0; i < text.length; i++) {
    hash ^= text.charCodeAt(i)
    hash = Math.imul(hash, 0x01000193)
  }
  return hash >>> 0
}

export class GetRunnerParams {
  regions?: string[]
  boxClass?: BoxClass
  excludedRunnerIds?: string[]
  availabilityScoreThreshold?: number
  requiresPrivileged?: boolean
  accepts?: (runner: Runner) => boolean
  requiredCapability?: string
  requiresExtendedOutbound?: boolean
  requiresNativeIPv6?: boolean
  requiredCpuFingerprint?: string
}

function normalizeCpuMetadata(value: string | null | undefined): string | null {
  const trimmed = value?.trim()
  return trimmed ? trimmed : null
}

@Injectable()
export class RunnerService {
  private readonly logger = new Logger(RunnerService.name)
  private readonly serviceStartTime = new Date()
  private readonly scoreConfig: AvailabilityScoreConfig
  private readonly lookupSingleflight = new Singleflight()
  // Local reads avoid Redis round trips while retaining a short bound for
  // runner health and scheduling fields written by other API instances. The
  // freshness contract is event-driven: eligibility and runner-reported writes
  // invalidate immediately (see invalidateRunnerCache), so the TTL is only the
  // backstop for a lost invalidation — 5s widens that worst case by 2s in
  // exchange for covering cross-request gaps inside a create burst.
  private readonly runnerLookupCache = new TtlLruCache<string, Runner>(10_000, 5_000)
  // apiVersion is read on hot dispatch paths and almost never changes, so it
  // keeps a one-hour process-local read-through layer on top of the shared
  // query cache. Invalidating it is per-writer-instance (see
  // invalidateRunnerCache) — the accepted tradeoff for never paying a shared
  // read on the hot path.
  private readonly runnerApiVersionCache = new TtlLruCache<string, string>(10_000, 60 * 60 * 1000)
  // Candidate snapshots may serve scheduling for up to two seconds — a burst of
  // creates (the computesdk shape: many starts inside one list's window) then
  // shares one candidate list and one runner_select DB query instead of one per
  // request. Eligibility writes clear them immediately via
  // runnerSelectionGeneration; score and health changes become visible when the
  // TTL expires.
  private readonly topScoreRunnersCache = new TtlLruCache<string, Runner[]>(1_000, 2_000)
  private runnerSelectionGeneration = 0
  // A global epoch bounds memory and prevents any invalidated in-flight read
  // from repopulating a local cache. Unrelated loads may merely lose one fill.
  private runnerLookupGeneration = 0
  // Alternating ordinary and privileged requests must not advance each other's
  // counters. Each deployment serves one region; revisit counter scope once
  // the multi-region routing and deployment strategy is defined.
  private roundRobinCounters?: { ordinary: number; privileged: number }
  // Retires the v2 capability-report entries this instance serves to adapter
  // dispatches. Optional so direct constructions (unit tests) keep working.
  @Optional()
  @Inject(RunnerCapabilityCacheService)
  private readonly capabilityCache?: RunnerCapabilityCacheService

  constructor(
    @InjectRepository(Runner)
    private readonly runnerRepository: Repository<Runner>,
    private readonly runnerAdapterFactory: RunnerAdapterFactory,
    private readonly boxRepository: BoxRepository,
    private readonly redisLockProvider: RedisLockProvider,
    private readonly configService: TypedConfigService,
    private readonly regionService: RegionService,
    @Inject(EventEmitter2)
    private eventEmitter: EventEmitter2,
    private readonly dataSource: DataSource,
    @InjectRedis()
    private readonly redis: Redis,
  ) {
    this.scoreConfig = this.getAvailabilityScoreConfig()
  }

  /**
   * @throws {BadRequestException} If the runner name or class is invalid.
   * @throws {NotFoundException} If the region is not found.
   * @throws {ConflictException} If a runner with the same values already exists.
   */
  async create(createRunnerDto: CreateRunnerInternalDto): Promise<{
    runner: Runner
    apiKey: string
  }> {
    if (!RUNNER_NAME_REGEX.test(createRunnerDto.name)) {
      throw new BadRequestException('Runner name must contain only letters, numbers, underscores, periods, and hyphens')
    }
    if (createRunnerDto.name.length < 2 || createRunnerDto.name.length > 255) {
      throw new BadRequestException('Runner name must be between 3 and 255 characters')
    }

    const apiKey = createRunnerDto.apiKey ?? generateApiKeyValue(this.configService.getOrThrow('apiKey.prefix'), 'svc')

    let runner: Runner

    switch (createRunnerDto.apiVersion) {
      case '0':
        runner = new Runner({
          region: createRunnerDto.regionId,
          name: createRunnerDto.name,
          apiVersion: createRunnerDto.apiVersion,
          apiKey: apiKey,
          cpu: createRunnerDto.cpu,
          memoryGiB: createRunnerDto.memoryGiB,
          diskGiB: createRunnerDto.diskGiB,
          domain: createRunnerDto.domain,
          apiUrl: createRunnerDto.apiUrl,
          proxyUrl: createRunnerDto.proxyUrl,
          appVersion: createRunnerDto.appVersion,
        })
        break
      case '2':
        runner = new Runner({
          region: createRunnerDto.regionId,
          name: createRunnerDto.name,
          apiVersion: createRunnerDto.apiVersion,
          apiKey: apiKey,
          appVersion: createRunnerDto.appVersion,
        })
        break
      default:
        throw new BadRequestException('Invalid runner version')
    }

    try {
      const savedRunner = await this.runnerRepository.save(runner)
      this.invalidateRunnerCache(savedRunner.id, false, true)
      return { runner: savedRunner, apiKey }
    } catch (error) {
      if (error.code === '23505') {
        if (error.detail.includes('domain')) {
          throw new ConflictException('This domain is already in use')
        }
        if (error.detail.includes('name')) {
          throw new ConflictException(`Runner with name ${createRunnerDto.name} already exists in this region`)
        }
        throw new ConflictException('A runner with these values already exists')
      }
      throw error
    }
  }

  async findAllFull(): Promise<RunnerFullDto[]> {
    const runners = await this.runnerRepository.find()

    const regionIds = new Set(runners.map((runner) => runner.region))
    const regions = await this.regionService.findByIds(Array.from(regionIds))

    const regionTypeMap = new Map<string, RegionType>()
    regions.forEach((region) => {
      regionTypeMap.set(region.id, region.regionType)
    })

    return runners.map((runner) => RunnerFullDto.fromRunner(runner, regionTypeMap.get(runner.region)))
  }

  async findAllByRegion(regionId: string): Promise<RunnerDto[]> {
    const runners = await this.runnerRepository.find({
      where: {
        region: regionId,
      },
    })

    return runners.map(RunnerDto.fromRunner)
  }

  async findAllByRegionFull(regionId: string): Promise<RunnerFullDto[]> {
    const runners = await this.runnerRepository.find({
      where: {
        region: regionId,
      },
    })

    const region = await this.regionService.findOne(regionId)

    return runners.map((runner) => RunnerFullDto.fromRunner(runner, region?.regionType))
  }

  async findAllByOrganization(organizationId: string, regionType?: RegionType): Promise<RunnerDto[]> {
    const regions = await this.regionService.findAllByOrganization(organizationId, regionType)
    const regionIds = regions.map((region) => region.id)

    const runners = await this.runnerRepository.find({
      where: {
        region: In(regionIds),
      },
    })

    return runners.map(RunnerDto.fromRunner)
  }

  async findAllReady(): Promise<Runner[]> {
    return this.runnerRepository.find({
      where: {
        state: RunnerState.READY,
      },
    })
  }

  @WithInstrumentation('box.runner_lookup')
  async findOne(id: string): Promise<Runner | null> {
    const local = this.runnerLookupCache.get(id)
    if (local) return copyEntity(local)

    // The generation is captured before the lane key is built: callers that
    // arrive after an invalidation must open their own query rather than join
    // the one in flight from before it, whose stale answer they would then
    // receive and persist. The fill guard below only protects the cache.
    const generation = this.runnerLookupGeneration
    const runner = await this.lookupSingleflight.run(`runner:lookup:${generation}:${id}`, async () => {
      const runner = await this.runnerRepository.findOne({
        where: { id },
        cache: {
          id: runnerLookupCacheKeyById(id),
          milliseconds: RUNNER_LOOKUP_CACHE_TTL_MS,
        },
      })
      if (runner && this.runnerLookupGeneration === generation) {
        this.runnerLookupCache.set(id, runner)
        this.runnerApiVersionCache.set(id, runner.apiVersion)
      }
      return runner
    })
    return runner ? copyEntity(runner) : null
  }

  async findOneOrFail(id: string): Promise<Runner> {
    const runner = await this.findOne(id)
    if (!runner) {
      throw new NotFoundException(`Runner with ID ${id} not found`)
    }
    return runner
  }

  async findOneUncachedOrFail(id: string): Promise<Runner> {
    const runner = await this.runnerRepository.findOne({ where: { id } })
    if (!runner) {
      throw new NotFoundException(`Runner with ID ${id} not found`)
    }
    return runner
  }

  async findOneFullOrFail(id: string): Promise<RunnerFullDto> {
    const runner = await this.findOneOrFail(id)
    const region = await this.regionService.findOne(runner.region)

    return RunnerFullDto.fromRunner(runner, region?.regionType)
  }

  /** The row as stored now, for a caller that compares credentials instead of trusting a cached copy. */
  async findOneFullUncachedOrFail(id: string): Promise<RunnerFullDto> {
    const runner = await this.findOneUncachedOrFail(id)
    const region = await this.regionService.findOne(runner.region)

    return RunnerFullDto.fromRunner(runner, region?.regionType)
  }

  async findOneByDomain(domain: string): Promise<Runner | null> {
    return this.runnerRepository.findOneBy({ domain })
  }

  async findByIds(runnerIds: string[]): Promise<Runner[]> {
    if (runnerIds.length === 0) {
      return []
    }

    return this.runnerRepository.find({
      where: { id: In(runnerIds) },
    })
  }

  async findByApiKey(apiKey: string): Promise<Runner | null> {
    return this.runnerRepository.findOneBy({ apiKey })
  }

  async findByBoxId(boxId: string): Promise<Runner | null> {
    const box = await this.boxRepository.findOne({
      where: { id: boxId, state: Not(BoxState.DESTROYED) },
      select: ['runnerId'],
    })
    if (!box) {
      throw new NotFoundException(`Box with ID ${boxId} not found`)
    }
    if (!box.runnerId) {
      throw new NotFoundException(`Box with ID ${boxId} does not have a runner`)
    }

    return this.findOne(box.runnerId)
  }

  async getRegionId(runnerId: string): Promise<string> {
    const runner = await this.runnerRepository.findOne({
      where: {
        id: runnerId,
      },
      select: ['region'],
      loadEagerRelations: false,
    })

    if (!runner || !runner.region) {
      throw new NotFoundException('Runner not found')
    }

    return runner.region
  }

  async findAvailableRunners(params: GetRunnerParams): Promise<Runner[]> {
    const runnerFilter: FindOptionsWhere<Runner> = {
      state: RunnerState.READY,
      unschedulable: Not(true),
      draining: Not(true),
      availabilityScore: params.availabilityScoreThreshold
        ? MoreThanOrEqual(params.availabilityScoreThreshold)
        : MoreThanOrEqual(this.configService.getOrThrow('runnerScore.thresholds.availability')),
    }

    const excludedRunnerIds = params.excludedRunnerIds?.length
      ? params.excludedRunnerIds.filter((id) => !!id)
      : undefined

    if (excludedRunnerIds?.length) {
      runnerFilter.id = Not(In(excludedRunnerIds))
    }

    if (params.regions?.length) {
      runnerFilter.region = In(params.regions)
    }

    if (params.boxClass !== undefined) {
      runnerFilter.class = params.boxClass
    }

    if (params.requiresPrivileged) {
      runnerFilter.supportsPrivileged = true
    }

    if (params.requiredCpuFingerprint !== undefined) {
      runnerFilter.cpuFingerprint = params.requiredCpuFingerprint
    }

    const loadTopRunners = async () => {
      // A selection that races an invalidation must not repopulate the per-id caches.
      const lookupGeneration = this.runnerLookupGeneration
      const candidates = await this.runnerRepository.find({ where: runnerFilter })
      // Write-through: the rows are the same full entities findOne would read.
      // Without this, the first findOne per runner per instance — on the create
      // path that is BoxStartAction's re-read seconds later — always pays a
      // shared-cache read even though the row was just fetched from PG here.
      if (this.runnerLookupGeneration === lookupGeneration) {
        for (const runner of candidates) {
          this.runnerLookupCache.set(runner.id, runner)
          this.runnerApiVersionCache.set(runner.id, runner.apiVersion)
        }
      }
      const { requiredCapability } = params
      const eligible = candidates.filter(
        (runner) =>
          (!params.requiresExtendedOutbound || supportsExtendedOutbound(runner)) &&
          (!params.requiresNativeIPv6 ||
            (supportsExtendedOutbound(runner) && runner.capabilities?.includes(DUAL_STACK))) &&
          (requiredCapability === undefined || runner.capabilities?.includes(requiredCapability)),
      )
      if (requiredCapability !== undefined && eligible.length === 0 && candidates.length > 0) {
        this.logger.warn(
          `No runner advertises ${requiredCapability}; ${candidates.length} otherwise eligible runner(s) were filtered`,
        )
      }
      const matching = params.accepts ? eligible.filter(params.accepts) : eligible
      matching.sort((a, b) => b.availabilityScore - a.availabilityScore)
      // Agent readiness is checked after ranking. The first usable target may rank below ten.
      return params.accepts && requiredCapability === MIGRATION_CAPABILITY ? matching : matching.slice(0, 10)
    }

    // A migration's predicate captures Box-specific resource limits that JSON omits from the cache key.
    if (params.accepts) return (await loadTopRunners()).map((runner) => copyEntity(runner))

    const cacheKey = `available:${JSON.stringify(params)}`
    const cached = this.topScoreRunnersCache.get(cacheKey)
    if (cached) return cached.map((runner) => copyEntity(runner))

    const generation = this.runnerSelectionGeneration
    const runners = await this.lookupSingleflight.run(`runner:available:${generation}:${cacheKey}`, async () => {
      const topScored = await loadTopRunners()
      if (topScored.length > 0 && generation === this.runnerSelectionGeneration) {
        this.topScoreRunnersCache.set(cacheKey, topScored)
      }
      return topScored
    })
    return runners.map((runner) => copyEntity(runner))
  }

  /**
   * @throws {NotFoundException} If the runner is not found.
   * @throws {HttpException} If the runner is not unschedulable.
   * @throws {HttpException} If the runner has boxes associated with it.
   */
  async remove(id: string): Promise<void> {
    await this.dataSource.transaction(async (em) => {
      const runner = await em.findOne(Runner, { where: { id }, lock: { mode: 'pessimistic_write' } })
      if (!runner) throw new NotFoundException('Runner not found')
      if (!runner.unschedulable) {
        throw new HttpException(
          'Cannot delete runner which is available for scheduling boxes',
          HttpStatus.PRECONDITION_REQUIRED,
        )
      }

      const boxCount = await em.count(Box, {
        where: { runnerId: id, state: Not(In([BoxState.ARCHIVED, BoxState.DESTROYED])) },
      })
      if (boxCount > 0) {
        throw new HttpException(
          'Cannot delete runner which has boxes associated with it',
          HttpStatus.PRECONDITION_REQUIRED,
        )
      }
      if (await em.count(BoxMigration, { where: this.pendingMigrationWork(id) }))
        throw new ConflictException('Runner has outstanding migration work')
      await em.delete(Runner, id)
      await this.eventEmitter.emitAsync(RunnerEvents.DELETED, new RunnerDeletedEvent(em, id))
    })
    this.invalidateRunnerCache(id, true, true)
  }

  async updateRunnerHealth(
    runnerId: string,
    domain?: string,
    apiUrl?: string,
    proxyUrl?: string,
    serviceHealth?: RunnerServiceInfo[],
    metrics?: {
      currentCpuLoadAverage?: number
      currentCpuUsagePercentage?: number
      currentMemoryUsagePercentage?: number
      currentDiskUsagePercentage?: number
      currentAllocatedCpu?: number
      currentAllocatedMemoryGiB?: number
      currentAllocatedDiskGiB?: number
      currentStartedBoxes?: number
      cpu?: number
      memoryGiB?: number
      diskGiB?: number
    },
    appVersion?: string,
    supportsPrivileged?: boolean,
    context?: {
      signal?: AbortSignal
      infoFailed?: boolean
      nestedVirtualizationEnabled?: boolean
      capabilities?: string[]
      cpuModel?: string
      cpuFingerprint?: string
    },
    dataDiskRef?: RunnerDataDiskRef,
  ): Promise<void> {
    const receivedAt = new Date()
    const runner = await this.findOne(runnerId)
    // A timed-out attempt can resume here after its retry has committed.
    context?.signal?.throwIfAborted()
    if (!runner) {
      this.logger.error(`Runner ${runnerId} not found when trying to update health`)
      return
    }

    if (runner.state === RunnerState.DECOMMISSIONED) {
      this.logger.debug(`Runner ${runnerId} is decommissioned, not updating health`)
      return
    }

    const updateData: Partial<Runner> = {
      state: RunnerState.READY,
      lastChecked: receivedAt,
      diskMetricsAt:
        isDiskCapacityExpandable(dataDiskRef) &&
        metrics?.diskGiB !== undefined &&
        metrics.currentAllocatedDiskGiB !== undefined &&
        validUsage(metrics.diskGiB, metrics.currentAllocatedDiskGiB)
          ? receivedAt
          : null,
    }

    if (!context?.infoFailed) {
      updateData.supportsPrivileged = supportsPrivileged === true
      updateData.nestedVirtualizationEnabled = context?.nestedVirtualizationEnabled === true
      // The binary's own declaration, not accumulated state: a runner that
      // stops reporting a capability (downgrade, or a binary predating the
      // field) loses it on the next heartbeat, so dispatch can never trust a
      // capability the running binary no longer has.
      updateData.capabilities = context?.capabilities ?? null
      updateData.cpuModel = normalizeCpuMetadata(context?.cpuModel)
      updateData.cpuFingerprint = normalizeCpuMetadata(context?.cpuFingerprint)
    }

    if (domain) {
      updateData.domain = domain
    }

    if (apiUrl) {
      updateData.apiUrl = apiUrl
    }

    if (proxyUrl) {
      updateData.proxyUrl = proxyUrl
    }

    if (appVersion) {
      updateData.appVersion = appVersion
    }

    // Refreshed whenever a heartbeat carries it, never nulled when it does
    // not: an older runner binary reporting no disk must not erase the
    // identity a newer one reported (the expansion controller skips runners
    // without one, so a wiped identity would silently stop expansion).
    if (dataDiskRef !== undefined) {
      updateData.dataDiskRef = dataDiskRef
    }

    if (serviceHealth !== undefined) {
      updateData.serviceHealth = serviceHealth
    } else {
      // Clear any previously stored service health when no new health data is provided
      updateData.serviceHealth = null
    }

    const unhealthyServices = serviceHealth?.filter((s) => !s.healthy) ?? []
    if (unhealthyServices.length > 0) {
      const unhealthySummary = unhealthyServices
        .map((s) => `"${s.serviceName}"${s.errorReason ? ` (${s.errorReason})` : ''}`)
        .join(', ')
      this.logger.warn(`Runner ${runnerId} services reported unhealthy: ${unhealthySummary}`)
      updateData.state = RunnerState.UNRESPONSIVE
    }

    if (metrics) {
      updateData.currentCpuLoadAverage = metrics.currentCpuLoadAverage || 0
      updateData.currentCpuUsagePercentage = metrics.currentCpuUsagePercentage || 0
      updateData.currentMemoryUsagePercentage = metrics.currentMemoryUsagePercentage || 0
      updateData.currentDiskUsagePercentage = metrics.currentDiskUsagePercentage || 0
      updateData.currentAllocatedCpu = metrics.currentAllocatedCpu || 0
      updateData.currentAllocatedMemoryGiB = metrics.currentAllocatedMemoryGiB || 0
      updateData.currentAllocatedDiskGiB = metrics.currentAllocatedDiskGiB || 0
      updateData.currentStartedBoxes = metrics.currentStartedBoxes || 0
      updateData.cpu = metrics.cpu
      updateData.memoryGiB = metrics.memoryGiB
      updateData.diskGiB = metrics.diskGiB

      const diskUsage = updateData.currentDiskUsagePercentage ?? 0
      if (diskUsage >= RUNNER_DISK_CRITICAL_THRESHOLD) {
        this.logger.warn(
          {
            'event.name': 'runner.disk_pressure',
            'disk.pressure_level': 'critical',
            runnerId,
            diskUsagePercentage: diskUsage,
          },
          `Runner ${runnerId} is at critical data-disk usage (${diskUsage}%)`,
        )
      }

      updateData.availabilityScore = this.calculateAvailabilityScore(runnerId, {
        cpuLoadAverage: updateData.currentCpuLoadAverage,
        cpuUsage: updateData.currentCpuUsagePercentage,
        memoryUsage: updateData.currentMemoryUsagePercentage,
        diskUsage: updateData.currentDiskUsagePercentage,
        allocatedCpu: updateData.currentAllocatedCpu,
        allocatedMemoryGiB: updateData.currentAllocatedMemoryGiB,
        allocatedDiskGiB: updateData.currentAllocatedDiskGiB,
        runnerCpu: updateData.cpu || runner.cpu,
        runnerMemoryGiB: updateData.memoryGiB || runner.memoryGiB,
        runnerDiskGiB: updateData.diskGiB || runner.diskGiB,
        startedBoxes: updateData.currentStartedBoxes || 0,
      })
    }

    // The row as it was read tells the cache whether this heartbeat changed
    // anything the candidate selection reads (see changesRunnerSelection).
    if (!(await this.updateRunnerUnlessDecommissioned(runnerId, updateData, runner))) {
      return
    }
    this.logger.debug(
      {
        event: 'runner.health.persisted',
        runnerId,
        appVersion: appVersion ?? runner.appVersion,
        capabilities: context?.capabilities ?? [],
        infoFailed: context?.infoFailed === true,
      },
      'Runner health persisted',
    )

    this.eventEmitter.emit(
      RunnerEvents.STATE_UPDATED,
      new RunnerStateUpdatedEvent(runner, runner.state, updateData.state),
    )
  }

  private async updateRunnerState(runnerId: string, newState: RunnerState): Promise<void> {
    const runner = await this.findOne(runnerId)
    if (!runner) {
      this.logger.error(`Runner ${runnerId} not found when trying to update state`)
      return
    }

    // Don't change state if runner is decommissioned
    if (runner.state === RunnerState.DECOMMISSIONED) {
      this.logger.debug(`Runner ${runnerId} is decommissioned, not updating state`)
      return
    }

    if (
      !(await this.updateRunnerUnlessDecommissioned(runnerId, {
        state: newState,
        lastChecked: new Date(),
      }))
    ) {
      return
    }

    this.eventEmitter.emit(RunnerEvents.STATE_UPDATED, new RunnerStateUpdatedEvent(runner, runner.state, newState))
  }

  @Cron(CronExpression.EVERY_10_SECONDS, { name: 'check-runners', waitForCompletion: true })
  @LogExecution('check-runners')
  @WithInstrumentation()
  private async handleCheckRunners() {
    const lockKey = 'check-runners'
    const hasLock = await this.redisLockProvider.lock(lockKey, 60)
    if (!hasLock) {
      return
    }

    try {
      const runners = await this.runnerRepository.find({
        where: [
          {
            apiVersion: '0',
            state: Not(RunnerState.DECOMMISSIONED),
          },
          {
            // v2 runners report health via healthcheck endpoint, so we only check if the health is stale (lastChecked timestamp)
            apiVersion: '2',
            state: RunnerState.READY,
          },
        ],
        order: {
          lastChecked: {
            direction: 'ASC',
            nulls: 'FIRST',
          },
        },
        take: 100,
      })

      await Promise.allSettled(
        runners.map(async (runner) => {
          // v2 runners report health via healthcheck endpoint, check based on lastChecked timestamp
          if (runner.apiVersion === '2') {
            await this.checkRunnerV2Health(runner)
            return
          }

          // v0 runners: imperative health check via adapter
          const shouldRetry = runner.state === RunnerState.READY
          const retryDelays = shouldRetry ? [500, 1000] : []

          for (let attempt = 0; attempt <= retryDelays.length; attempt++) {
            if (attempt > 0) {
              await new Promise((resolve) => setTimeout(resolve, retryDelays[attempt - 1]))
            }

            const abortController = new AbortController()
            let timeoutId: NodeJS.Timeout | null = null

            const runnerHealthTimeoutSeconds = this.configService.get('runnerHealthTimeout')

            try {
              await Promise.race([
                (async () => {
                  this.logger.debug(`Checking runner ${runner.id}`)
                  const runnerAdapter = await this.runnerAdapterFactory.create(runner)

                  await runnerAdapter.healthCheck(abortController.signal)

                  let runnerInfo: RunnerInfo | undefined
                  let runnerInfoFailed = false
                  try {
                    runnerInfo = await runnerAdapter.runnerInfo(abortController.signal)
                  } catch (e) {
                    runnerInfoFailed = true
                    this.logger.warn(`Failed to get runner info for runner ${runner.id}: ${e.message}`)
                  }

                  await this.updateRunnerHealth(
                    runner.id,
                    undefined,
                    undefined,
                    undefined,
                    runnerInfo?.serviceHealth,
                    runnerInfo?.metrics,
                    runnerInfo?.appVersion,
                    runnerInfo?.supportsPrivileged,
                    {
                      signal: abortController.signal,
                      infoFailed: runnerInfoFailed,
                      nestedVirtualizationEnabled: runnerInfo?.nestedVirtualizationEnabled,
                      capabilities: runnerInfo?.capabilities,
                    },
                  )
                })(),
                new Promise((_, reject) => {
                  timeoutId = setTimeout(() => {
                    abortController.abort()
                    reject(new Error('Health check timeout'))
                  }, runnerHealthTimeoutSeconds * 1000)
                }),
              ])

              if (timeoutId) {
                clearTimeout(timeoutId)
              }
              return // Success, exit retry loop
            } catch (e) {
              if (timeoutId) {
                clearTimeout(timeoutId)
              }

              if (e.message === 'Health check timeout') {
                this.logger.error(
                  `Runner ${runner.id} health check timed out after ${runnerHealthTimeoutSeconds} seconds`,
                )
              } else if (e.code === 'ECONNREFUSED') {
                this.logger.error(`Runner ${runner.id} not reachable`)
              } else if (e.name === 'AbortError') {
                this.logger.error(`Runner ${runner.id} health check was aborted due to timeout`)
              } else {
                this.logger.error(`Error checking runner ${runner.id}`, e)
              }

              // If last attempt, mark as unresponsive
              if (attempt === retryDelays.length) {
                await this.updateRunnerState(runner.id, RunnerState.UNRESPONSIVE)
              }
            }
          }
        }),
      )
    } finally {
      await this.redisLockProvider.unlock(lockKey)
    }
  }

  /**
   * Check v2 runner health based on lastChecked timestamp.
   * v2 runners report health via the healthcheck endpoint, so we check if lastChecked is within threshold.
   */
  private async checkRunnerV2Health(runner: Runner): Promise<void> {
    const markAsUnresponsive = async () => {
      this.logger.warn(
        `v2 Runner ${runner.id} health check stale (last: ${Math.round((Date.now() - runner.lastChecked.getTime()) / 1000)}s ago), marking as UNRESPONSIVE`,
      )
      await this.updateRunnerState(runner.id, RunnerState.UNRESPONSIVE)
    }

    if (!runner.lastChecked) {
      return
    }

    // v2 runners report health every ~10 seconds via the healthcheck endpoint
    // Allow 60 seconds (6 missed healthchecks) before marking as UNRESPONSIVE
    const healthCheckThresholdMs = 60 * 1000

    if (runner.lastChecked < this.serviceStartTime) {
      // Allow the runner a grace period to re-establish health checks
      const timeSinceServiceStart = Date.now() - this.serviceStartTime.getTime()

      if (timeSinceServiceStart > healthCheckThresholdMs) {
        // Grace period expired and runner still hasn't checked in
        await markAsUnresponsive()
      }
    } else {
      // Runner has checked in since API started - use normal threshold
      const timeSinceLastCheck = Date.now() - runner.lastChecked.getTime()

      if (timeSinceLastCheck > healthCheckThresholdMs) {
        // Runner hasn't reported health recently
        await markAsUnresponsive()
      }
    }
  }

  @Cron(CronExpression.EVERY_10_SECONDS, { name: 'check-decommission-runners', waitForCompletion: true })
  @LogExecution('check-decommission-runners')
  @WithInstrumentation()
  private async handleCheckDecommissionRunners() {
    const lockKey = 'check-decommission-runners'
    const hasLock = await this.redisLockProvider.lock(lockKey, 60)
    if (!hasLock) {
      return
    }

    try {
      const drainingRunners = await this.runnerRepository.find({
        where: {
          draining: true,
          state: Not(RunnerState.DECOMMISSIONED),
        },
      })

      this.logger.debug(`Checking ${drainingRunners.length} draining runners`)

      await Promise.allSettled(
        drainingRunners.map(async (runner) => {
          try {
            // A box releases runnerId only after runtime destruction is confirmed.
            // Treat every remaining assignment as a blocker, including boxes whose
            // desired state is already DESTROYED but are still being reconciled.
            const assignedBoxCount = await this.boxRepository.count({
              where: {
                runnerId: runner.id,
              },
            })

            const redisKey = `runner:draining-check:${runner.id}`

            if (assignedBoxCount > 0) {
              // Reset counter while any box still references this runner.
              await this.redis.set(redisKey, '0', 'EX', 600) // 10 minute TTL
              this.logger.debug(`Runner ${runner.id} still has ${assignedBoxCount} assigned boxes, reset counter`)
            } else {
              // Increment counter
              const currentCount = await this.redis.get(redisKey)
              const count = currentCount ? parseInt(currentCount, 10) + 1 : 1

              if (count >= 3) {
                // FOR UPDATE serialises this against updateDrainingStatus,
                // whose full-entity save would otherwise write a stale `state`
                // back over this one.
                //
                // Box assignment takes no lock on this row (see
                // BoxService.persistOnAvailableRunner), so the re-count is a
                // snapshot rather than a fence. It still catches every box the
                // drain is waiting out: a create commits its insert
                // milliseconds after picking a runner, and this transition sits
                // three 10s checks behind the drain that started it.
                //
                // Unbounded on purpose: the only conflicting holder is that one
                // other writer, holding for a single read-modify-write.
                const decommissioned = await this.dataSource.transaction(async (entityManager) => {
                  const currentRunner = await entityManager.findOne(Runner, {
                    where: { id: runner.id },
                    lock: { mode: 'pessimistic_write' },
                    loadEagerRelations: false,
                  })
                  if (!currentRunner || !currentRunner.draining || currentRunner.state === RunnerState.DECOMMISSIONED) {
                    return 'abandoned'
                  }

                  const finalAssignedBoxCount = await entityManager.count(Box, {
                    where: { runnerId: runner.id },
                  })
                  if (finalAssignedBoxCount > 0) {
                    this.logger.warn(
                      `Runner ${runner.id} received ${finalAssignedBoxCount} box assignments during decommission verification`,
                    )
                    return 'reset'
                  }

                  if (await entityManager.count(BoxMigration, { where: this.pendingMigrationWork(runner.id) }))
                    return 'reset'
                  await entityManager.update(Runner, runner.id, { state: RunnerState.DECOMMISSIONED })
                  return 'decommissioned'
                })

                if (decommissioned === 'reset') {
                  await this.redis.set(redisKey, '0', 'EX', 600)
                } else {
                  await this.redis.del(redisKey)
                }
                if (decommissioned === 'decommissioned') {
                  this.invalidateRunnerCache(runner.id, false, true)
                  this.logger.log(`Runner ${runner.id} has been decommissioned after 3 successful draining checks`)
                }
              } else {
                await this.redis.set(redisKey, count.toString(), 'EX', 600) // 10 minute TTL
                this.logger.debug(`Runner ${runner.id} draining check passed (${count}/3), no boxes remain assigned`)
              }
            }
          } catch (e) {
            this.logger.error(`Error checking draining runner ${runner.id}`, e)
          }
        }),
      )
      await expireMigrationProbes(this.dataSource)
    } finally {
      await this.redisLockProvider.unlock(lockKey)
    }
  }

  private pendingMigrationWork(id: string) {
    const state = Not(BoxMigrationState.COMPLETED)
    return [
      { sourceRunnerId: id, state },
      { runnerId: id, state },
    ]
  }

  async drainStatus(id: string) {
    const runner = await this.findOneUncachedOrFail(id)
    const [assigned, migrations] = await Promise.all([
      this.dataSource.getRepository(Box).find({
        where: { runnerId: id },
        select: [
          'id',
          'organizationId',
          'runnerId',
          'updatedAt',
          'state',
          'desiredState',
          'pending',
          'creationAdmission',
          'outboundDenyNet',
          'outboundAllowNet',
          'region',
          'class',
          'privileged',
          'cpu',
          'mem',
          'memoryMib',
          'gpu',
          'disk',
          'secrets',
          'volumes',
          'appId',
          'environmentId',
        ],
        loadEagerRelations: false,
      }),
      this.dataSource
        .getRepository(BoxMigration)
        .find({ where: this.pendingMigrationWork(id), loadEagerRelations: false }),
    ])
    const rows = new Map<string, { boxId: string; state: string; reason: string | null }>()
    const needsImageCheck = (box: Box) =>
      runner.draining &&
      box.organizationId !== BOX_WARM_POOL_UNASSIGNED_ORGANIZATION &&
      !box.pending &&
      box.state === BoxState.STARTED &&
      String(box.desiredState) === 'started'
    const running = assigned.filter(needsImageCheck)
    const errors = assigned.filter((box) => runner.draining && box.state === BoxState.ERROR)
    const checking = [...running, ...errors].map((box) => box.id)
    const [targets, busy, jobs] = await Promise.all([
      running.length
        ? this.runnerRepository.find({
            where: {
              region: runner.region,
              draining: false,
              unschedulable: false,
              state: RunnerState.READY,
              availabilityScore: MoreThanOrEqual(this.configService.getOrThrow('runnerScore.thresholds.availability')),
            },
          })
        : [],
      checking.length
        ? this.dataSource.getRepository(BoxCheckpointState).find({
            select: ['boxId'],
            where: { boxId: In(checking), activeJobId: Not(IsNull()) },
          })
        : [],
      errors.length
        ? this.dataSource.getRepository(Job).find({
            select: ['resourceId'],
            where: {
              resourceType: ResourceType.BOX,
              resourceId: In(errors.map((box) => box.id)),
              completedAt: IsNull(),
            },
          })
        : [],
    ])
    const checks = await migrationImageChecks(this.dataSource.manager, running)
    const imageReasons = {
      blocked: IMAGE_BLOCK,
      mounts: MOUNT_BLOCK,
      checking: 'Checking the source disk, restart configuration and mounts',
      ready: 'Source image verified. Waiting for the next drain scan',
    }
    const checkpointing = new Set(busy.map((row) => row.boxId))
    const active = new Set(jobs.map((job) => job.resourceId))
    for (const box of assigned) {
      let reason =
        box.pending || String(box.desiredState) !== 'stopped' || box.state !== BoxState.STOPPED
          ? 'Waiting for an idle stopped Box'
          : null
      if (runner.draining && box.organizationId === BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) {
        reason = 'Waiting for warm pool cleanup'
      } else if (runner.draining && box.state === BoxState.ERROR) {
        if (box.desiredState === BoxDesiredState.DESTROYED) reason = 'Waiting for Box deletion'
        else if (box.creationAdmission !== BoxCreationAdmission.ADMITTED) reason = 'Box creation is not admitted'
        else if (active.has(box.id)) reason = 'Box has an unfinished lifecycle job'
        else if (checkpointing.has(box.id)) reason = 'Box has an active checkpoint job'
        else if (box.pending || box.desiredState === BoxDesiredState.RESIZED)
          reason = 'Waiting for the Box state change'
        else
          reason =
            exportBlockReason(box, runner, this.configService.get('checkpoint.archivePrefix')) ??
            'Waiting for the source to verify a stopped disk'
      } else if (needsImageCheck(box)) {
        const check = checks.get(box.id)
        const candidates = targets.filter((r) => canReceive(box, r)).map((r) => r.id)
        reason = exportBlockReason(box, runner, this.configService.get('checkpoint.archivePrefix'))
        reason ??= migrationSecretBlock(box, !!this.configService.get('secretServer.enabled'))
        if (!reason && !(await ownsMigrationVolumes(this.dataSource.manager, box)))
          reason = 'Box volume is unavailable or unauthorized'
        if (!reason) {
          if (checkpointing.has(box.id)) reason = 'Box has an active checkpoint job'
          else if (!candidates.length) reason = 'No compatible target runner'
          else if (typeof check === 'object' && 'retryAt' in check)
            reason = 'Source image or mount check failed. Waiting to retry'
          else if (typeof check === 'object') {
            reason = check.agentsFor
              ? (
                  await migrationAgentTarget(
                    this.dataSource.manager,
                    box.id,
                    candidates,
                    check.agentsFor,
                    check.bindings,
                  )
                ).reason
              : imageReasons.ready
          } else {
            reason = check
              ? imageReasons[check]
              : `Waiting for ${DRAIN_AFTER_SECONDS / 3600} hours of continuous runtime or an earlier stop`
          }
        }
      }
      rows.set(box.id, { boxId: box.id, state: box.state, reason })
    }
    for (const m of migrations) rows.set(m.boxId, { boxId: m.boxId, state: m.state, reason: m.blockReason })
    return { draining: runner.draining, boxes: [...rows.values()] }
  }

  async updateSchedulingStatus(id: string, unschedulable: boolean): Promise<Runner> {
    // FOR UPDATE against the L1 snapshot and concurrent replicas: the save
    // below writes the whole entity, so reading through the three-second cache
    // could write stale draining/state/health fields back over newer values —
    // and a deleted row would pass save's existence check and be re-inserted.
    const runner = await this.dataSource.transaction(async (entityManager) => {
      const current = await entityManager.findOne(Runner, {
        where: { id },
        lock: { mode: 'pessimistic_write' },
        loadEagerRelations: false,
      })
      if (!current) {
        throw new NotFoundException(`Runner with ID ${id} not found`)
      }
      current.unschedulable = unschedulable
      return entityManager.save(Runner, current)
    })

    this.invalidateRunnerCache(id, false, true)
    return runner
  }

  async updateDrainingStatus(id: string, draining: boolean): Promise<Runner> {
    // FOR UPDATE against the decommission transition: the save below writes the
    // whole entity, so without it the `state` read here could be written back
    // over a DECOMMISSIONED that landed in between. Start and migration
    // eligibility checks can hold a shared lock on this row.
    const runner = await this.dataSource.transaction(async (entityManager) => {
      const current = await entityManager.findOne(Runner, {
        where: { id },
        lock: { mode: 'pessimistic_write' },
        loadEagerRelations: false,
      })
      if (!current) {
        throw new NotFoundException(`Runner with ID ${id} not found`)
      }
      if (current.state === RunnerState.DECOMMISSIONED) {
        throw new ConflictException('Cannot update draining status of a decommissioned runner')
      }
      current.draining = draining
      return entityManager.save(Runner, current)
    })

    try {
      await this.redis.del(`runner:draining-check:${id}`)
    } finally {
      this.invalidateRunnerCache(id, false, true)
      if (draining) this.eventEmitter.emit(RunnerEvents.DRAINING_STARTED, id)
    }
    return runner
  }

  /**
   * Ordering by ID keeps score changes from disrupting round-robin selection
   * while the candidate set for each privilege mode stays the same.
   */
  @WithInstrumentation('box.runner_select')
  async getRandomAvailableRunner(params: GetRunnerParams): Promise<Runner> {
    const availableRunners = await this.findAvailableRunners(params)

    if (availableRunners.length === 0) {
      throw new ServiceUnavailableException({
        message: params.requiresNativeIPv6 ? 'No available v2 runner with native IPv6 support' : NO_AVAILABLE_RUNNERS,
        code: 'upstream_unavailable',
      })
    }

    const candidates = availableRunners.sort((a, b) => (a.id < b.id ? -1 : 1))
    const runner = candidates[this.nextRoundRobinIndex(candidates.length, params.requiresPrivileged)]
    trace.getActiveSpan()?.setAttribute('box.runner_id', runner.id)

    return runner
  }

  private nextRoundRobinIndex(size: number, requiresPrivileged = false): number {
    if (!this.roundRobinCounters) {
      // Offset the first picks even when both modes see the same runners.
      const seed =
        (fnv1a32(process.env.CLOUDRUN_INSTANCE_ID ?? randomUUID()) ^ Math.floor(Math.random() * 0x100000000)) >>> 0
      this.roundRobinCounters = { ordinary: seed, privileged: seed + 1 }
    }

    const mode = requiresPrivileged ? 'privileged' : 'ordinary'
    return this.roundRobinCounters[mode]++ % size
  }

  async getRunnerApiVersion(runnerId: string): Promise<string> {
    // The one-hour process-local layer answers the hot path without a shared
    // read; a miss falls through to the generation-laned loader, whose fill is
    // guarded so an invalidated in-flight read cannot repopulate a stale
    // version.
    const cached = this.runnerApiVersionCache.get(runnerId)
    if (cached !== undefined) return cached

    const generation = this.runnerLookupGeneration
    return this.lookupSingleflight.run(`runner:apiVersion:${generation}:${runnerId}`, async () => {
      const result = await this.runnerRepository.findOneOrFail({
        select: ['apiVersion'],
        where: { id: runnerId },
        cache: {
          id: `runner:apiVersion:${runnerId}`,
          milliseconds: 60 * 60 * 1000,
        },
      })
      if (this.runnerLookupGeneration === generation) this.runnerApiVersionCache.set(runnerId, result.apiVersion)
      return result.apiVersion
    })
  }

  private async updateRunner(
    id: string,
    data: Partial<Omit<Runner, 'id' | 'createdAt' | 'updatedAt'>>,
    previous?: Runner,
  ): Promise<UpdateResult> {
    const result = await this.runnerRepository.update(id, data)
    this.invalidateRunnerCache(id, 'apiVersion' in data, this.changesRunnerSelection(data, previous))
    return result
  }

  private async updateRunnerUnlessDecommissioned(
    id: string,
    data: Partial<Omit<Runner, 'id' | 'createdAt' | 'updatedAt'>>,
    previous?: Runner,
  ): Promise<boolean> {
    const result = await this.runnerRepository.update({ id, state: Not(RunnerState.DECOMMISSIONED) }, data)
    this.invalidateRunnerCache(id, 'apiVersion' in data, this.changesRunnerSelection(data, previous))
    return (result.affected ?? 0) > 0
  }

  /**
   * Whether the write moves a field the candidate selection reads. Without the
   * row as it was read, a selection field's presence in the payload is the
   * signal. With it — the heartbeat path — a write that rewrites the same
   * values (every healthy heartbeat carries `state: READY`) is not a change:
   * clearing the candidate cache and bumping its generation would throw away
   * the 1s cache the selection exists to use.
   */
  private changesRunnerSelection(data: Partial<Runner>, previous?: Runner): boolean {
    const changed = (field: keyof Runner): boolean => {
      if (!(field in data)) return false
      if (!previous) return true
      return !this.selectionValueEquals(data[field], previous[field])
    }
    return (
      changed('state') ||
      changed('unschedulable') ||
      changed('draining') ||
      changed('class') ||
      changed('region') ||
      changed('supportsPrivileged') ||
      changed('capabilities') ||
      changed('cpuModel') ||
      changed('cpuFingerprint')
    )
  }

  // `capabilities` is an array: a structural compare via JSON, with null and
  // undefined treated as the same empty value. An ordering difference still
  // counts as a change, which only over-invalidates — the safe direction.
  private selectionValueEquals(next: unknown, previous: unknown): boolean {
    return JSON.stringify(next ?? null) === JSON.stringify(previous ?? null)
  }

  // Public so controllers that write runners outside the entity subscriber
  // (the disk-expansion controller) can clear this instance's snapshot and the
  // shared query cache without a RunnerService write path of their own.
  invalidateRunnerCache(runnerId: string, includeApiVersion = false, includeCandidates = false): void {
    this.runnerLookupGeneration += 1
    this.runnerLookupCache.delete(runnerId)
    this.capabilityCache?.invalidate(runnerId)
    if (includeCandidates) {
      this.runnerSelectionGeneration += 1
      this.topScoreRunnersCache.clear()
    }
    if (includeApiVersion) this.runnerApiVersionCache.delete(runnerId)
    const cache = this.dataSource.queryResultCache
    if (!cache) return

    const cacheIds = [runnerLookupCacheKeyById(runnerId)]
    if (includeApiVersion) cacheIds.push(`runner:apiVersion:${runnerId}`)
    cache
      .remove(cacheIds)
      .then(() => this.logger.debug(`Invalidated runner lookup cache for ${runnerId}`))
      .catch((error) =>
        this.logger.warn(
          `Failed to invalidate runner lookup cache for ${runnerId}: ${error instanceof Error ? error.message : String(error)}`,
        ),
      )
  }

  private calculateAvailabilityScore(runnerId: string, params: AvailabilityScoreParams): number {
    if (
      params.cpuLoadAverage < 0 ||
      params.cpuUsage < 0 ||
      params.memoryUsage < 0 ||
      params.diskUsage < 0 ||
      params.allocatedCpu < 0 ||
      params.allocatedMemoryGiB < 0 ||
      params.allocatedDiskGiB < 0 ||
      params.startedBoxes < 0
    ) {
      this.logger.warn(
        `Runner ${runnerId} has negative values for load, CPU, memory, disk, allocated CPU, allocated memory, allocated disk, or started boxes`,
      )
      return 0
    }

    return this.calculateTOPSISScore(params)
  }

  private calculateTOPSISScore(params: AvailabilityScoreParams): number {
    const current = [
      params.cpuUsage,
      params.memoryUsage,
      params.diskUsage,
      // Allocation ratios percentage
      (params.allocatedCpu / params.runnerCpu) * 100,
      (params.allocatedMemoryGiB / params.runnerMemoryGiB) * 100,
      (params.allocatedDiskGiB / params.runnerDiskGiB) * 100,
      params.startedBoxes, // Raw count, will be normalized against its critical target value
    ]

    // Calculate weighted Euclidean distances
    let distanceToOptimal = 0
    let distanceToCritical = 0

    for (let i = 0; i < current.length; i++) {
      // Normalize to 0-1 scale
      const normalizedCurrent = current[i] / 100
      const normalizedOptimal = this.scoreConfig.targetValues.optimal[i] / 100
      const normalizedCritical = this.scoreConfig.targetValues.critical[i] / 100

      distanceToOptimal += this.scoreConfig.weights[i] * Math.pow(normalizedCurrent - normalizedOptimal, 2)
      distanceToCritical += this.scoreConfig.weights[i] * Math.pow(normalizedCurrent - normalizedCritical, 2)
    }

    distanceToOptimal = Math.sqrt(distanceToOptimal)
    distanceToCritical = Math.sqrt(distanceToCritical)

    // TOPSIS relative closeness score (0 to 1)
    let topsisScore = distanceToCritical / (distanceToOptimal + distanceToCritical)

    // Apply exponential penalties for critical thresholds
    let penaltyMultiplier = 1

    if (params.cpuUsage >= this.scoreConfig.penalty.thresholds.cpu) {
      penaltyMultiplier *= Math.exp(
        -this.scoreConfig.penalty.exponents.cpu * (params.cpuUsage - this.scoreConfig.penalty.thresholds.cpu),
      )
    }

    if (params.cpuLoadAverage >= this.scoreConfig.penalty.thresholds.cpuLoadAvg) {
      penaltyMultiplier *= Math.exp(
        -this.scoreConfig.penalty.exponents.cpuLoadAvg *
          (params.cpuLoadAverage - this.scoreConfig.penalty.thresholds.cpuLoadAvg),
      )
    }

    if (params.memoryUsage >= this.scoreConfig.penalty.thresholds.memory) {
      penaltyMultiplier *= Math.exp(
        -this.scoreConfig.penalty.exponents.memory * (params.memoryUsage - this.scoreConfig.penalty.thresholds.memory),
      )
    }

    if (params.diskUsage >= this.scoreConfig.penalty.thresholds.disk) {
      penaltyMultiplier *= Math.exp(
        -this.scoreConfig.penalty.exponents.disk * (params.diskUsage - this.scoreConfig.penalty.thresholds.disk),
      )
    }

    // Apply penalty
    topsisScore *= penaltyMultiplier

    return Math.round(topsisScore * 100)
  }

  private getAvailabilityScoreConfig(): AvailabilityScoreConfig {
    return {
      availabilityThreshold: this.configService.getOrThrow('runnerScore.thresholds.availability'),
      weights: [
        this.configService.getOrThrow('runnerScore.weights.cpuUsage'),
        this.configService.getOrThrow('runnerScore.weights.memoryUsage'),
        this.configService.getOrThrow('runnerScore.weights.diskUsage'),
        this.configService.getOrThrow('runnerScore.weights.allocatedCpu'),
        this.configService.getOrThrow('runnerScore.weights.allocatedMemory'),
        this.configService.getOrThrow('runnerScore.weights.allocatedDisk'),
        this.configService.getOrThrow('runnerScore.weights.startedBoxes'),
      ],
      penalty: {
        exponents: {
          cpu: this.configService.getOrThrow('runnerScore.penalty.exponents.cpu'),
          cpuLoadAvg: this.configService.getOrThrow('runnerScore.penalty.exponents.cpuLoadAvg'),
          memory: this.configService.getOrThrow('runnerScore.penalty.exponents.memory'),
          disk: this.configService.getOrThrow('runnerScore.penalty.exponents.disk'),
        },
        thresholds: {
          cpu: this.configService.getOrThrow('runnerScore.penalty.thresholds.cpu'),
          cpuLoadAvg: this.configService.getOrThrow('runnerScore.penalty.thresholds.cpuLoadAvg'),
          memory: this.configService.getOrThrow('runnerScore.penalty.thresholds.memory'),
          disk: this.configService.getOrThrow('runnerScore.penalty.thresholds.disk'),
        },
      },
      targetValues: {
        optimal: [
          this.configService.getOrThrow('runnerScore.targetValues.optimal.cpu'),
          this.configService.getOrThrow('runnerScore.targetValues.optimal.memory'),
          this.configService.getOrThrow('runnerScore.targetValues.optimal.disk'),
          this.configService.getOrThrow('runnerScore.targetValues.optimal.allocCpu'),
          this.configService.getOrThrow('runnerScore.targetValues.optimal.allocMem'),
          this.configService.getOrThrow('runnerScore.targetValues.optimal.allocDisk'),
          this.configService.getOrThrow('runnerScore.targetValues.optimal.startedBoxes'),
        ],
        critical: [
          this.configService.getOrThrow('runnerScore.targetValues.critical.cpu'),
          this.configService.getOrThrow('runnerScore.targetValues.critical.memory'),
          this.configService.getOrThrow('runnerScore.targetValues.critical.disk'),
          this.configService.getOrThrow('runnerScore.targetValues.critical.allocCpu'),
          this.configService.getOrThrow('runnerScore.targetValues.critical.allocMem'),
          this.configService.getOrThrow('runnerScore.targetValues.critical.allocDisk'),
          this.configService.getOrThrow('runnerScore.targetValues.critical.startedBoxes'),
        ],
      },
    }
  }
}

/**
 * The message `getRandomAvailableRunner` raises when the candidate query comes
 * back empty. Exported because callers key retry semantics off exactly this
 * condition, and must not re-spell the string to recognise it.
 */
export const NO_AVAILABLE_RUNNERS = 'No available runners'
export { VOLUME_MOUNT_OPTIONS_CAPABILITY }
interface AvailabilityScoreParams {
  cpuLoadAverage: number
  cpuUsage: number
  memoryUsage: number
  diskUsage: number
  allocatedCpu: number
  allocatedMemoryGiB: number
  allocatedDiskGiB: number
  startedBoxes: number
  runnerCpu: number
  runnerMemoryGiB: number
  runnerDiskGiB: number
}

interface AvailabilityScoreConfig {
  availabilityThreshold: number
  weights: number[]
  penalty: {
    exponents: {
      cpu: number
      cpuLoadAvg: number
      memory: number
      disk: number
    }
    thresholds: {
      cpu: number
      cpuLoadAvg: number
      memory: number
      disk: number
    }
  }
  targetValues: {
    optimal: number[]
    critical: number[]
  }
}
