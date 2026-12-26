/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Inject, Injectable, Logger } from '@nestjs/common'
import { InjectRepository } from '@nestjs/typeorm'
import { Cron, CronExpression } from '@nestjs/schedule'
import { Between, DataSource, LessThan, MoreThan, Not, Repository } from 'typeorm'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { Counter, metrics } from '@opentelemetry/api'
import { Runner } from '../entities/runner.entity'
import { RunnerDiskExpansion } from '../entities/runner-disk-expansion.entity'
import { RunnerDiskUsageSample } from '../entities/runner-disk-usage-sample.entity'
import { RunnerState } from '../enums/runner-state.enum'
import { RunnerUnschedulableReason } from '../enums/runner-unschedulable-reason.enum'
import { RunnerDiskExpansionStatus } from '../enums/runner-disk-expansion-status.enum'
import { isDiskCapacityExpandable, RunnerDataDiskRef } from '../common/runner-data-disk-ref'
import { RedisLockProvider, withRedisLockLease } from '../common/redis-lock.provider'
import { TypedConfigService } from '../../config/typed-config.service'
import { LogExecution } from '../../common/decorators/log-execution.decorator'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'
import { RunnerEvents } from '../constants/runner-events'
import { RunnerUnschedulableUpdatedEvent } from '../events/runner-unschedulable-updated.event'
import { RunnerService } from './runner.service'
import {
  GcpDiskClient,
  GcpDiskClientLike,
  GcpDiskPerformanceFields,
  GcpDiskSnapshot,
  GcpDiskRateLimitedError,
  toExpansionClientError,
} from './gcp-disk-client'
import { runnerDiskConfig } from '../../config/configuration'
import {
  CONFIRMATION_ROUNDS,
  deviceReachedGiB,
  DiskReading,
  ExpansionDecision,
  freshReading,
  MINUTE_MS,
  RunnerDiskExpansionPolicy,
} from './runner-disk-expansion-policy'

export { CONFIRM_TOLERANCE_RATIO, deviceReachedGiB } from './runner-disk-expansion-policy'

/** Fixed behaviors, deliberately not configurable (misconfiguration surface). */
/** How long a GCP throttle rejection (RESOURCE_EXHAUSTED) keeps the runner out of new attempts. */
export const RATE_LIMIT_COOLDOWN_MS = 30 * 60 * 1000
/** Per round, cap on real or previewed requests; the rest wait for the next round. */
export const MAX_PATCHES_PER_ROUND = 20

/** Relative cap default multiplier: one default-ceiling generation per 100% growth. */
export const CAP_DEFAULT_MULTIPLIER = 2

const CRON_NAME = 'runner-disk-expansion'
/** The lease key serializing the round across API instances; exported for the integration spec. */
export const CRON_LEASE_KEY = 'runner-disk-expansion'
const CRON_LEASE_TTL_SECONDS = 60

/** Values of runner_disk_expansion.error that carry structural meaning. */
export const EXPANSION_ERROR = {
  RATE_LIMITED: 'rate_limited',
  NOT_ACCEPTED: 'not_accepted',
  UNCONFIRMED: 'unconfirmed',
} as const

let expansionCounter: Counter | undefined
function resultCounter(): Counter {
  return (expansionCounter ??= metrics.getMeter('').createCounter('runner_disk_expansion_total', {
    description: 'Runner data-disk expansion attempts by outcome',
  }))
}

let perfCeilingCounterValue: Counter | undefined
function perfCeilingCounter(): Counter {
  return (perfCeilingCounterValue ??= metrics.getMeter('').createCounter('runner_disk_perf_ceiling_total', {
    description: 'Runner data-disk performance targets clipped to the per-disk ceiling, by field',
  }))
}

type RunnerDiskSettings = ReturnType<typeof runnerDiskConfig>
type ExpansionSettings = RunnerDiskSettings['expansion']

/** The expansion cap, or undefined when neither config key is set — a configuration gap the caller must surface. */
export function resolveCapGiB(capGiB: number | undefined, expandLimitGiB: number | undefined): number | undefined {
  return capGiB ?? expandLimitGiB
}

/** Hyperdisk Balanced's ceiling per GCP docs (64 TiB); the relative cap default clamps to it. */
export const HYPERDISK_BALANCED_MAX_GIB = 65536

/**
 * Cap applied when neither RUNNER_DISK_EXPANSION_CAP_GIB nor the admission
 * expand limit is configured: twice the disk's baseline size, clamped to the
 * Hyperdisk ceiling, so RUNNER_DISK_EXPANSION_ENABLED alone turns the feature
 * on with a sane ceiling instead of a configuration-gap dead end. The
 * baseline is fixed — the size the disk had at its first expansion attempt —
 * not the live reported size, which would raise the cap with every confirmed
 * expansion and bound nothing.
 *
 * Undefined only for a nonsensical baseline (0 or less), which the uncapped
 * gauge then surfaces as the defensive counter it is. Note the scale mix:
 * fromGiB and the fallback report a filesystem total that sits ~2% below the
 * device (the same ext4 gap the confirm tolerance bridges), so "twice the
 * baseline" reads as roughly 1.9–2.05 times the device size. Accepted: it is
 * a cost ceiling, not an SLA.
 */
export function resolveEffectiveCapGiB(
  capGiB: number | undefined,
  expandLimitGiB: number | undefined,
  baselineGiB: number,
): number | undefined {
  const explicit = resolveCapGiB(capGiB, expandLimitGiB)
  if (explicit !== undefined) return explicit
  if (!Number.isFinite(baselineGiB) || baselineGiB <= 0) return undefined
  return Math.min(HYPERDISK_BALANCED_MAX_GIB, baselineGiB * CAP_DEFAULT_MULTIPLIER)
}

