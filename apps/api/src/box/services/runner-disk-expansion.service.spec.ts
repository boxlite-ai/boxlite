/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Logger } from '@nestjs/common'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { GoogleError } from 'google-gax'
import { DataSource } from 'typeorm'
import { Runner } from '../entities/runner.entity'
import { RunnerDiskExpansion } from '../entities/runner-disk-expansion.entity'
import { RunnerDiskUsageSample } from '../entities/runner-disk-usage-sample.entity'
import { RunnerState } from '../enums/runner-state.enum'
import { RunnerUnschedulableReason } from '../enums/runner-unschedulable-reason.enum'
import { RunnerDiskExpansionStatus } from '../enums/runner-disk-expansion-status.enum'
import { RunnerDataDiskRef } from '../common/runner-data-disk-ref'
import { RedisLockProvider } from '../common/redis-lock.provider'
import { RunnerService } from './runner.service'
import { metrics, type Meter } from '@opentelemetry/api'
import { TypedConfigService } from '../../config/typed-config.service'
import {
  BASELINE_READ_DEADLINE_MS,
  CONFIRM_TOLERANCE_RATIO,
  EXPANSION_ERROR,
  HYPERDISK_BALANCED_MAX_GIB,
  MAX_PATCHES_PER_ROUND,
  RunnerDiskExpansionService,
  performanceTarget,
  resolveCapGiB,
  resolveEffectiveCapGiB,
  sampleBucketAt,
} from './runner-disk-expansion.service'
import { GcpDiskClientLike, GcpDiskSnapshot, GcpZoneOperation } from './gcp-disk-client'
import { runnerDiskConfig } from '../../config/configuration'

const ref: RunnerDataDiskRef = { provider: 'gcp', project: 'proj', zone: 'z1', diskName: 'disk-1' }

describe('water-level planning functions', () => {
  it('resolveCapGiB prefers the expansion cap, then the admission limit, then reports none', () => {
    expect(resolveCapGiB(4096, 2048)).toBe(4096)
    expect(resolveCapGiB(undefined, 2048)).toBe(2048)
    expect(resolveCapGiB(undefined, undefined)).toBeUndefined()
  })

  it('resolveEffectiveCapGiB prefers explicit caps, then defaults to twice the baseline size', () => {
    // Explicit cap and admission limit keep their precedence over the default.
    expect(resolveEffectiveCapGiB(4096, 2048, 200)).toBe(4096)
    expect(resolveEffectiveCapGiB(undefined, 2048, 200)).toBe(2048)
    // No explicit cap: twice the fixed baseline.
    expect(resolveEffectiveCapGiB(undefined, undefined, 200)).toBe(400)
    // Clamped to the Hyperdisk ceiling for large disks.
    expect(resolveEffectiveCapGiB(undefined, undefined, 100_000)).toBe(HYPERDISK_BALANCED_MAX_GIB)
    // A nonsensical disk size yields no cap — the uncapped gauge's only way in.
    expect(resolveEffectiveCapGiB(undefined, undefined, 0)).toBeUndefined()
    expect(resolveEffectiveCapGiB(undefined, undefined, -5)).toBeUndefined()
  })

  it('sampleBucketAt truncates down to the interval', () => {
    expect(sampleBucketAt(new Date('2026-11-09T12:17:31Z'), 10)).toEqual(new Date('2026-11-09T12:10:00Z'))
    expect(sampleBucketAt(new Date('2026-11-09T12:00:00Z'), 10)).toEqual(new Date('2026-11-09T12:00:00Z'))
  })
})

/** Unit harness: every repository/client call is scripted, decisions asserted. */
function makeService(opts: {
  expansion?: Record<string, unknown>
  expandLimitGiB?: number
  readyRunners?: Runner[]
  pendingExpansions?: RunnerDiskExpansion[]
  zoneOperation?: GcpZoneOperation
  acceptedCount?: number
  hasPending?: boolean
  hasRecentRateLimit?: boolean
  hasRecentPerformance?: boolean
  /** The disks.get answer; defaults to a 200 GiB device matching the default runner. */
  diskSnapshot?: GcpDiskSnapshot
  /** When set, getDisk rejects with this error. */
  getDiskError?: Error
  /** When set, getDisk never settles: the deadline must win the race. */
  diskReadNeverResolves?: boolean
  /** When set, the performance-cooldown gate query rejects with this error. */
  perfGateQueryError?: Error
  /** When set, resizeDisk rejects with this error (mapped through toExpansionClientError). */
  resizeError?: Error
  samples?: RunnerDiskUsageSample[]
  acquireLease?: boolean
  /** The MIN(fromGiB) the cap-baseline query reports; null (default) means no attempts yet. */
  minFromGiB?: number | null
}) {
  const expansion = {
    ...runnerDiskConfig({ RUNNER_DISK_EXPANSION_ENABLED: 'true' }).expansion,
    capGiB: 4096,
    ...opts.expansion,
  }
  const values: Record<string, unknown> = {
    runnerDisk: { expandLimitGiB: opts.expandLimitGiB },
    'runnerDisk.expansion': expansion,
    'runnerDisk.expansion.enabled': expansion.enabled,
    'runnerDisk.expansion.sampleIntervalMinutes': expansion.sampleIntervalMinutes,
    'runnerDisk.expansion.sampleRetentionHours': expansion.sampleRetentionHours,
    'runnerDisk.expansion.confirmTimeoutMinutes': expansion.confirmTimeoutMinutes,
  }
  const configService = { getOrThrow: (key: string) => values[key] } as unknown as TypedConfigService

  const baselineQuery = {
    select: jest.fn().mockReturnThis(),
    where: jest.fn().mockReturnThis(),
    getRawOne: jest.fn(async () => ({ min: opts.minFromGiB === undefined ? null : opts.minFromGiB })),
  }
  const expansions = {
    find: jest.fn(async () => opts.pendingExpansions ?? []),
    count: jest.fn(async () => opts.acceptedCount ?? 0),
    exist: jest.fn(async (criteria: { where: Partial<RunnerDiskExpansion> }) => {
      const where = criteria.where as Record<string, unknown>
      if (opts.perfGateQueryError && where.performanceUpdated === true) throw opts.perfGateQueryError
      if (where.status === RunnerDiskExpansionStatus.PENDING) return opts.hasPending ?? false
      if (where.performanceUpdated === true) return opts.hasRecentPerformance ?? false
      return opts.hasRecentRateLimit ?? false
    }),
    insert: jest.fn(async () => ({ identifiers: [{ id: 'inserted-row' }], generatedMaps: [], raw: [] })),
    update: jest.fn(async () => ({ affected: 1, raw: [], generatedMaps: [] })),
    createQueryBuilder: jest.fn(() => baselineQuery),
  }

  const samplesRepository = {
    find: jest.fn(async () => opts.samples ?? []),
    delete: jest.fn(),
  }

  const runnerRepository = {
    find: jest.fn(async () => opts.readyRunners ?? [gcpRunner()]),
    findOne: jest.fn(async () => opts.readyRunners?.[0] ?? null),
    count: jest.fn(async () => 0),
    update: jest.fn(async () => ({ affected: 1, raw: [], generatedMaps: [] })),
  }

  const gcpDiskClient: GcpDiskClientLike = {
    resizeDisk: opts.resizeError
      ? jest.fn(() => Promise.reject(opts.resizeError))
      : jest.fn(async () => ({ operation: 'op-1' })),
    getDisk: opts.diskReadNeverResolves
      ? jest.fn(() => new Promise<never>(() => {}))
      : opts.getDiskError
        ? jest.fn(() => Promise.reject(opts.getDiskError))
        // A real disks.get always carries the device size, and the drift
        // guard reads it every round: the default snapshot matches the
        // default runner's 200 GiB disk. Tests that exercise the missing
        // size pass diskSnapshot: {} explicitly.
        : jest.fn(async () => opts.diskSnapshot ?? { sizeGb: '200' }),
    getZoneOperation: jest.fn(async () => opts.zoneOperation ?? { status: 'PENDING' as const }),
  }

  const lease = { signal: new AbortController().signal, release: jest.fn() }
  const redisLockProvider = {
    acquireLease: jest.fn(async () => (opts.acquireLease === false ? null : lease)),
  } as unknown as RedisLockProvider

  const dataSource = { query: jest.fn(), queryResultCache: undefined } as unknown as DataSource
  const eventEmitter = { emit: jest.fn() } as unknown as EventEmitter2
  const runnerService = { invalidateRunnerCache: jest.fn() } as unknown as RunnerService

  const service = new RunnerDiskExpansionService(
    expansions as never,
    samplesRepository as never,
    runnerRepository as never,
    gcpDiskClient,
    redisLockProvider,
    configService,
    dataSource,
    eventEmitter,
    runnerService,
  )
  return {
    service,
    dataSource,
    expansions,
    samplesRepository,
    runnerRepository,
    gcpDiskClient,
    redisLockProvider,
    eventEmitter,
    runnerService,
  }
}