/**
 * GCP budgets provisioned-performance changes once per 4 hours per disk and
 * a rejected attempt also starts that cooldown, so the gate adds a margin:
 * without it a request landing right at the window edge would draw a 429 that
 * costs a full capacity round. Fixed behavior, not config — the window is a
 * GCP fact, not a tunable.
 */
export const PERFORMANCE_COOLDOWN_MS = 4 * 60 * 60 * 1000 + 10 * 60 * 1000

/**
 * Bounds the device size read (disks.get) so a hung read cannot stall
 * the round. The generated client's default Get config is a 600,000 ms
 * timeout with idempotent retries (SDK 7.9.0), runners are evaluated
 * sequentially, and the cron lease lasts 60s — one black-holed read would
 * delay every later runner's expansion and outlive the lease. 5 seconds is
 * far above a healthy read. On timeout the next cron round retries the
 * resize decision; a dry run can still log the policy's size-only target.
 */
export const BASELINE_READ_DEADLINE_MS = 5_000

/**
 * Races the promise against {@link BASELINE_READ_DEADLINE_MS}. The timeout
 * promise carries its own catch so a read that resolves in time never leaves
 * an unhandled rejection behind.
 */
function raceDeadline<T>(promise: Promise<T>): Promise<T> {
  let timer!: ReturnType<typeof setTimeout>
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(
      () => reject(new Error(`baseline read exceeded ${BASELINE_READ_DEADLINE_MS}ms`)),
      BASELINE_READ_DEADLINE_MS,
    )
    timer.unref?.()
  })
  timeout.catch(() => {})
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer))
}

/** Hyperdisk Balanced per-disk provisioned-performance ceilings (GCP docs). */
export const PERF_IOPS_PER_GIB_CEILING = 500
export const PERF_IOPS_CEILING = 160_000
export const PERF_THROUGHPUT_CEILING_MIBPS = 2_400

/**
 * The provisioned-performance decision for one PATCH. `iops`/`throughput`
 * carry int64-as-string values ready for the client, present only when the
 * clipped target differs from the disk's current value — a same-value field
 * is never sent. `ceilingFields` names the fields whose proportional target
 * was clipped to the ceiling (same-value clipped targets included: visibility
 * does not depend on sending); `ceilingHit` is true when that set is
 * non-empty.
 */
export interface DiskPerformanceTarget {
  iops?: string
  throughput?: string
  ceilingHit: boolean
  ceilingFields: Array<'iops' | 'throughput'>
}

/**
 * The expansion formula from the design (investigations/2026-11-13-runner-
 * data-disk-performance-scaling.md), complete: proportional targets at a
 * constant per-GiB slope from the disk's measured baseline, only-up, ceiling
 * clip (IOPS first, throughput ceiling derives from the clipped target IOPS),
 * and per-field changed-values-only sending.
 *
 * The baseline comes from `disks.get` in device scale — never the runner's
 * reported filesystem total, which sits ~2% below the device and would shift
 * every target invisibly. Any missing or non-positive input yields undefined:
 * a missing baseline is never guessed, the caller degrades to size-only.
 *
 * The floors (3,000 IOPS, MAX(140, P/256) throughput) have no branch here by
 * design: a valid baseline satisfies them (proportional scaling preserves the
 * throughput-to-IOPS ratio, and the infra ratios 1/15 and 1/12.4 exceed the
 * 1/256 coupling floor), and a manually broken baseline is GCP's rejection
 * plus the size-only convergence to handle, not a formula concern.
 */
export function performanceTarget(
  curIops: string | number | undefined,
  curTput: string | number | undefined,
  curSizeGb: string | number | undefined,
  newGiB: number,
): DiskPerformanceTarget | undefined {
  const baseline = (value: string | number | undefined): number | undefined => {
    const n = Number(value)
    return Number.isFinite(n) && n > 0 ? n : undefined
  }
  const iops = baseline(curIops)
  const tput = baseline(curTput)
  const size = baseline(curSizeGb)
  const sizeTarget = baseline(newGiB)
  if (iops === undefined || tput === undefined || size === undefined || sizeTarget === undefined) {
    return undefined
  }

  const iopsMax = Math.min(PERF_IOPS_PER_GIB_CEILING * newGiB, PERF_IOPS_CEILING)
  const iopsSlopeTarget = Math.round((iops / size) * newGiB)
  const iopsUpped = Math.max(iopsSlopeTarget, iops)
  const iopsTarget = Math.min(iopsUpped, iopsMax)

  // The coupling ceiling P/4 can be fractional (iopsTarget % 4 != 0) and the
  // wire field is int64: floor the bound so an in-ceiling clipped value is
  // always a legal integer. A fractional string like "937.5" would be
  // rejected outright and take the bundled capacity change down with it.
  const tputMax = Math.min(PERF_THROUGHPUT_CEILING_MIBPS, Math.floor(iopsTarget / 4))
  const tputSlopeTarget = Math.round((tput / size) * newGiB)
  const tputUpped = Math.max(tputSlopeTarget, tput)
  const tputTarget = Math.min(tputUpped, tputMax)

  const iopsClipped = iopsUpped > iopsMax
  const tputClipped = tputUpped > tputMax
  const ceilingFields = [...(iopsClipped ? (['iops'] as const) : []), ...(tputClipped ? (['throughput'] as const) : [])]
  return {
    ...(iopsTarget !== iops ? { iops: String(iopsTarget) } : {}),
    ...(tputTarget !== tput ? { throughput: String(tputTarget) } : {}),
    ceilingHit: iopsClipped || tputClipped,
    ceilingFields,
  }
}

/** Sample-bucket start: `now` truncated down to the sampling interval. */
export function sampleBucketAt(now: Date, intervalMinutes: number): Date {
  const ms = intervalMinutes * 60_000
  return new Date(Math.floor(now.getTime() / ms) * ms)
}

/**
 * Grows a runner's cloud data disk on persistent or urgent pressure.
 *
 * One cron round does, in order: resolve pending expansions (poll the zone
 * operation, confirm via the runner's reported diskGiB), then evaluate every
 * READY runner that reports a GCP disk: lift stale exhaustion marks, record a
 * usage sample, and where gates allow (no pending attempt, no rate-limit
 * cooldown, budget remaining, under the cap, policy requests growth) issue one
 * `disks.update` that carries the capacity change and — when the per-disk
 * performance cooldown (4h + margin, see PERFORMANCE_COOLDOWN_MS) allows and
 * the disk's measured baseline supports it — provisioned IOPS/throughput
 * scaled proportionally to the capacity growth, clipped to the per-disk
 * ceiling, same-value fields never sent
 * (investigations/2026-11-13-runner-data-disk-performance-scaling.md). Budget exhaustion or reaching the cap marks the runner
 * unschedulable as `disk_expand_exhausted` — unconditionally of the water
 * level, because a runner that cannot grow should take no new boxes; the mark
 * lifts itself once usage drops, budget frees up, and the cap has room again.
 * A single Redis lease keeps multiple API instances from running the round.
 *
 * Everything is dormant while RUNNER_DISK_EXPANSION_ENABLED is false:
 * no sampling, no marks, no GCP calls.
 */
@Injectable()
export class RunnerDiskExpansionService {
  private readonly logger = new Logger(RunnerDiskExpansionService.name)
  private readonly gaugeValues = { pending: 0, exhausted: 0, missingRef: 0, uncapped: 0 }

  constructor(
    @InjectRepository(RunnerDiskExpansion)
    private readonly expansions: Repository<RunnerDiskExpansion>,
    @InjectRepository(RunnerDiskUsageSample)
    private readonly samplesRepository: Repository<RunnerDiskUsageSample>,
    @InjectRepository(Runner)
    private readonly runnerRepository: Repository<Runner>,
    @Inject(GcpDiskClient)
    private readonly gcpDiskClient: GcpDiskClientLike,
    private readonly redisLockProvider: RedisLockProvider,
    private readonly configService: TypedConfigService,
    private readonly dataSource: DataSource,
    @Inject(EventEmitter2)
    private readonly eventEmitter: EventEmitter2,
    private readonly runnerService: RunnerService,
  ) {
    const meter = metrics.getMeter('')
    const gauge = (name: string, description: string, read: () => number) =>
      meter.createObservableGauge(name, { description }).addCallback((observation) => observation.observe(read()))
    gauge(
      'runner_disk_expansion_pending',
      'Runners with a data-disk expansion awaiting confirmation',
      () => this.gaugeValues.pending,
    )
    gauge(
      'runner_disk_expand_exhausted_runners',
      'Runners unschedulable because their data disk cannot grow further',
      () => this.gaugeValues.exhausted,
    )
    gauge(
      'runner_disk_missing_ref',
      'Ready runners reporting no data-disk identity (rollout gap on GCP stages; expected on AWS stages)',
      () => this.gaugeValues.missingRef,
    )
    gauge(
      'runner_disk_expansion_uncapped',
      'Runners skipped because expansion is on without any cap configured',
      () => this.gaugeValues.uncapped,
    )
  }

  @Cron(CronExpression.EVERY_MINUTE, { name: CRON_NAME, waitForCompletion: true })
  @LogExecution(CRON_NAME)
  @WithInstrumentation()
  async evaluateAndConfirm(): Promise<void> {
    if (!this.configService.getOrThrow('runnerDisk.expansion.enabled')) {
      return
    }
    const lease = await this.redisLockProvider.acquireLease(CRON_LEASE_KEY, CRON_LEASE_TTL_SECONDS)
    if (!lease) {
      return
    }

    await withRedisLockLease(lease, async (signal) => {
      const now = new Date()
      await this.confirmPendingExpansions(signal, now)
      await this.evaluateRunners(signal, now)
      await this.cleanupSamples(now)
      await this.refreshGauges()
    })
  }

  /** Resolution half of the round: drive every pending expansion to confirmed or failed. */
  private async confirmPendingExpansions(signal: AbortSignal, now: Date): Promise<void> {
    const confirmTimeoutMs = this.configService.getOrThrow('runnerDisk.expansion.confirmTimeoutMinutes') * 60_000
    const pendings = await this.expansions.find({ where: { status: RunnerDiskExpansionStatus.PENDING }, take: 100 })

    for (const row of pendings) {
      signal.throwIfAborted()
      try {
        // The deadline is checked before anything else and applies to every
        // pending attempt alike: an operation stuck RUNNING, a poll that keeps
        // throwing, a filesystem that never catches up, or an intent row that
        // never received its operation all close here, instead of parking the
        // row — and with it the runner's next request — forever.
        if (now.getTime() - row.requestedAt.getTime() > confirmTimeoutMs) {
          const expired = await this.runnerRepository.findOne({
            where: { id: row.runnerId },
            select: ['id', 'name', 'dataDiskRef'],
          })
          await this.closePending(row, RunnerDiskExpansionStatus.FAILED, EXPANSION_ERROR.UNCONFIRMED, now, expired)
          resultCounter().add(1, { result: EXPANSION_ERROR.UNCONFIRMED })
          continue
        }
        if (!row.operation) {
          // An intent row from initiate(): written before the cloud call, so
          // there is nothing to poll. The deadline above is its only exit;
          // until then the pending gate keeps the runner quiet.
          continue
        }
        const runner = await this.runnerRepository.findOne({
          where: { id: row.runnerId },
          select: ['id', 'name', 'diskGiB', 'dataDiskRef'],
        })
        if (!runner || !isDiskCapacityExpandable(runner.dataDiskRef)) {
          // Runner gone, or its disk identity changed under the pending
          // attempt: wait out the deadline rather than failing fast, the
          // identity may arrive with the next heartbeat. The deadline check
          // above closes the attempt when it elapses.
          continue
        }

        const op = await this.gcpDiskClient.getZoneOperation(runner.dataDiskRef, row.operation)
        if (op.status === 'DONE' && op.error) {
          // Zone capacity or quota failures surface here immediately, minutes
          // before any confirmation timeout would.
          await this.closePending(row, RunnerDiskExpansionStatus.FAILED, op.error, now, runner)
          resultCounter().add(1, { result: 'op_failed' })
        } else if (op.status === 'DONE') {
          if (deviceReachedGiB(runner.diskGiB, row.toGiB)) {
            await this.closePending(row, RunnerDiskExpansionStatus.CONFIRMED, null, now, runner)
            resultCounter().add(1, { result: 'confirmed' })
          }
        }
        // PENDING/RUNNING, or DONE while the filesystem has not caught up
        // within the deadline: leave it pending; the deadline check at the top
        // of a later round closes it.
      } catch (e) {
        // A failed zoneOperations.get is transient; the deadline above closes
        // the attempt if it persists, whether or not any poll ever succeeds.
        this.logger.warn(`Zone operation poll failed for runner ${row.runnerId}: ${errorMessage(e)}`, {
          'event.name': 'runner.disk_expansion',
          'runner.id': row.runnerId,
          'disk.operation': row.operation,
          'disk.expansion_result': 'poll_failed',
        })
      }
    }
  }