function gcpRunner(overrides: Partial<Runner> = {}): Runner {
  const runner = new Runner({
    region: 'us',
    name: 'runner-1',
    apiKey: 'key',
    apiVersion: '2',
    cpu: 8,
    memoryGiB: 32,
    diskGiB: 200,
  })
  runner.id = '11111111-1111-4111-8111-111111111111'
  runner.state = RunnerState.READY
  runner.availabilityScore = 100
  // 10 GiB free on a 200 GiB disk: immediately critical.
  runner.currentAllocatedDiskGiB = 190
  runner.currentDiskUsagePercentage = 95
  runner.dataDiskRef = { ...ref }
  runner.lastChecked = new Date()
  runner.diskMetricsAt = overrides.lastChecked ?? runner.lastChecked
  Object.assign(runner, overrides)
  return runner
}

describe('performanceTarget', () => {
  it('scales both fields at the measured slope, nothing clipped', () => {
    expect(performanceTarget('3600', '240', '200', 300)).toEqual({
      iops: '5400',
      throughput: '360',
      ceilingHit: false,
      ceilingFields: [],
    })
  })

  it('accepts numeric baseline values from the gRPC-typed snapshot identically', () => {
    expect(performanceTarget(3600, 240, 200, 300)).toEqual({
      iops: '5400',
      throughput: '360',
      ceilingHit: false,
      ceilingFields: [],
    })
  })

  it('rounds each field independently', () => {
    expect(performanceTarget('3601', '241', '200', 300)).toMatchObject({ iops: '5402', throughput: '362' })
  })

  it('drops same-value fields in a degenerate ratio<1 round', () => {
    expect(performanceTarget('3600', '240', 300, 250)).toEqual({
      ceilingHit: false,
      ceilingFields: [],
    })
  })

  it('clips IOPS to the flat ceiling when the slope target outgrows it', () => {
    expect(performanceTarget('99000', '200', '200', 400)).toEqual({
      iops: '160000',
      throughput: '400',
      ceilingHit: true,
      ceilingFields: ['iops'],
    })
  })

  it('drops same-value fields already parked on the ceiling', () => {
    expect(performanceTarget('160000', '2400', '320', 400)).toEqual({
      ceilingHit: true,
      ceilingFields: ['iops', 'throughput'],
    })
  })

  it('clips throughput at the P/4 coupling ceiling to an integer', () => {
    // iopsTarget=3750 puts the coupling ceiling at 937.5; a fractional wire
    // value would be rejected by the int64 field and drag the bundled
    // capacity change down with it, so the bound is floored to 937.
    expect(performanceTarget('3000', '750', '200', 250)).toEqual({
      iops: '3750',
      throughput: '937',
      ceilingHit: true,
      ceilingFields: ['throughput'],
    })
  })

  it('clips IOPS at the per-GiB ceiling when the flat ceiling is not binding', () => {
    // slope 600/GiB × 220 = 132000 vs per-GiB bound 500×220 = 110000 < 160000:
    // the per-GiB bound is the one that clips.
    expect(performanceTarget('120000', '100', '200', 220)).toEqual({
      iops: '110000',
      throughput: '110',
      ceilingHit: true,
      ceilingFields: ['iops'],
    })
  })

  it('pulls a boosted baseline down to the new ceiling and still sends the repair value', () => {
    // curIops 160000 > iopsMax(100 GiB) = 50000: max-before-min keeps the
    // field sent at the lowered legal value — the anti-deadlock repair path.
    expect(performanceTarget('160000', '2400', '320', 100)).toEqual({
      iops: '50000',
      ceilingHit: true,
      ceilingFields: ['iops'],
    })
  })

  it('returns undefined on any missing or non-positive baseline input', () => {
    expect(performanceTarget(undefined, '240', '200', 300)).toBeUndefined()
    expect(performanceTarget('3600', undefined, '200', 300)).toBeUndefined()
    expect(performanceTarget('3600', '240', undefined, 300)).toBeUndefined()
    expect(performanceTarget('3600', '240', '0', 300)).toBeUndefined()
    expect(performanceTarget('-5', '240', '200', 300)).toBeUndefined()
  })
})