  private async closePending(
    row: RunnerDiskExpansion,
    status: RunnerDiskExpansionStatus,
    error: string | null,
    now: Date,
    runner?: Pick<Runner, 'id' | 'name' | 'dataDiskRef'> | null,
  ): Promise<void> {
    // Conditional on still-pending: the lease makes a concurrent writer
    // impossible, but the row may already be terminal if a previous round's
    // update raced a crash-restart.
    const result = await this.expansions.update(
      { id: row.id, status: RunnerDiskExpansionStatus.PENDING },
      {
        status,
        error,
        confirmedAt: status === RunnerDiskExpansionStatus.CONFIRMED ? now : row.confirmedAt,
      },
    )
    if (!result.affected) {
      return
    }
    const latencyMs = Math.round(now.getTime() - row.requestedAt.getTime())
    const attributes: Record<string, string | number | RunnerDiskExpansionStatus> = {
      'event.name': 'runner.disk_expansion',
      'runner.id': row.runnerId,
      'disk.from_gib': row.fromGiB,
      'disk.to_gib': row.toGiB,
      ...(row.operation ? { 'disk.operation': row.operation } : {}),
      'disk.expansion_result': status,
      'disk.expansion_latency_ms': latencyMs,
      ...(error ? { 'disk.expansion_error': error } : {}),
      ...(runner?.name ? { 'runner.name': runner.name } : {}),
      ...(runner?.dataDiskRef
        ? {
            'disk.name': runner.dataDiskRef.diskName,
            'disk.zone': runner.dataDiskRef.zone,
            'disk.project': runner.dataDiskRef.project,
          }
        : {}),
    }
    // A terminal failure is not ignorable: the failing alarm's log filter is
    // severity>=ERROR, and the operation-FAILED and never-confirmed closes are
    // that alarm's only notice for them. Confirmations stay informational.
    if (status === RunnerDiskExpansionStatus.FAILED) {
      this.logger.error(`Runner ${row.runnerId} data disk expansion failed: ${error}`, attributes)
    } else {
      this.logger.log(`Runner ${row.runnerId} data disk expansion ${status}`, attributes)
    }
  }

  /** Evaluation half of the round: sample, gate, and where allowed, grow. */
  private async evaluateRunners(signal: AbortSignal, now: Date): Promise<void> {
    const expansion = this.configService.getOrThrow('runnerDisk.expansion')
    const { expandLimitGiB } = this.configService.getOrThrow('runnerDisk')
    const policy = new RunnerDiskExpansionPolicy(expansion)

    const ready = await this.runnerRepository.find({ where: { state: RunnerState.READY } })
    this.gaugeValues.missingRef = ready.filter((r) => !isDiskCapacityExpandable(r.dataDiskRef)).length
    this.gaugeValues.uncapped = 0

    let requestsThisRound = 0
    for (const runner of ready) {
      signal.throwIfAborted()
      if (requestsThisRound >= MAX_PATCHES_PER_ROUND) {
        break
      }
      const dataDiskRef = runner.dataDiskRef
      if (!isDiskCapacityExpandable(dataDiskRef)) {
        continue
      }
      try {
        const requested = await this.evaluateRunner(runner, {
          expansion,
          expandLimitGiB,
          policy,
          now,
          dataDiskRef,
        })
        requestsThisRound += requested ? 1 : 0
      } catch (e) {
        this.logger.error(`Error evaluating data-disk expansion for runner ${runner.id}`, e)
      }
    }
  }

  /** Sample even when gated; persist this round before issuing its resize. */
  private async evaluateRunner(
    runner: Runner,
    ctx: {
      expansion: ExpansionSettings
      expandLimitGiB: number | undefined
      policy: RunnerDiskExpansionPolicy
      now: Date
      dataDiskRef: RunnerDataDiskRef
    },
  ): Promise<boolean> {
    const { expansion, expandLimitGiB, policy, now, dataDiskRef } = ctx
    const budgetWindowStart = new Date(now.getTime() - expansion.growthWindowHours * 3600_000)
    // Lift and cap gates share the effective cap: explicit cap, admission
    // limit, or the per-runner relative default anchored to the disk's first
    // attempt — never an undefined dead end.
    const cap = resolveEffectiveCapGiB(
      expansion.capGiB,
      expandLimitGiB,
      await this.capBaselineGiB(runner.id, runner.diskGiB),
    )

    // 0) Lift first, ahead of every skip: a recovered runner returns to the
    // pool as soon as usage, budget, and cap allow, even if this round will
    // not grow it for other reasons.
    if (runner.unschedulable && runner.unschedulableReason === RunnerUnschedulableReason.DISK_EXPAND_EXHAUSTED) {
      const budgetFree =
        (await this.expansions.count({
          where: { runnerId: runner.id, accepted: true, requestedAt: MoreThan(budgetWindowStart) },
        })) < expansion.maxExpansionsPerWindow
      const capHasRoom = cap !== undefined && !deviceReachedGiB(runner.diskGiB, cap)
      if (runner.currentDiskUsagePercentage < expansion.liftPercentage && budgetFree && capHasRoom) {
        await this.liftExhaustedMark(runner)
      }
    }

    const { provider, project, zone, diskName, diskType } = dataDiskRef
    const current: DiskReading = {
      roundMinute: Math.floor(now.getTime() / MINUTE_MS),
      observedAtMs: runner.diskMetricsAt?.getTime() ?? NaN,
      diskKey: JSON.stringify([provider, project, zone, diskName, diskType || 'hyperdisk_balanced']),
      capacityGiB: runner.diskGiB,
      usedGiB: runner.currentAllocatedDiskGiB,
    }
    // Older API writers change lastChecked without touching diskMetricsAt.
    const complete = current.observedAtMs === runner.lastChecked?.getTime()
    let evaluatedAt: Date | undefined
    let decision: ExpansionDecision
    try {
      if (
        !(await this.canExpand(runner, budgetWindowStart, cap, now, expansion.maxExpansionsPerWindow)) ||
        cap === undefined
      )
        return false
      if (!complete || !freshReading(current, Date.now())) return false
      const interval = expansion.sampleIntervalMinutes
      const since = new Date(now.getTime() - CONFIRMATION_ROUNDS * MINUTE_MS)
      const buckets = await this.samplesRepository.find({
        where: {
          runnerId: runner.id,
          bucketAt: Between(sampleBucketAt(since, interval), sampleBucketAt(now, interval)),
        },
        select: ['recent'],
        order: { bucketAt: 'ASC' },
      })
      const previous = buckets.flatMap((bucket) => bucket.recent ?? [])
      evaluatedAt = new Date()
      decision = policy.decide({ current, previous, nowMs: evaluatedAt.getTime(), capGiB: cap })
    } finally {
      const sampledAt = evaluatedAt?.getTime() ?? Date.now()
      await this.upsertSample(runner, now, complete && freshReading(current, sampledAt) ? current : undefined)
    }
    if (decision.action === 'hold') return false

    return this.initiate(runner, dataDiskRef, decision.toGiB, now, expansion.dryRun, {
      'disk.used_gib': current.usedGiB,
      'disk.free_gib': current.capacityGiB - current.usedGiB,
      'disk.usage_percent': runner.currentDiskUsagePercentage,
      'disk.evaluated_at': evaluatedAt.toISOString(),
      'disk.heartbeat_at': new Date(current.observedAtMs).toISOString(),
      'disk.heartbeat_age_ms': evaluatedAt.getTime() - current.observedAtMs,
      'disk.readings': JSON.stringify(decision.readings.map((p) => [p.roundMinute, p.observedAtMs, p.usedGiB])),
      'disk.trigger_threshold_gib': decision.threshold,
      'disk.trigger_reason': decision.reason,
      'disk.step_gib': decision.step,
      'disk.cap_gib': cap,
      'disk.trigger_percent': expansion.triggerPercentage,
      'disk.headroom_floor_gib': expansion.headroomFloorGiB,
      'disk.step_percent': expansion.stepPercentage,
      'disk.growth_window_hours': expansion.growthWindowHours,
      'disk.sample_interval_min': expansion.sampleIntervalMinutes,
      'disk.sample_retention_hours': expansion.sampleRetentionHours,
    })
  }

  private async canExpand(
    runner: Runner,
    budgetWindowStart: Date,
    cap: number | undefined,
    now: Date,
    maxExpansionsPerWindow: number,
  ): Promise<boolean> {
    // 2) A pending attempt owns the next word: no new request until it resolves.
    if (await this.expansions.exist({ where: { runnerId: runner.id, status: RunnerDiskExpansionStatus.PENDING } })) {
      return false
    }
    // A recent GCP throttle rejection keeps the runner quiet for the cooldown.
    const cooldownStart = new Date(now.getTime() - RATE_LIMIT_COOLDOWN_MS)
    if (
      await this.expansions.exist({
        where: { runnerId: runner.id, error: EXPANSION_ERROR.RATE_LIMITED, requestedAt: MoreThan(cooldownStart) },
      })
    ) {
      return false
    }

    // 3) Budget: locally counted accepted attempts inside the trailing window.
    const accepted = await this.expansions.count({
      where: { runnerId: runner.id, accepted: true, requestedAt: MoreThan(budgetWindowStart) },
    })
    if (accepted >= maxExpansionsPerWindow) {
      await this.markExhausted(runner, 'budget exhausted')
      return false
    }

    // 4) Cap: the effective cap resolves to the relative default when unset,
    // so this branch is defensive — a nonsensical diskGiB (0 or less from a
    // broken healthcheck) is the only way in, and the gauge counts it.
    if (cap === undefined) {
      this.gaugeValues.uncapped += 1
      return false
    }
    if (deviceReachedGiB(runner.diskGiB, cap)) {
      await this.markExhausted(runner, `cap ${cap}GiB reached`)
      return false
    }

    return true
  }