describe('runner disk expansion decision logs', () => {
  const round = new Date('2026-11-09T12:00:00Z')

  beforeEach(() => {
    jest.useFakeTimers({ now: round })
  })

  afterEach(() => {
    jest.restoreAllMocks()
    jest.useRealTimers()
  })

  it('previews the same capacity and performance request without writing an attempt or resizing', async () => {
    const log = jest.spyOn(Logger.prototype, 'log').mockImplementation(() => {})
    const diskSnapshot = { sizeGb: '200', provisionedIops: '3600', provisionedThroughput: '240' }
    const live = makeService({ diskSnapshot })
    const preview = makeService({ diskSnapshot, expansion: { dryRun: true } })
    await live.service.evaluateAndConfirm()
    await preview.service.evaluateAndConfirm()

    expect(live.gcpDiskClient.resizeDisk).toHaveBeenCalledWith(ref, 250, { iops: '4500', throughput: '300' })
    expect(preview.gcpDiskClient.getDisk).toHaveBeenCalledWith(ref)
    expect(preview.gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
    expect(preview.expansions.insert).not.toHaveBeenCalled()
    expect(preview.expansions.update).not.toHaveBeenCalled()
    expect(preview.dataSource.query).toHaveBeenCalledTimes(1)
    expect(log).toHaveBeenCalledTimes(2)
    const [message, attributes] = log.mock.calls[0]
    expect(attributes).not.toHaveProperty(['disk.dry_run'])
    expect(log.mock.calls[1][0]).toBe(`[DRYRUN] ${message}`)
    expect(log.mock.calls[1][1]).toEqual({ ...attributes, 'disk.dry_run': true, 'disk.operation': 'DRYRUN' })
  })

  it('marks the performance fallback and still previews a size-only request on a failed read', async () => {
    const log = jest.spyOn(Logger.prototype, 'log').mockImplementation(() => {})
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => {})
    const { service, gcpDiskClient, expansions } = makeService({
      expansion: { dryRun: true },
      getDiskError: new Error('read failed'),
    })
    await service.evaluateAndConfirm()
    expect(warn.mock.calls[0][1]).toMatchObject({ 'disk.dry_run': true, 'disk.expansion_result': 'perf_read_failed' })
    expect(log.mock.calls[0][1]).toMatchObject({
      'disk.dry_run': true,
      'disk.expansion_result': 'requested',
      'disk.to_gib': 250,
    })
    expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
    expect(expansions.insert).not.toHaveBeenCalled()
  })

  it('limits previews per round without sending any PATCHes', async () => {
    const log = jest.spyOn(Logger.prototype, 'log').mockImplementation(() => {})
    const { service, gcpDiskClient } = makeService({
      readyRunners: Array.from({ length: MAX_PATCHES_PER_ROUND + 1 }, (_, i) => gcpRunner({ id: `runner-${i}` })),
      hasRecentPerformance: true,
      expansion: { dryRun: true },
    })
    await service.evaluateAndConfirm()
    expect(log).toHaveBeenCalledTimes(MAX_PATCHES_PER_ROUND)
    expect(gcpDiskClient.getDisk).not.toHaveBeenCalled()
    expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
  })

  it.each([
    ['requested', undefined],
    ['not_accepted', new Error('rejected')],
    [
      'rate_limited',
      GoogleError.parseHttpError({ error: { code: 429, message: 'rate', status: 'RESOURCE_EXHAUSTED' } }),
    ],
  ] as const)('preserves the two measured intervals and evaluation inputs on %s', async (result, resizeError) => {
    const log = jest.spyOn(Logger.prototype, 'log').mockImplementation(() => {})
    const error = jest.spyOn(Logger.prototype, 'error').mockImplementation(() => {})
    const runner = gcpRunner({
      currentAllocatedDiskGiB: 140,
      currentDiskUsagePercentage: 70.25,
      lastChecked: new Date('2026-11-09T12:00:01.250Z'),
    })
    const minute = round.getTime() / 60_000
    const recent = [121, 132].map((usedGiB, i) => ({
      roundMinute: minute + i - 2,
      observedAtMs: runner.lastChecked.getTime() + (i - 2) * 60_000,
      usedGiB,
      capacityGiB: 200,
      diskKey: JSON.stringify(['gcp', 'proj', 'z1', 'disk-1', 'hyperdisk_balanced']),
    }))
    const samples = [Object.assign(new RunnerDiskUsageSample(), { recent })]
    const { service, samplesRepository, gcpDiskClient, expansions } = makeService({
      readyRunners: [runner],
      samples,
      expansion: { triggerPercentage: 15, stepPercentage: 22, headroomFloorGiB: 12, growthWindowHours: 3 },
      hasRecentPerformance: true,
      resizeError,
    })
    jest.setSystemTime(new Date('2026-11-09T12:00:02Z'))
    samplesRepository.find.mockImplementationOnce(async () => {
      jest.setSystemTime(new Date('2026-11-09T12:00:03Z'))
      return samples
    })
    expansions.update.mockImplementationOnce(async () => {
      jest.setSystemTime(new Date('2026-11-09T12:00:08Z'))
      return { affected: 1, raw: [], generatedMaps: [] }
    })

    await service.evaluateAndConfirm()

    expect(samplesRepository.find).toHaveBeenCalledTimes(1)
    expect(gcpDiskClient.getDisk).not.toHaveBeenCalled()
    expect(gcpDiskClient.resizeDisk).toHaveBeenCalledTimes(1)
    expect(gcpDiskClient.resizeDisk).toHaveBeenCalledWith(ref, 244)
    expect(log.mock.calls.length + error.mock.calls.length).toBe(1)
    const attributes = (resizeError ? error : log).mock.calls[0][1]
    expect(attributes).toMatchObject({
      'event.name': 'runner.disk_expansion',
      'runner.id': runner.id,
      'runner.name': runner.name,
      'disk.expansion_result': result,
      'disk.from_gib': 200,
      'disk.to_gib': 244,
      'disk.used_gib': 140,
      'disk.free_gib': 60,
      'disk.usage_percent': 70.25,
      'disk.evaluated_at': '2026-11-09T12:00:03.000Z',
      'disk.heartbeat_at': '2026-11-09T12:00:01.250Z',
      'disk.heartbeat_age_ms': 1750,
      'disk.readings': JSON.stringify([
        [minute - 2, round.getTime() - 118750, 121],
        [minute - 1, round.getTime() - 58750, 132],
        [minute, round.getTime() + 1250, 140],
      ]),
      'disk.trigger_threshold_gib': 8 * (8 + 1750 / 60_000),
      'disk.trigger_reason': 'deadline',
      'disk.step_gib': 44,
      'disk.cap_gib': 4096,
      'disk.trigger_percent': 15,
      'disk.headroom_floor_gib': 12,
      'disk.step_percent': 22,
      'disk.growth_window_hours': 3,
      'disk.sample_interval_min': 10,
      'disk.sample_retention_hours': 48,
    })
  })

  it.each([20, 10])(
    'logs the uncapped step for a critical resize at trigger percentage %d',
    async (triggerPercentage) => {
      const log = jest.spyOn(Logger.prototype, 'log').mockImplementation(() => {})
      const { service, gcpDiskClient } = makeService({
        readyRunners: [gcpRunner({ currentAllocatedDiskGiB: 190 })],
        expansion: { triggerPercentage, capGiB: undefined },
        minFromGiB: 116.25,
        hasRecentPerformance: true,
      })

      await service.evaluateAndConfirm()

      expect(gcpDiskClient.resizeDisk).toHaveBeenCalledWith(ref, 233)
      expect(log).toHaveBeenCalledTimes(1)
      const attributes = log.mock.calls[0][1]
      expect(attributes).toMatchObject({
        'disk.from_gib': 200,
        'disk.free_gib': 10,
        'disk.trigger_reason': 'critical',
        'disk.trigger_threshold_gib': triggerPercentage,
        'disk.step_gib': 50,
        'disk.cap_gib': 232.5,
        'disk.to_gib': 233,
      })
      for (const key of [
        'growth_start_at',
        'growth_start_gib',
        'growth_end_at',
        'growth_end_gib',
        'growth_gib',
        'safety_factor',
      ]) {
        expect(attributes).not.toHaveProperty([`disk.${key}`])
      }
    },
  )

  it('does not issue or log a request at the exact threshold', async () => {
    const log = jest.spyOn(Logger.prototype, 'log')
    const { service, gcpDiskClient } = makeService({ readyRunners: [gcpRunner({ currentAllocatedDiskGiB: 160 })] })
    await service.evaluateAndConfirm()
    expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
    expect(log).not.toHaveBeenCalled()
  })
})