  /**
   * The relative-default cap's fixed anchor: the fromGiB of the runner's
   * first expansion attempt (MIN over the rows — fromGiB never decreases,
   * disk sizes do not shrink), falling back to the current reported size
   * before the first attempt. Computed from the live reported size instead,
   * the default cap would rise with every confirmed expansion and stop
   * bounding anything.
   */
  private async capBaselineGiB(runnerId: string, fallbackGiB: number): Promise<number> {
    const row = await this.expansions
      .createQueryBuilder('expansion')
      .select('MIN(expansion.fromGiB)', 'min')
      .where('expansion.runnerId = :runnerId', { runnerId })
      .getRawOne()
    const min = row?.min
    return min === null || min === undefined ? fallbackGiB : Number(min)
  }

  private async initiate(
    runner: Runner,
    ref: RunnerDataDiskRef,
    toGiB: number,
    now: Date,
    dryRun: boolean,
    decision: Record<string, string | number>,
  ): Promise<boolean> {
    // A preview must never own a pending slot or start a cooldown.
    if (dryRun) {
      const performance = await this.resolvePerformanceFields(runner, ref, toGiB, now, 'dryRun')
      this.logRequest(runner, ref, toGiB, decision, performance.attributes, null)
      return true
    }

    // A legacy runner can report root filesystem usage alongside the name
    // of an unattached disk. Never raise the policy target to fit that disk.
    const disk = await this.readDiskSnapshot(runner, ref)
    if (!disk) return false
    if (toGiB <= Number(disk.sizeGb)) {
      this.logger.debug(
        `Runner ${runner.id} target ${toGiB}GiB is not larger than disk ${ref.diskName} (${disk.sizeGb}GiB); skipping this round`,
        expansionLogBase(runner, ref),
      )
      return false
    }

    // The intent row lands before the resize. It is what keeps a later
    // round from re-requesting this resize while one is in flight (the
    // pending gate reads it), and it separates persistence failures from
    // cloud failures: an insert failure here propagates as itself instead of
    // being classified as a GCP rejection. A crash between the insert and
    // the GCP call leaves a pending row without an operation; the confirm
    // timeout closes that as unconfirmed.
    const inserted = await this.expansions.insert({
      runnerId: runner.id,
      fromGiB: runner.diskGiB,
      toGiB,
      accepted: false,
      operation: null,
      status: RunnerDiskExpansionStatus.PENDING,
      error: null,
      requestedAt: now,
      confirmedAt: null,
    })
    const rowId = inserted.identifiers[0].id as string
    const performance = await this.resolvePerformanceFields(runner, ref, toGiB, now, disk)
    let operation: string
    try {
      ;({ operation } = performance?.fields
        ? await this.gcpDiskClient.resizeDisk(ref, toGiB, performance.fields)
        : await this.gcpDiskClient.resizeDisk(ref, toGiB))
    } catch (e) {
      // Only cloud-side failures land here; persistence failures propagate
      // unclassified.
      const mapped = toExpansionClientError(e)
      const rateLimited = mapped instanceof GcpDiskRateLimitedError
      // A performance-carrying rejection is credited to the performance
      // budget: performanceUpdated already opens the 4h performance cooldown,
      // and recording rate_limited here would also freeze capacity for the
      // whole rate-limit cooldown — the design promises capacity is never
      // blocked by performance state. The 429 signal cannot tell which budget
      // tripped, so if the throttle was actually capacity-caused, the next
      // round's size-only attempt hits it again and records its own
      // rate_limited then; the ambiguity costs at most one extra attempt.
      const errorKey = rateLimited && !performance?.fields ? EXPANSION_ERROR.RATE_LIMITED : EXPANSION_ERROR.NOT_ACCEPTED
      // Both exits mark performanceUpdated when the PATCH actually carried
      // performance fields: GCP budgets performance changes once per 4h per
      // disk and a rejected attempt also starts that cooldown, so the next
      // round converges to capacity-only and no every-minute 400/429 retry
      // loop can form.
      await this.expansions.update(rowId, {
        status: RunnerDiskExpansionStatus.FAILED,
        error: errorKey,
        ...(performance?.fields && { performanceUpdated: true }),
      })
      resultCounter().add(1, { result: errorKey })
      this.logger.error(`Runner ${runner.id} data disk resize to ${toGiB}GiB rejected: ${errorMessage(mapped)}`, {
        ...expansionLogBase(runner, ref),
        'disk.from_gib': runner.diskGiB,
        'disk.to_gib': toGiB,
        'disk.expansion_result': errorKey,
        ...decision,
        ...performance?.attributes,
      })
      return true
    }
    await this.expansions.update(rowId, {
      accepted: true,
      operation,
      ...(performance?.fields && { performanceUpdated: true }),
    })
    this.logRequest(runner, ref, toGiB, decision, performance.attributes, operation)
    return true
  }

  private async readDiskSnapshot(runner: Runner, ref: RunnerDataDiskRef): Promise<GcpDiskSnapshot | null> {
    let snapshot: GcpDiskSnapshot
    try {
      snapshot = await raceDeadline(this.gcpDiskClient.getDisk(ref))
    } catch (e) {
      this.logger.warn(
        `Runner ${runner.id} device size read failed, skipping expansion this round: ${errorMessage(e)}`,
        {
          ...expansionLogBase(runner, ref),
          'disk.expansion_result': 'device_read_failed',
        },
      )
      return null
    }
    const sizeGb = Number(snapshot.sizeGb)
    if (!Number.isFinite(sizeGb) || sizeGb <= 0) {
      this.logger.warn(`Runner ${runner.id} disk snapshot lacks a usable device size, skipping expansion this round`, {
        ...expansionLogBase(runner, ref),
        'disk.expansion_result': 'device_size_missing',
        'disk.perf_baseline_size_gib': String(snapshot.sizeGb ?? ''),
      })
      return null
    }
    return snapshot
  }

  private logRequest(
    runner: Runner,
    ref: RunnerDataDiskRef,
    toGiB: number,
    decision: Record<string, string | number>,
    performance: Record<string, string | number>,
    operation: string | null,
  ): void {
    const dryRun = operation === null
    this.logger.log(`${dryRun ? '[DRYRUN] ' : ''}Runner ${runner.id} data disk expansion requested`, {
      ...expansionLogBase(runner, ref, dryRun),
      'disk.operation': operation ?? 'DRYRUN',
      'disk.from_gib': runner.diskGiB,
      'disk.to_gib': toGiB,
      'disk.expansion_result': 'requested',
      ...decision,
      ...performance,
    })
  }

  /**
   * The performance fields this PATCH carries, or undefined for size-only.
   *
   * The cooldown gate runs first: a performance change is budgeted once per
   * 4h per disk and a rejected attempt also starts the cooldown, so one
   * (runnerId, requestedAt) query over performanceUpdated rows answers it.
   * Live resizes reuse the device snapshot. Dry runs read the baseline
   * only when performance can change and fall back to a size-only preview.
   * Both fields flat relative to the disk's current values also yields
   * size-only: sending a same-value field is unreliable (the sibling size
   * field has proof GCP 400s on "must be larger") and at minimum burns a 4h
   * cooldown for nothing.
   */
  private async resolvePerformanceFields(
    runner: Runner,
    ref: RunnerDataDiskRef,
    toGiB: number,
    now: Date,
    source: GcpDiskSnapshot | 'dryRun',
  ): Promise<{ fields: GcpDiskPerformanceFields | undefined; attributes: Record<string, string | number> }> {
    const dryRun = source === 'dryRun'
    const cooldownStart = new Date(now.getTime() - PERFORMANCE_COOLDOWN_MS)
    let perfCooldownActive = false
    try {
      perfCooldownActive = await this.expansions.exist({
        where: { runnerId: runner.id, performanceUpdated: true, requestedAt: MoreThan(cooldownStart) },
      })
    } catch (e) {
      // A transient DB failure in this gate must not park the capacity
      // expansion in the 10-minute unconfirmed lot: degrade to size-only —
      // performance lags at most one 4h window; capacity never waits.
      this.logger.warn(
        `Runner ${runner.id} performance cooldown gate query failed, expanding size only: ${errorMessage(e)}`,
        {
          ...expansionLogBase(runner, ref, dryRun),
          'disk.expansion_result': 'perf_gate_query_failed',
        },
      )
      return { fields: undefined, attributes: {} }
    }
    if (perfCooldownActive) {
      return { fields: undefined, attributes: {} }
    }

    let disk: GcpDiskSnapshot
    try {
      disk = dryRun ? await raceDeadline(this.gcpDiskClient.getDisk(ref)) : source
    } catch (e) {
      this.logger.warn(`Runner ${runner.id} disk read failed, expanding size only: ${errorMessage(e)}`, {
        ...expansionLogBase(runner, ref, dryRun),
        'disk.expansion_result': 'perf_read_failed',
      })
      return { fields: undefined, attributes: {} }
    }
    const target = performanceTarget(disk.provisionedIops, disk.provisionedThroughput, disk.sizeGb, toGiB)
    if (!target) {
      // The snapshot exists but lacks provisioned values (legacy disks,
      // non-hyperdisk types): performance can never ride until a baseline
      // appears, and a silent size-only would be indistinguishable from the
      // cooldown window in the requested logs.
      this.logger.warn(`Runner ${runner.id} disk snapshot lacks provisioned performance values, expanding size only`, {
        ...expansionLogBase(runner, ref, dryRun),
        'disk.expansion_result': 'perf_baseline_missing',
        'disk.perf_baseline_size_gib': String(disk.sizeGb ?? ''),
      })
      return { fields: undefined, attributes: {} }
    }

    if (!dryRun) {
      for (const field of target.ceilingFields) {
        perfCeilingCounter().add(1, { field })
      }
    }
    if (target.ceilingHit) {
      this.logger.warn(`Runner ${runner.id} data-disk performance target clipped to the per-disk ceiling`, {
        ...expansionLogBase(runner, ref, dryRun),
        'disk.expansion_result': 'perf_ceiling',
        'disk.perf_ceiling_fields': target.ceilingFields.join(','),
        'disk.perf_baseline_size_gib': String(disk.sizeGb ?? ''),
        'disk.perf_baseline_iops': String(disk.provisionedIops ?? ''),
        'disk.perf_baseline_throughput': String(disk.provisionedThroughput ?? ''),
        'disk.to_gib': toGiB,
      })
    }
    const fields: GcpDiskPerformanceFields = {}
    if (target.iops !== undefined) fields.iops = target.iops
    if (target.throughput !== undefined) fields.throughput = target.throughput
    return {
      fields: fields.iops !== undefined || fields.throughput !== undefined ? fields : undefined,
      attributes: {
        'disk.perf_from_iops': String(disk.provisionedIops),
        'disk.perf_from_throughput': String(disk.provisionedThroughput),
        'disk.perf_from_size_gib': String(disk.sizeGb),
        ...(target.iops !== undefined ? { 'disk.perf_to_iops': target.iops } : {}),
        ...(target.throughput !== undefined ? { 'disk.perf_to_throughput': target.throughput } : {}),
      },
    }
  }