describe('RunnerDiskExpansionService round', () => {
  it.each([false, true])('stays dormant while disabled, dryRun=%s', async (dryRun) => {
    const { service, expansions, redisLockProvider } = makeService({ expansion: { enabled: false, dryRun } })

    await service.evaluateAndConfirm()

    expect(expansions.find).not.toHaveBeenCalled()
    expect(redisLockProvider.acquireLease).not.toHaveBeenCalled()
  })

  it('does nothing without the lease', async () => {
    const { service, expansions } = makeService({ acquireLease: false })

    await service.evaluateAndConfirm()

    expect(expansions.find).not.toHaveBeenCalled()
  })

  it('grows a runner below the water level and records the pending attempt', async () => {
    const { service, expansions, gcpDiskClient } = makeService({})

    await service.evaluateAndConfirm()

    expect(gcpDiskClient.resizeDisk).toHaveBeenCalledWith(ref, 250)
    // The intent row lands before the cloud call and carries no operation yet;
    // the accepted update follows a successful resize.
    expect(expansions.insert).toHaveBeenCalledWith(
      expect.objectContaining({
        runnerId: '11111111-1111-4111-8111-111111111111',
        fromGiB: 200,
        toGiB: 250,
        accepted: false,
        operation: null,
        status: RunnerDiskExpansionStatus.PENDING,
      }),
    )
    expect(expansions.update).toHaveBeenCalledWith('inserted-row', { accepted: true, operation: 'op-1' })
  })

  it('leaves a runner alone above the water level', async () => {
    const runner = gcpRunner({ currentAllocatedDiskGiB: 100 }) // 100 free > 40
    const { service, gcpDiskClient } = makeService({ readyRunners: [runner] })

    await service.evaluateAndConfirm()

    expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
  })

  it('skips runners without a usable disk identity', async () => {
    const runner = gcpRunner({ dataDiskRef: null })
    const { service, gcpDiskClient } = makeService({ readyRunners: [runner] })

    await service.evaluateAndConfirm()

    expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
  })

  it('holds back while an attempt is pending', async () => {
    const { service, gcpDiskClient } = makeService({ hasPending: true })

    await service.evaluateAndConfirm()

    expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
  })

  it('holds back during the throttle cooldown', async () => {
    const { service, gcpDiskClient } = makeService({ hasRecentRateLimit: true })

    await service.evaluateAndConfirm()

    expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
  })

  describe('size drift guard', () => {
    it('warns once per drift episode and counts every round of it', async () => {
      const counterAdd = jest.fn()
      const meterSpy = jest.spyOn(metrics, 'getMeter').mockReturnValue({
        createCounter: () => ({ add: counterAdd }),
        createObservableGauge: () => ({ addCallback: () => {} }),
        // The round runs under WithInstrumentation, which asks for a histogram
        // on first use; a stub without one breaks the round when this test
        // runs alone (name-pattern filtering).
        createHistogram: () => ({ record: () => {} }),
      } as unknown as Meter)
      const warnSpy = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => {})
      const runner = gcpRunner({ diskGiB: 99.2, currentAllocatedDiskGiB: 89.2 })
      const { service } = makeService({
        readyRunners: [runner],
        diskSnapshot: { sizeGb: '200' },
      })

      await service.evaluateAndConfirm()
      await service.evaluateAndConfirm()

      expect(warnSpy).toHaveBeenCalledTimes(1)
      expect(warnSpy).toHaveBeenCalledWith(
        expect.stringContaining('does not match device size'),
        expect.objectContaining({
          'disk.expansion_result': 'size_drift',
          'disk.reported_capacity_gib': 99.2,
          'disk.device_size_gib': 200,
          'disk.to_gib': 124,
        }),
      )
      expect(counterAdd).toHaveBeenCalledWith(1, { result: 'size_drift' })
      expect(counterAdd).toHaveBeenCalledTimes(2) // one tick per round, warn only once
      meterSpy.mockRestore()
      warnSpy.mockRestore()
    })

    it('never PATCHes a target not larger than the device (99.2 reported on 200)', async () => {
      // The legacy-host shape from the incident: root-filesystem metrics
      // (99.2 GiB) sized a request against an unattached 200 GiB disk.
      const runner = gcpRunner({ diskGiB: 99.2, currentAllocatedDiskGiB: 89.2 }) // 10 GiB free, below the line
      const { service, gcpDiskClient, expansions } = makeService({
        readyRunners: [runner],
        diskSnapshot: { sizeGb: '200' },
      })

      await service.evaluateAndConfirm()

      // ceil(99.2 * 1.25) = 124: the exact request GCP rejected, must not reach it.
      expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
      // No PATCH, no ledger row: the every-minute not_accepted storm is gone.
      expect(expansions.insert).not.toHaveBeenCalled()
    })

    it('stays quiet across rounds without retrying the withheld target', async () => {
      const runner = gcpRunner({ diskGiB: 99.2, currentAllocatedDiskGiB: 89.2 })
      const { service, gcpDiskClient, expansions } = makeService({
        readyRunners: [runner],
        diskSnapshot: { sizeGb: '200' },
      })

      await service.evaluateAndConfirm()
      await service.evaluateAndConfirm()

      expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
      expect(expansions.insert).not.toHaveBeenCalled()
    })

    it('does not false-positive on the ext4 overhead gap', async () => {
      // A healthy 200 GiB device reports ~195.8 GiB of filesystem: the step
      // (25% of capacity) clears the device comfortably, so the guard must
      // not mistake normal overhead for drift.
      const runner = gcpRunner({ diskGiB: 195.8, currentAllocatedDiskGiB: 185.8 })
      const { service, gcpDiskClient } = makeService({
        readyRunners: [runner],
        diskSnapshot: { sizeGb: '200' },
      })

      await service.evaluateAndConfirm()

      expect(gcpDiskClient.resizeDisk).toHaveBeenCalledWith(ref, 245)
    })
  })

  describe('budget', () => {
    it('marks unschedulable once the window budget is spent', async () => {
      const runner = gcpRunner()
      const { service, runnerRepository, gcpDiskClient } = makeService({ readyRunners: [runner], acceptedCount: 2 })

      await service.evaluateAndConfirm()

      expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
      expect(runnerRepository.update).toHaveBeenCalledWith(
        { id: runner.id, unschedulable: false, state: expect.anything() },
        { unschedulable: true, unschedulableReason: RunnerUnschedulableReason.DISK_EXPAND_EXHAUSTED },
      )
    })

    it('lifts the mark once usage drops, budget frees up and the cap has room', async () => {
      const runner = gcpRunner({
        unschedulable: true,
        unschedulableReason: RunnerUnschedulableReason.DISK_EXPAND_EXHAUSTED,
        currentDiskUsagePercentage: 50,
        currentAllocatedDiskGiB: 100, // recovered: 100 free, no new growth needed
      })
      const { service, runnerRepository, gcpDiskClient, runnerService } = makeService({
        readyRunners: [runner],
        acceptedCount: 0,
      })

      await service.evaluateAndConfirm()

      // Lift keys on the reason being ours, so an operator's boolean-only
      // mark (reason NULL) is never touched by this controller.
      expect(runnerRepository.update).toHaveBeenCalledWith(
        { id: runner.id, unschedulableReason: RunnerUnschedulableReason.DISK_EXPAND_EXHAUSTED },
        { unschedulable: false, unschedulableReason: null },
      )
      expect(runnerService.invalidateRunnerCache).toHaveBeenCalledWith(runner.id)
      // The lifted runner is back in the pool and, having plenty of free
      // space, is not resized this round.
      expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
    })

    it('does not lift while usage stays above the lift line', async () => {
      const runner = gcpRunner({
        unschedulable: true,
        unschedulableReason: RunnerUnschedulableReason.DISK_EXPAND_EXHAUSTED,
        currentDiskUsagePercentage: 80,
      })
      const { service, runnerRepository } = makeService({ readyRunners: [runner], acceptedCount: 0 })

      await service.evaluateAndConfirm()

      expect(runnerRepository.update).not.toHaveBeenCalledWith(
        expect.objectContaining({ unschedulableReason: RunnerUnschedulableReason.DISK_EXPAND_EXHAUSTED }),
        expect.objectContaining({ unschedulable: false }),
      )
    })
  })

  describe('cap', () => {
    it('falls back to twice the disk size when no cap is configured', async () => {
      const { service, gcpDiskClient, expansions } = makeService({ expansion: { capGiB: undefined } })

      await service.evaluateAndConfirm()

      // Default ceiling = 2 × baseline 200 = 400 (no attempts yet, so the
      // baseline is the current size); the natural step (250) fits under it.
      expect(gcpDiskClient.resizeDisk).toHaveBeenCalledWith(ref, 250)
      expect(expansions.update).toHaveBeenCalledWith('inserted-row', { accepted: true, operation: 'op-1' })
      expect((service as unknown as { gaugeValues: { uncapped: number } }).gaugeValues.uncapped).toBe(0)
    })

    it('anchors the default cap to the first attempt, not the grown size', async () => {
      // The first attempt grew the disk toward 200 GiB and the filesystem now
      // reports 380. A cap recomputed from the live size would be 760 and let
      // growth double forever in generations; anchored to the first attempt
      // it stays 400, and the next request clamps to exactly that ceiling.
      const runner = gcpRunner({ diskGiB: 380, currentAllocatedDiskGiB: 370 })
      const { service, gcpDiskClient } = makeService({
        readyRunners: [runner],
        expansion: { capGiB: undefined },
        minFromGiB: 200,
      })

      await service.evaluateAndConfirm()

      expect(gcpDiskClient.resizeDisk).toHaveBeenCalledWith(ref, 400)
    })

    it('skips and gauges only for a nonsensical disk size', async () => {
      const runner = gcpRunner({ diskGiB: 0 })
      const { service, gcpDiskClient } = makeService({ readyRunners: [runner], expansion: { capGiB: undefined } })

      await service.evaluateAndConfirm()

      expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
      expect((service as unknown as { gaugeValues: { uncapped: number } }).gaugeValues.uncapped).toBe(1)
    })

    it('marks unschedulable at the cap and never resizes past it', async () => {
      const runner = gcpRunner()
      const { service, runnerRepository, gcpDiskClient } = makeService({
        readyRunners: [runner],
        expansion: { capGiB: 200 },
      })

      await service.evaluateAndConfirm()

      expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
      expect(runnerRepository.update).toHaveBeenCalledWith(
        { id: runner.id, unschedulable: false, state: expect.anything() },
        { unschedulable: true, unschedulableReason: RunnerUnschedulableReason.DISK_EXPAND_EXHAUSTED },
      )
    })

    it('marks exhausted when the filesystem sits within the ext4-overhead zone of the cap', async () => {
      // Device 200 parked on cap 200 reports ~195.8 (0.979): a raw
      // comparison would leave the gate open and re-request the device's
      // current size — a GCP 400 — every round instead of marking exhausted.
      const runner = gcpRunner({ diskGiB: 200 * 0.979 })
      const { service, runnerRepository, gcpDiskClient, runnerService } = makeService({
        readyRunners: [runner],
        expansion: { capGiB: 200 },
      })

      await service.evaluateAndConfirm()

      expect(runnerRepository.update).toHaveBeenCalledWith(
        { id: runner.id, unschedulable: false, state: expect.anything() },
        { unschedulable: true, unschedulableReason: RunnerUnschedulableReason.DISK_EXPAND_EXHAUSTED },
      )
      expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
      // The controller writes outside the entity subscriber, so the process-local
      // snapshot and the shared query cache must drop through RunnerService.
      expect(runnerService.invalidateRunnerCache).toHaveBeenCalledWith(runner.id)
    })

    it('holds the exhausted mark while the filesystem sits within the overhead zone of the cap', async () => {
      // The lift gate shares the tolerance: a device parked on the cap must
      // not be lifted back into the pool just because its filesystem reads
      // ~2% low, only for the next round to re-mark it.
      const runner = gcpRunner({
        unschedulable: true,
        unschedulableReason: RunnerUnschedulableReason.DISK_EXPAND_EXHAUSTED,
        diskGiB: 200 * 0.979,
        currentDiskUsagePercentage: 50,
        currentAllocatedDiskGiB: 100,
      })
      const { service, runnerRepository } = makeService({
        readyRunners: [runner],
        expansion: { capGiB: 200 },
      })

      await service.evaluateAndConfirm()

      expect(runnerRepository.update).not.toHaveBeenCalledWith(
        { id: runner.id, unschedulableReason: RunnerUnschedulableReason.DISK_EXPAND_EXHAUSTED },
        { unschedulable: false, unschedulableReason: null },
      )
    })

    it('falls back to the admission expandLimit as the cap', async () => {
      const runner = gcpRunner()
      // resolveCapGiB(undefined, 240) = 240: capacity 200 under it, so the
      // natural 250 clamps to 240 — the two cap keys resolve as one chain.
      const { service, gcpDiskClient } = makeService({
        readyRunners: [runner],
        expansion: { capGiB: undefined },
        expandLimitGiB: 240,
      })

      await service.evaluateAndConfirm()

      expect(gcpDiskClient.resizeDisk).toHaveBeenCalledWith(ref, 240)
    })
  })

  it('stops issuing PATCHes after the per-round limit', async () => {
    const runners = Array.from({ length: MAX_PATCHES_PER_ROUND + 5 }, (_, i) =>
      gcpRunner({ id: `runner-${i}`, dataDiskRef: { ...ref, diskName: `disk-${i}` } }),
    )
    const { service, gcpDiskClient } = makeService({ readyRunners: runners })

    await service.evaluateAndConfirm()

    expect(gcpDiskClient.resizeDisk).toHaveBeenCalledTimes(MAX_PATCHES_PER_ROUND)
  })

  it('does not record intent or call GCP if the sample write fails', async () => {
    const { service, dataSource, gcpDiskClient, expansions } = makeService({})
    jest.mocked(dataSource.query).mockRejectedValueOnce(new Error('sample unavailable'))
    await service.evaluateAndConfirm()
    expect(dataSource.query).toHaveBeenCalledTimes(1)
    expect(expansions.insert).not.toHaveBeenCalled()
    expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
  })

  it.each([{ hasPending: true }, { hasRecentRateLimit: true }, { acceptedCount: 2 }])(
    'samples a gated round without reading history: %j',
    async (opts) => {
      const { service, dataSource, samplesRepository, gcpDiskClient } = makeService(opts)
      await service.evaluateAndConfirm()
      expect(samplesRepository.find).not.toHaveBeenCalled()
      const parameters = jest.mocked(dataSource.query).mock.calls[0]?.[1]
      if (!parameters) throw new Error('Expected query parameters for the disk usage sample')
      expect(JSON.parse(parameters[4])).toMatchObject([{ usedGiB: 190, capacityGiB: 200 }])
      expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
    },
  )

  it('skips the historical query when an old writer has invalidated the timestamp', async () => {
    const runner = gcpRunner({ diskMetricsAt: new Date(Date.now() - 1000) })
    const { service, samplesRepository, gcpDiskClient } = makeService({ readyRunners: [runner] })
    await service.evaluateAndConfirm()
    expect(samplesRepository.find).not.toHaveBeenCalled()
    expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
  })

  describe('resize failures', () => {
    it('records a rate-limited rejection on the intent row and does not spend the budget', async () => {
      const { service, expansions, gcpDiskClient } = makeService({})
      // Rejected lazily: an eagerly-created rejected promise can surface as an
      // unhandled rejection before the service awaits it. The rejection shape
      // is the one google-gax's REST fallback actually produces: GoogleError
      // with a gRPC status (RESOURCE_EXHAUSTED), not a raw HTTP code.
      ;(gcpDiskClient.resizeDisk as jest.Mock).mockImplementationOnce(() =>
        Promise.reject(
          GoogleError.parseHttpError({
            error: {
              code: 429,
              errors: [
                { domain: 'global', message: 'Quota exceeded for requests per minute', reason: 'rateLimitExceeded' },
              ],
              message: 'Quota exceeded for requests per minute',
              status: 'RESOURCE_EXHAUSTED',
            },
          }),
        ),
      )

      await service.evaluateAndConfirm()

      // The intent row was written first, then closed on this runner as a
      // cloud-side rejection; `accepted` stays false, so the budget is intact.
      expect(expansions.insert).toHaveBeenCalledWith(
        expect.objectContaining({ accepted: false, status: RunnerDiskExpansionStatus.PENDING, operation: null }),
      )
      expect(expansions.update).toHaveBeenCalledWith(
        'inserted-row',
        expect.objectContaining({ status: RunnerDiskExpansionStatus.FAILED, error: EXPANSION_ERROR.RATE_LIMITED }),
      )
    })

    it('records any other rejection as not accepted', async () => {
      const { service, expansions, gcpDiskClient } = makeService({})
      ;(gcpDiskClient.resizeDisk as jest.Mock).mockImplementationOnce(() =>
        Promise.reject(GoogleError.parseHttpError({ error: { code: 404, message: 'disk not found' } })),
      )

      await service.evaluateAndConfirm()

      expect(expansions.update).toHaveBeenCalledWith(
        'inserted-row',
        expect.objectContaining({ status: RunnerDiskExpansionStatus.FAILED, error: EXPANSION_ERROR.NOT_ACCEPTED }),
      )
    })

    it('records a genuine request-validation 400 as not accepted, not rate limited', async () => {
      // HTTP 400 surfaces as gRPC INVALID_ARGUMENT (3): a real validation
      // rejection (for example "new size must be larger") that must open no
      // cooldown. Only the throttle signal (RESOURCE_EXHAUSTED) does.
      const { service, expansions, gcpDiskClient } = makeService({})
      ;(gcpDiskClient.resizeDisk as jest.Mock).mockImplementationOnce(() =>
        Promise.reject(GoogleError.parseHttpError({ error: { code: 400, message: 'New size must be larger' } })),
      )

      await service.evaluateAndConfirm()

      expect(expansions.update).toHaveBeenCalledWith(
        'inserted-row',
        expect.objectContaining({ status: RunnerDiskExpansionStatus.FAILED, error: EXPANSION_ERROR.NOT_ACCEPTED }),
      )
    })

    it('does not classify a persistence failure as a GCP rejection', async () => {
      // The intent-row insert failing means no request was ever issued: the
      // cloud client must not have been called, and nothing may be recorded
      // as not_accepted or rate_limited.
      const { service, expansions, gcpDiskClient } = makeService({})
      ;(expansions.insert as jest.Mock).mockRejectedValueOnce(new Error('db down'))

      await service.evaluateAndConfirm()

      expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
      expect(expansions.insert).toHaveBeenCalledTimes(1)
      expect(expansions.update).not.toHaveBeenCalled()
    })

    it('survives a lost accepted-update after a successful resize', async () => {
      // GCP accepted and grew the disk, but writing accepted=true back failed.
      // The round must not crash and must not label the accepted resize a
      // rejection; the intent row stays pending without an operation and the
      // confirm timeout closes it as unconfirmed on a later round.
      const { service, expansions, gcpDiskClient } = makeService({})
      ;(expansions.update as jest.Mock).mockRejectedValueOnce(new Error('db down'))

      await service.evaluateAndConfirm()

      expect(gcpDiskClient.resizeDisk).toHaveBeenCalledTimes(1)
      expect(expansions.insert).toHaveBeenCalledTimes(1)
      expect(expansions.update).toHaveBeenCalledTimes(1)
    })
  })

  describe('confirmation', () => {
    const pendingRow = () =>
      ({
        id: 'row-1',
        runnerId: '11111111-1111-4111-8111-111111111111',
        fromGiB: 200,
        toGiB: 250,
        accepted: true,
        operation: 'op-1',
        status: RunnerDiskExpansionStatus.PENDING,
        error: null,
        requestedAt: new Date(Date.now() - 2 * 60_000),
        confirmedAt: null,
      }) as RunnerDiskExpansion

    it.each([false, true])('confirms real requests after filesystem growth, dryRun=%s', async (dryRun) => {
      // 0.979 sits between the 0.975 tolerance and 1.0 — the measured ext4
      // overhead zone. A confirmation that only passed on exact equality
      // would flag every real resize as unconfirmed.
      const runner = gcpRunner({ diskGiB: 250 * 0.979 })
      const { service, expansions } = makeService({
        expansion: { dryRun },
        readyRunners: [runner],
        pendingExpansions: [pendingRow()],
        zoneOperation: { status: 'DONE' },
      })

      await service.evaluateAndConfirm()

      expect(expansions.update).toHaveBeenCalledWith(
        { id: 'row-1', status: RunnerDiskExpansionStatus.PENDING },
        expect.objectContaining({ status: RunnerDiskExpansionStatus.CONFIRMED, confirmedAt: expect.any(Date) }),
      )
    })

    it('fails immediately when the zone operation failed', async () => {
      const { service, expansions } = makeService({
        readyRunners: [gcpRunner()],
        pendingExpansions: [pendingRow()],
        zoneOperation: { status: 'DONE', error: 'ZONE_CAPACITY: no room' },
      })

      await service.evaluateAndConfirm()

      expect(expansions.update).toHaveBeenCalledWith(
        { id: 'row-1', status: RunnerDiskExpansionStatus.PENDING },
        expect.objectContaining({ status: RunnerDiskExpansionStatus.FAILED, error: 'ZONE_CAPACITY: no room' }),
      )
    })

    it('fails as unconfirmed past the confirm timeout even when the operation is done', async () => {
      const row = pendingRow()
      row.requestedAt = new Date(Date.now() - 11 * 60_000)
      const runner = gcpRunner({ diskGiB: 200 }) // never grew
      const { service, expansions } = makeService({
        readyRunners: [runner],
        pendingExpansions: [row],
        zoneOperation: { status: 'DONE' },
      })

      await service.evaluateAndConfirm()

      expect(expansions.update).toHaveBeenCalledWith(
        { id: 'row-1', status: RunnerDiskExpansionStatus.PENDING },
        expect.objectContaining({ status: RunnerDiskExpansionStatus.FAILED, error: EXPANSION_ERROR.UNCONFIRMED }),
      )
    })

    it('logs terminal failures at error severity and confirmations at info', async () => {
      // The failing alarm's log filter is severity>=ERROR, and this close-out
      // is that alarm's only notice for the two failure modes it must report
      // (operation FAILED, never confirmed). Logging them at info would leave
      // the alarm silent exactly when it matters. confirmed stays informational.
      const errorSpy = jest.spyOn(Logger.prototype, 'error')
      const logSpy = jest.spyOn(Logger.prototype, 'log')

      // unconfirmed: op DONE but the filesystem never grew, past the timeout.
      const row = pendingRow()
      row.requestedAt = new Date(Date.now() - 11 * 60_000)
      const failed = makeService({
        readyRunners: [gcpRunner({ diskGiB: 200 })],
        pendingExpansions: [row],
        zoneOperation: { status: 'DONE' },
      })
      await failed.service.evaluateAndConfirm()

      // confirmed: op DONE and the runner reports the grown size.
      const confirmed = makeService({
        readyRunners: [gcpRunner({ diskGiB: 250 * 0.979 })],
        pendingExpansions: [pendingRow()],
        zoneOperation: { status: 'DONE' },
      })
      await confirmed.service.evaluateAndConfirm()

      expect(errorSpy).toHaveBeenCalledWith(
        expect.stringContaining('failed'),
        expect.objectContaining({ 'event.name': 'runner.disk_expansion' }),
      )
      expect(logSpy).toHaveBeenCalledWith(
        expect.stringContaining('confirmed'),
        expect.objectContaining({ 'event.name': 'runner.disk_expansion' }),
      )

      errorSpy.mockRestore()
      logSpy.mockRestore()
    })

    it('leaves in-flight operations pending', async () => {
      const { service, expansions } = makeService({
        readyRunners: [gcpRunner()],
        pendingExpansions: [pendingRow()],
        zoneOperation: { status: 'RUNNING' },
      })

      await service.evaluateAndConfirm()

      // The evaluation half of this round issues an accepted-update for the
      // resize it makes; scope the assertion to the pending row's close.
      expect(expansions.update).not.toHaveBeenCalledWith(
        { id: 'row-1', status: RunnerDiskExpansionStatus.PENDING },
        expect.anything(),
      )
    })

    it('closes an attempt stuck RUNNING past the confirm timeout', async () => {
      // A zone operation may stay RUNNING well past its expected lifetime;
      // the deadline is the only thing keeping the runner's next request
      // unblocked.
      const row = pendingRow()
      row.requestedAt = new Date(Date.now() - 11 * 60_000)
      const { service, expansions } = makeService({
        readyRunners: [gcpRunner()],
        pendingExpansions: [row],
        zoneOperation: { status: 'RUNNING' },
      })

      await service.evaluateAndConfirm()

      expect(expansions.update).toHaveBeenCalledWith(
        { id: 'row-1', status: RunnerDiskExpansionStatus.PENDING },
        expect.objectContaining({ status: RunnerDiskExpansionStatus.FAILED, error: EXPANSION_ERROR.UNCONFIRMED }),
      )
    })

    it('closes an attempt past the confirm timeout even when every poll fails', async () => {
      // Persistent poll failures must not park the row: the deadline closes it
      // the same as any other unresolved state.
      const row = pendingRow()
      row.requestedAt = new Date(Date.now() - 11 * 60_000)
      const { service, expansions, gcpDiskClient } = makeService({
        readyRunners: [gcpRunner()],
        pendingExpansions: [row],
      })
      ;(gcpDiskClient.getZoneOperation as jest.Mock).mockRejectedValue(new Error('network down'))

      await service.evaluateAndConfirm()

      expect(expansions.update).toHaveBeenCalledWith(
        { id: 'row-1', status: RunnerDiskExpansionStatus.PENDING },
        expect.objectContaining({ status: RunnerDiskExpansionStatus.FAILED, error: EXPANSION_ERROR.UNCONFIRMED }),
      )
    })

    it('does not poll an intent row that never received its operation', async () => {
      // initiate() writes the intent row before the cloud call; a row without
      // an operation has nothing to poll. The confirm timeout is its only way
      // out.
      const row = pendingRow()
      row.operation = null
      const { service, expansions, gcpDiskClient } = makeService({
        readyRunners: [gcpRunner()],
        pendingExpansions: [row],
      })

      await service.evaluateAndConfirm()

      expect(gcpDiskClient.getZoneOperation).not.toHaveBeenCalled()
      expect(expansions.update).not.toHaveBeenCalledWith(
        { id: 'row-1', status: RunnerDiskExpansionStatus.PENDING },
        expect.anything(),
      )
    })

    it('closes an intent row past the confirm timeout without polling', async () => {
      const row = pendingRow()
      row.operation = null
      row.requestedAt = new Date(Date.now() - 11 * 60_000)
      const { service, expansions, gcpDiskClient } = makeService({
        readyRunners: [gcpRunner()],
        pendingExpansions: [row],
      })

      await service.evaluateAndConfirm()

      expect(gcpDiskClient.getZoneOperation).not.toHaveBeenCalled()
      expect(expansions.update).toHaveBeenCalledWith(
        { id: 'row-1', status: RunnerDiskExpansionStatus.PENDING },
        expect.objectContaining({ status: RunnerDiskExpansionStatus.FAILED, error: EXPANSION_ERROR.UNCONFIRMED }),
      )
    })

    it('still waits out the timeout when the runner identity disappeared', async () => {
      const runner = gcpRunner({ dataDiskRef: null })
      const row = pendingRow()
      row.requestedAt = new Date(Date.now() - 11 * 60_000)
      const { service, expansions } = makeService({
        readyRunners: [runner],
        pendingExpansions: [row],
      })

      await service.evaluateAndConfirm()

      expect(expansions.update).toHaveBeenCalledWith(
        { id: 'row-1', status: RunnerDiskExpansionStatus.PENDING },
        expect.objectContaining({ status: RunnerDiskExpansionStatus.FAILED, error: EXPANSION_ERROR.UNCONFIRMED }),
      )
    })
  })

  it('confirm tolerance covers the measured ext4 overhead', () => {
    // 200 GiB disk: statfs total is ~195.8 GiB (4.18 GiB overhead, measured).
    // 195.8 / 200 = 0.979 > 0.975, so a correct resize confirms.
    expect(195.8 / 200).toBeGreaterThan(CONFIRM_TOLERANCE_RATIO)
  })

  it('carries performance fields when the baseline is present and the cooldown is clear', async () => {
    const { service, gcpDiskClient, expansions } = makeService({
      diskSnapshot: { sizeGb: '200', provisionedIops: '3600', provisionedThroughput: '240' },
    })

    await service.evaluateAndConfirm()

    expect(gcpDiskClient.resizeDisk).toHaveBeenCalledWith(ref, 250, { iops: '4500', throughput: '300' })
    expect(expansions.update).toHaveBeenCalledWith(
      'inserted-row',
      expect.objectContaining({ accepted: true, operation: 'op-1', performanceUpdated: true }),
    )
  })

  it('logs the full identity, operation, and perf before/after on a bundled request', async () => {
    const logSpy = jest.spyOn(Logger.prototype, 'log').mockImplementation(() => {})
    const { service } = makeService({
      diskSnapshot: { sizeGb: '200', provisionedIops: '3600', provisionedThroughput: '240' },
    })

    try {
      await service.evaluateAndConfirm()

      const logged = logSpy.mock.calls.find((call) => String(call[0]).includes('expansion requested'))?.[1]
      expect(logged).toBeDefined()
      expect(logged).toEqual(
        expect.objectContaining({
          'runner.id': '11111111-1111-4111-8111-111111111111',
          'runner.name': 'runner-1',
          'disk.name': 'disk-1',
          'disk.zone': 'z1',
          'disk.project': 'proj',
          'disk.operation': 'op-1',
          'disk.from_gib': 200,
          'disk.to_gib': 250,
          'disk.perf_from_iops': '3600',
          'disk.perf_from_throughput': '240',
          'disk.perf_from_size_gib': '200',
          'disk.perf_to_iops': '4500',
          'disk.perf_to_throughput': '300',
        }),
      )
    } finally {
      logSpy.mockRestore()
    }
  })

  it('sends size only while the performance cooldown is active', async () => {
    const { service, gcpDiskClient, expansions } = makeService({
      diskSnapshot: { sizeGb: '200', provisionedIops: '3600', provisionedThroughput: '240' },
      hasRecentPerformance: true,
    })

    await service.evaluateAndConfirm()

    expect(gcpDiskClient.resizeDisk).toHaveBeenCalledWith(ref, 250)
    expect(expansions.update).toHaveBeenCalledWith('inserted-row', { accepted: true, operation: 'op-1' })
    // The read now serves the drift guard every round, cooldown or not; the
    // cooldown gate then holds the PATCH to size-only.
    expect(gcpDiskClient.getDisk).toHaveBeenCalledTimes(1)
  })

  it('skips the round when the device read fails', async () => {
    const warnSpy = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => {})
    const { service, gcpDiskClient } = makeService({ getDiskError: new Error('read boom') })

    await service.evaluateAndConfirm()

    // Without the device size the drift guard cannot hold, so the round is
    // deferred to the next cron tick instead of PATCHing blind.
    expect(warnSpy).toHaveBeenCalledWith(
      expect.stringContaining('device size read failed, skipping expansion this round'),
      expect.objectContaining({ 'disk.expansion_result': 'device_read_failed' }),
    )
    expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
    warnSpy.mockRestore()
  })

  it('skips the round when the baseline read hangs past the deadline', async () => {
    // The SDK's default Get config is a 600s timeout with retries; the
    // deadline races it so one black-holed read cannot stall the sequential
    // round or outlive the 60s cron lease. Expiry takes the same skip-this-round
    // fallback as a failed read; the next cron round retries naturally.
    jest.useFakeTimers()
    try {
      const { service, gcpDiskClient } = makeService({ diskReadNeverResolves: true })
      const round = service.evaluateAndConfirm()
      await jest.advanceTimersByTimeAsync(BASELINE_READ_DEADLINE_MS + 100)
      await round
      expect(gcpDiskClient.resizeDisk).not.toHaveBeenCalled()
    } finally {
      jest.useRealTimers()
    }
  })

  it('marks performanceUpdated on a rejected performance-carrying attempt', async () => {
    const { service, expansions } = makeService({
      diskSnapshot: { sizeGb: '200', provisionedIops: '3600', provisionedThroughput: '240' },
      resizeError: GoogleError.parseHttpError({ error: { code: 400, message: 'bad' } }),
    })

    await service.evaluateAndConfirm()

    expect(expansions.update).toHaveBeenCalledWith(
      'inserted-row',
      expect.objectContaining({
        status: RunnerDiskExpansionStatus.FAILED,
        error: EXPANSION_ERROR.NOT_ACCEPTED,
        performanceUpdated: true,
      }),
    )
  })

  it('credits a performance-carrying throttle to the performance budget, not the capacity cooldown', async () => {
    // A bundled PATCH that draws a GCP 429 cannot tell which budget tripped.
    // performanceUpdated already opens the 4h performance cooldown; recording
    // rate_limited would also freeze capacity for the whole rate-limit
    // cooldown, which the design promises capacity is never subject to. The
    // rejection is credited to performance and capacity goes size-only on the
    // next round immediately; an actually capacity-caused throttle
    // self-identifies when that size-only attempt records its own rate_limited.
    const { service, expansions } = makeService({
      diskSnapshot: { sizeGb: '200', provisionedIops: '3600', provisionedThroughput: '240' },
      resizeError: GoogleError.parseHttpError({
        error: { code: 429, message: 'rate', status: 'RESOURCE_EXHAUSTED' },
      }),
    })

    await service.evaluateAndConfirm()

    expect(expansions.update).toHaveBeenCalledWith(
      'inserted-row',
      expect.objectContaining({
        status: RunnerDiskExpansionStatus.FAILED,
        error: EXPANSION_ERROR.NOT_ACCEPTED,
        performanceUpdated: true,
      }),
    )
  })

  it('keeps capacity moving after a performance throttle and lets a capacity throttle self-identify', async () => {
    // Round 1: a bundled PATCH drawing a 429 is credited to the performance
    // budget (not_accepted + performanceUpdated). Round 2: the performance
    // cooldown holds, capacity retries size-only immediately — the 30-minute
    // rate-limit gate must not block it. If the throttle was capacity-caused,
    // the size-only retry draws its own 429 and records rate_limited then.
    const options = {
      diskSnapshot: { sizeGb: '200', provisionedIops: '3600', provisionedThroughput: '240' },
      resizeError: GoogleError.parseHttpError({ error: { code: 429, message: 'rate', status: 'RESOURCE_EXHAUSTED' } }),
      hasRecentPerformance: false,
    }
    const { service, gcpDiskClient, expansions } = makeService(options)

    await service.evaluateAndConfirm()
    expect(gcpDiskClient.resizeDisk).toHaveBeenNthCalledWith(1, ref, 250, { iops: '4500', throughput: '300' })
    expect(expansions.update).toHaveBeenNthCalledWith(
      1,
      'inserted-row',
      expect.objectContaining({ error: EXPANSION_ERROR.NOT_ACCEPTED, performanceUpdated: true }),
    )

    // the ledger row written by round 1 is what the cooldown gate reads
    options.hasRecentPerformance = true
    await service.evaluateAndConfirm()
    expect(gcpDiskClient.resizeDisk).toHaveBeenNthCalledWith(2, ref, 250)
    // size-only round: no performance fields carried, so the ledger row does
    // not carry the performance marker — only the self-identified throttle
    expect(expansions.update).toHaveBeenNthCalledWith(
      2,
      'inserted-row',
      expect.objectContaining({ error: EXPANSION_ERROR.RATE_LIMITED }),
    )
  })

  it('warns when the disk snapshot lacks provisioned values and still grows size-only', async () => {
    const warnSpy = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => {})
    const { service, gcpDiskClient } = makeService({ diskSnapshot: { sizeGb: '200' } })

    await service.evaluateAndConfirm()

    expect(warnSpy).toHaveBeenCalledWith(
      expect.stringContaining('lacks provisioned performance values'),
      expect.objectContaining({ 'disk.expansion_result': 'perf_baseline_missing' }),
    )
    expect(gcpDiskClient.resizeDisk).toHaveBeenCalledWith(ref, 250)
    warnSpy.mockRestore()
  })

  it('counts and warns on ceiling-clipped targets, sending the integer-clipped bundle', async () => {
    const counterAdd = jest.fn()
    const meterSpy = jest.spyOn(metrics, 'getMeter').mockReturnValue({
      createCounter: () => ({ add: counterAdd }),
      createObservableGauge: () => ({ addCallback: () => {} }),
    } as unknown as Meter)
    const warnSpy = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => {})
    const { service, gcpDiskClient, expansions } = makeService({
      diskSnapshot: { sizeGb: '200', provisionedIops: '160000', provisionedThroughput: '2400' },
    })

    await service.evaluateAndConfirm()

    expect(counterAdd).toHaveBeenCalledWith(1, { field: 'iops' })
    expect(counterAdd).toHaveBeenCalledWith(1, { field: 'throughput' })
    expect(warnSpy).toHaveBeenCalledWith(
      expect.stringContaining('clipped to the per-disk ceiling'),
      expect.objectContaining({ 'disk.expansion_result': 'perf_ceiling' }),
    )
    // 160000→125000 differs and is sent; 2400→2400 is a same-value drop
    expect(gcpDiskClient.resizeDisk).toHaveBeenCalledWith(ref, 250, { iops: '125000' })
    expect(expansions.update).toHaveBeenCalledWith('inserted-row', {
      accepted: true,
      operation: 'op-1',
      performanceUpdated: true,
    })
    meterSpy.mockRestore()
    warnSpy.mockRestore()
  })

  it('still grows the disk size-only when the performance cooldown gate query fails', async () => {
    const warnSpy = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => {})
    const { service, gcpDiskClient } = makeService({
      perfGateQueryError: new Error('db blip'),
      diskSnapshot: { sizeGb: '100', provisionedIops: '50000', provisionedThroughput: '250' },
    })

    await service.evaluateAndConfirm()

    expect(warnSpy).toHaveBeenCalledWith(
      expect.stringContaining('cooldown gate query failed'),
      expect.objectContaining({ 'disk.expansion_result': 'perf_gate_query_failed' }),
    )
    expect(gcpDiskClient.resizeDisk).toHaveBeenCalledWith(ref, 250)
    // The read precedes the gate (the drift guard needs it), so it happens
    // even when the cooldown answer itself is unavailable.
    expect(gcpDiskClient.getDisk).toHaveBeenCalledTimes(1)
    warnSpy.mockRestore()
  })
})