  private async upsertSample(runner: Runner, now: Date, point?: DiskReading): Promise<void> {
    const intervalMinutes = this.configService.getOrThrow('runnerDisk.expansion.sampleIntervalMinutes')
    const bucketAt = sampleBucketAt(now, intervalMinutes)
    // The raw upsert is the whole point: TypeORM's upsert() cannot express
    // GREATEST(), and read-then-write would lose the max under the (rare)
    // concurrent round another instance runs before taking the lease.
    await this.dataSource.query(
      `INSERT INTO "runner_disk_usage_sample" AS bucket ("runnerId", "bucketAt", "usedGiB", "capacityGiB", recent)
       VALUES ($1, $2, $3, $4, $5::jsonb)
       ON CONFLICT ("runnerId", "bucketAt") DO UPDATE
       SET "usedGiB" = GREATEST(bucket."usedGiB", EXCLUDED."usedGiB"),
           "capacityGiB" = EXCLUDED."capacityGiB",
           recent = CASE
             WHEN EXCLUDED.recent IS NULL THEN bucket.recent
             WHEN bucket.recent IS NULL THEN EXCLUDED.recent
             WHEN bucket.recent -> -1 -> 'roundMinute' >= EXCLUDED.recent -> 0 -> 'roundMinute' THEN bucket.recent
             WHEN bucket.recent -> -1 -> 'diskKey' <> EXCLUDED.recent -> 0 -> 'diskKey'
               OR bucket.recent -> -1 -> 'capacityGiB' <> EXCLUDED.recent -> 0 -> 'capacityGiB' THEN EXCLUDED.recent
             WHEN jsonb_array_length(bucket.recent) >= $6 THEN (bucket.recent - 0) || EXCLUDED.recent
             ELSE bucket.recent || EXCLUDED.recent
           END`,
      [
        runner.id,
        bucketAt,
        runner.currentAllocatedDiskGiB,
        runner.diskGiB,
        point ? JSON.stringify([point]) : null,
        CONFIRMATION_ROUNDS,
      ],
    )
  }

  private async cleanupSamples(now: Date): Promise<void> {
    const retentionHours = this.configService.getOrThrow('runnerDisk.expansion.sampleRetentionHours')
    await this.samplesRepository.delete({ bucketAt: LessThan(new Date(now.getTime() - retentionHours * 3600_000)) })
  }

  private async refreshGauges(): Promise<void> {
    this.gaugeValues.pending = await this.expansions.count({ where: { status: RunnerDiskExpansionStatus.PENDING } })
    this.gaugeValues.exhausted = await this.runnerRepository.count({
      where: { unschedulableReason: RunnerUnschedulableReason.DISK_EXPAND_EXHAUSTED },
    })
  }

  /**
   * Marks the runner unschedulable as disk_expand_exhausted. Unconditional on
   * the water level (a runner that cannot grow should take no new boxes), but
   * never over another mark: the conditional update only lands when the runner
   * is currently schedulable, so operator and disk-pressure marks stay theirs.
   */
  private async markExhausted(runner: Runner, reason: string): Promise<void> {
    const result = await this.runnerRepository.update(
      { id: runner.id, unschedulable: false, state: Not(RunnerState.DECOMMISSIONED) },
      { unschedulable: true, unschedulableReason: RunnerUnschedulableReason.DISK_EXPAND_EXHAUSTED },
    )
    if (!result.affected) {
      return
    }
    this.logger.warn(`Runner ${runner.id} marked unschedulable (disk_expand_exhausted): ${reason}`, {
      ...expansionLogBase(runner, runner.dataDiskRef),
      'disk.expansion_result': 'exhausted',
      'runner.unschedulable_reason': reason,
    })
    // update() bypasses the entity subscriber that normally invalidates the
    // runner lookup cache and emits notifications; the emit is done by the
    // callers above, the cache flush here — through RunnerService so the
    // process-local snapshot and the shared query cache drop together.
    this.runnerService.invalidateRunnerCache(runner.id)
    const marked = Object.assign(Object.create(Runner.prototype) as Runner, runner, {
      unschedulable: true,
      unschedulableReason: RunnerUnschedulableReason.DISK_EXPAND_EXHAUSTED,
    })
    this.eventEmitter.emit(RunnerEvents.UNSCHEDULABLE_UPDATED, new RunnerUnschedulableUpdatedEvent(marked, false, true))
  }

  /**
   * Lifts this controller's own mark only. The conditional update keys on the
   * reason being disk_expand_exhausted, so operator and disk-pressure marks
   * are never touched.
   */
  private async liftExhaustedMark(runner: Runner): Promise<void> {
    const result = await this.runnerRepository.update(
      { id: runner.id, unschedulableReason: RunnerUnschedulableReason.DISK_EXPAND_EXHAUSTED },
      { unschedulable: false, unschedulableReason: null },
    )
    if (!result.affected) {
      return
    }
    this.logger.log(`Runner ${runner.id} disk_expand_exhausted mark lifted`, {
      ...expansionLogBase(runner, runner.dataDiskRef),
      'disk.expansion_result': 'recovered',
    })
    this.runnerService.invalidateRunnerCache(runner.id)
    const lifted = Object.assign(Object.create(Runner.prototype) as Runner, runner, {
      unschedulable: false,
      unschedulableReason: null,
    })
    this.eventEmitter.emit(RunnerEvents.UNSCHEDULABLE_UPDATED, new RunnerUnschedulableUpdatedEvent(lifted, true, false))
  }
}

/**
 * The identity block shared by every expansion log: the event name, the
 * runner (host), and the disk identity — so a line traces to the host and the
 * exact GCP resource without opening the row.
 */
function expansionLogBase(
  runner: Pick<Runner, 'id' | 'name'>,
  ref?: Pick<RunnerDataDiskRef, 'project' | 'zone' | 'diskName'> | null,
  dryRun = false,
): Record<string, string | boolean> {
  return {
    'event.name': 'runner.disk_expansion',
    'runner.id': runner.id,
    'runner.name': runner.name,
    ...(dryRun && { 'disk.dry_run': true }),
    ...(ref ? { 'disk.name': ref.diskName, 'disk.zone': ref.zone, 'disk.project': ref.project } : {}),
  }
}

function errorMessage(e: unknown): string {
  return e instanceof Error ? e.message : String(e)
}
