/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID } from 'node:crypto'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { createInterface } from 'node:readline'
import Redis from 'ioredis'
import { DataSource, Repository } from 'typeorm'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { GoogleError } from 'google-gax'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { RedisLockProvider } from '../common/redis-lock.provider'
import { Runner } from '../entities/runner.entity'
import { RunnerDiskExpansion } from '../entities/runner-disk-expansion.entity'
import { RunnerDiskUsageSample } from '../entities/runner-disk-usage-sample.entity'
import { RunnerState } from '../enums/runner-state.enum'
import { RunnerUnschedulableReason } from '../enums/runner-unschedulable-reason.enum'
import { RunnerDiskExpansionStatus } from '../enums/runner-disk-expansion-status.enum'
import { RunnerDataDiskRef } from '../common/runner-data-disk-ref'
import { RunnerService } from './runner.service'
import {
  CRON_LEASE_KEY,
  EXPANSION_ERROR,
  RunnerDiskExpansionService,
  sampleBucketAt,
} from './runner-disk-expansion.service'
import { GcpDiskClientLike } from './gcp-disk-client'
import { runnerDiskConfig } from '../../config/configuration'
import { TypedConfigService } from '../../config/typed-config.service'
import { AddRunnerDiskReadings1798200000000 } from '../../migrations/pre-deploy/1798200000000-add-runner-disk-readings-migration'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip

// Its own database for the same reason the runner-assignment suite uses one:
// uuid-ossp extension creation is not atomic across concurrent suites.
const databaseName = `runner_disk_expansion_${process.pid}_${randomUUID().replaceAll('-', '')}`

const ref: RunnerDataDiskRef = { provider: 'gcp', project: 'proj', zone: 'z1', diskName: 'disk-1' }

describeIfDatabase('RunnerDiskExpansionService (integration, real Postgres)', () => {
  let dataSource: DataSource
  let runners: Repository<Runner>
  let expansions: Repository<RunnerDiskExpansion>
  let samples: Repository<RunnerDiskUsageSample>
  let redis: Redis
  let lockProvider: RedisLockProvider
  let service: RunnerDiskExpansionService
  let resizeDisk: jest.Mock
  let getDisk: jest.Mock
  let runnerService: RunnerService
  let ownsDatabase = false

  function configServiceWith(expansion: Record<string, unknown> = {}): TypedConfigService {
    const expansionBlock = {
      ...runnerDiskConfig({ RUNNER_DISK_EXPANSION_ENABLED: 'true' }).expansion,
      capGiB: 4096,
      ...expansion,
    }
    const runnerDisk = { ...runnerDiskConfig({}), expansion: expansionBlock }
    const values: Record<string, unknown> = {
      runnerDisk: runnerDisk,
      'runnerDisk.expansion': expansionBlock,
      'runnerDisk.expansion.enabled': expansionBlock.enabled,
      'runnerDisk.expansion.sampleIntervalMinutes': expansionBlock.sampleIntervalMinutes,
      'runnerDisk.expansion.sampleRetentionHours': expansionBlock.sampleRetentionHours,
      'runnerDisk.expansion.confirmTimeoutMinutes': expansionBlock.confirmTimeoutMinutes,
      // RunnerService's constructor reads the availability-score block.
      'runnerScore.thresholds.availability': 10,
      ...Object.fromEntries(
        [
          'cpuUsage',
          'memoryUsage',
          'diskUsage',
          'allocatedCpu',
          'allocatedMemory',
          'allocatedDisk',
          'startedBoxes',
        ].map((weight) => [`runnerScore.weights.${weight}`, 0.1]),
      ),
      ...Object.fromEntries(
        ['cpu', 'cpuLoadAvg', 'memory', 'disk'].map((threshold) => [`runnerScore.penalty.thresholds.${threshold}`, 90]),
      ),
      ...Object.fromEntries(
        ['cpu', 'cpuLoadAvg', 'memory', 'disk'].map((exp) => [`runnerScore.penalty.exponents.${exp}`, 0.1]),
      ),
      ...Object.fromEntries(
        ['cpu', 'memory', 'disk'].flatMap((resource) => [
          [`runnerScore.targetValues.optimal.${resource}`, 0],
          [`runnerScore.targetValues.critical.${resource}`, 100],
        ]),
      ),
      'runnerScore.targetValues.optimal.allocCpu': 100,
      'runnerScore.targetValues.optimal.allocMem': 100,
      'runnerScore.targetValues.optimal.allocDisk': 100,
      'runnerScore.targetValues.optimal.startedBoxes': 0,
      'runnerScore.targetValues.critical.allocCpu': 500,
      'runnerScore.targetValues.critical.allocMem': 500,
      'runnerScore.targetValues.critical.allocDisk': 500,
      'runnerScore.targetValues.critical.startedBoxes': 100,
    }
    return { getOrThrow: (key: string) => values[key] } as unknown as TypedConfigService
  }

  function makeService(expansion: Record<string, unknown> = {}, client?: GcpDiskClientLike) {
    const gcpDiskClient: GcpDiskClientLike = {
      resizeDisk: resizeDisk,
      getDisk: getDisk,
      getZoneOperation: jest.fn(async () => ({ status: 'PENDING' as const })),
    }
    return new RunnerDiskExpansionService(
      expansions,
      samples,
      runners,
      client ?? gcpDiskClient,
      lockProvider,
      configServiceWith(expansion),
      dataSource,
      new EventEmitter2(),
      runnerService,
    )
  }

  async function saveRunner(overrides: Partial<Runner> = {}): Promise<Runner> {
    const runner = new Runner({
      region: 'us',
      name: `runner-${randomUUID().slice(0, 8)}`,
      apiKey: 'key',
      apiVersion: '2',
      cpu: 8,
      memoryGiB: 32,
      diskGiB: 200,
    })
    runner.state = RunnerState.READY
    runner.availabilityScore = 100
    runner.lastChecked = new Date()
    runner.diskMetricsAt = runner.lastChecked
    runner.dataDiskRef = { ...ref }
    Object.assign(runner, overrides)
    return runners.save(runner)
  }

  // Critical free space permits an immediate resize.
  function thirstyRunner(overrides: Partial<Runner> = {}): Promise<Runner> {
    return saveRunner({
      currentAllocatedDiskGiB: 190,
      currentDiskUsagePercentage: 95,
      ...overrides,
    })
  }

  // Advance wall time without stalling the real Postgres and Redis clients.
  function at(timeMs: number) {
    jest.useFakeTimers({
      now: timeMs,
      doNotFake: [
        'nextTick',
        'queueMicrotask',
        'setImmediate',
        'clearImmediate',
        'setTimeout',
        'clearTimeout',
        'setInterval',
        'clearInterval',
        'hrtime',
        'performance',
      ],
    })
  }

  async function report(runner: Runner, used: number, capacity = 200, identity = ref) {
    await runnerService.updateRunnerHealth(
      runner.id,
      undefined,
      undefined,
      undefined,
      undefined,
      {
        currentAllocatedDiskGiB: used,
        diskGiB: capacity,
        currentDiskUsagePercentage: (100 * used) / capacity,
      },
      undefined,
      undefined,
      undefined,
      identity,
    )
  }

  async function nextRound(runner: Runner, used: number) {
    at(Date.now() + 60_000)
    await report(runner, used)
    await service.evaluateAndConfirm()
  }

  beforeAll(async () => {
    const connection = {
      type: 'postgres' as const,
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
    }
    const admin = await new DataSource({ ...connection, database: process.env.DB_DATABASE }).initialize()
    try {
      await admin.query(`CREATE DATABASE "${databaseName}"`)
      ownsDatabase = true
    } finally {
      await admin.destroy()
    }

    dataSource = await new DataSource({
      ...connection,
      database: databaseName,
      entities: [Runner, RunnerDiskExpansion, RunnerDiskUsageSample],
      namingStrategy: new CustomNamingStrategy(),
      entitySkipConstructor: true,
      // RunnerService.findOne reads through the query result cache; without
      // this the cache option on that path would misbehave on this DataSource.
      cache: true,
      synchronize: false,
    }).initialize()
    await dataSource.synchronize()

    runners = dataSource.getRepository(Runner)
    expansions = dataSource.getRepository(RunnerDiskExpansion)
    samples = dataSource.getRepository(RunnerDiskUsageSample)

    redis = new Redis({
      host: process.env.REDIS_HOST || '127.0.0.1',
      port: Number(process.env.REDIS_PORT || 6379),
      lazyConnect: false,
    })
    lockProvider = new RedisLockProvider(redis)
    resizeDisk = jest.fn(async () => ({ operation: 'op-integration' }))
    // A real disks.get carries the device size; the size check reads it
    // every round, so the default matches the fixture's 200 GiB disk.
    getDisk = jest.fn(async () => ({ sizeGb: '200' }))

    runnerService = new RunnerService(
      runners,
      {} as never,
      {} as never,
      lockProvider,
      configServiceWith(),
      {} as never,
      new EventEmitter2(),
      dataSource,
      redis,
    )
    service = makeService()
  })

  // Rounds sweep every READY runner in the table, so leftover fixtures would
  // leak into later rounds' call counts. Cascades take the expansion and
  // sample rows with the runner rows.
  afterEach(async () => {
    jest.useRealTimers()
    jest.restoreAllMocks()
    resizeDisk?.mockClear()
    getDisk?.mockReset().mockResolvedValue({ sizeGb: '200' })
    await runners?.clear()
    await redis?.del(CRON_LEASE_KEY)
  })

  afterAll(async () => {
    await redis?.quit().catch(() => undefined)
    await dataSource?.destroy().catch(() => undefined)
    if (ownsDatabase) {
      const connection = {
        type: 'postgres' as const,
        host: process.env.DB_HOST,
        port: Number(process.env.DB_PORT || 5432),
        username: process.env.DB_USERNAME,
        password: process.env.DB_PASSWORD,
        database: process.env.DB_DATABASE,
      }
      const admin = await new DataSource(connection).initialize()
      try {
        await admin.query(`DROP DATABASE "${databaseName}"`)
      } finally {
        await admin.destroy()
      }
    }
  })

  describe('dataDiskRef persistence', () => {
    it('refreshes the identity on a heartbeat that carries it and clears it when the heartbeat omits it', async () => {
      const runner = await saveRunner({ dataDiskRef: null })

      await runnerService.updateRunnerHealth(
        runner.id,
        undefined,
        undefined,
        undefined,
        undefined,
        undefined,
        undefined,
        undefined,
        undefined,
        { ...ref, diskName: 'disk-new' },
      )
      let stored = await runners.findOneByOrFail({ id: runner.id })
      expect(stored.dataDiskRef).toEqual({ ...ref, diskName: 'disk-new' })

      // A heartbeat without the identity is the runner saying it has no disk
      // to advertise: the stored value clears. The runner is the source of
      // truth; keeping a stale identity is what once made the expansion
      // controller PATCH a different disk with it.
      await runnerService.updateRunnerHealth(
        runner.id,
        undefined,
        undefined,
        undefined,
        undefined,
        undefined,
        undefined,
        undefined,
        undefined,
        null,
      )
      stored = await runners.findOneByOrFail({ id: runner.id })
      expect(stored.dataDiskRef).toBeNull()

      // Callers with no opinion (the periodic poller passes undefined) leave
      // the stored value untouched: set it again, omit the argument, and the
      // identity survives.
      await runnerService.updateRunnerHealth(
        runner.id,
        undefined,
        undefined,
        undefined,
        undefined,
        undefined,
        undefined,
        undefined,
        undefined,
        { ...ref, diskName: 'disk-new' },
      )
      await runnerService.updateRunnerHealth(runner.id, undefined, undefined, undefined, undefined)
      stored = await runners.findOneByOrFail({ id: runner.id })
      expect(stored.dataDiskRef).toEqual({ ...ref, diskName: 'disk-new' })
    })
  })

  describe('usage samples', () => {
    it('migrates populated tables in both directions without inventing evidence', async () => {
      const migration = new AddRunnerDiskReadings1798200000000()
      const runner = await saveRunner()
      await samples.save({ runnerId: runner.id, bucketAt: new Date(), capacityGiB: 200, usedGiB: 123 })
      await dataSource.transaction(async (manager) => {
        const connection = manager.queryRunner
        if (!connection) throw new Error('Expected a query runner for the migration transaction')
        await migration.down(connection)
        await migration.up(connection)
        expect(await manager.findOneByOrFail(Runner, { id: runner.id })).toMatchObject({ diskMetricsAt: null })
        expect(await manager.findOneByOrFail(RunnerDiskUsageSample, { runnerId: runner.id })).toMatchObject({
          recent: null,
          usedGiB: 123,
        })
      })
    })

    it('keeps a five-round tail across a bucket boundary and normalizes disk type', async () => {
      at(Date.parse('2026-12-01T12:04:00Z'))
      const runner = await saveRunner()
      for (const u of [150, 151, 152, 153, 161, 161, 161, 161]) await nextRound(runner, u)
      expect(resizeDisk).not.toHaveBeenCalled()
      at(Date.now() + 60_000)
      await report(runner, 161, 200, { ...ref, diskType: 'hyperdisk_balanced' })
      await service.evaluateAndConfirm()
      expect(resizeDisk).toHaveBeenCalledWith({ ...ref, diskType: 'hyperdisk_balanced' }, 250)
      const rows = await samples.find({ where: { runnerId: runner.id }, order: { bucketAt: 'ASC' } })
      expect(rows.map((row) => row.recent?.map((p) => p.usedGiB))).toEqual([
        [150, 151, 152, 153, 161],
        [161, 161, 161, 161],
      ])
    })

    it('keeps one candidate per round and only the last five while preserving the peak', async () => {
      at(Date.parse('2026-12-01T12:00:00Z'))
      const runner = await saveRunner()
      for (const used of [150, 149, 148, 147, 146, 145, 144]) await nextRound(runner, used)
      await report(runner, 155)
      await service.evaluateAndConfirm()
      const [row] = await samples.findBy({ runnerId: runner.id })
      expect(row.usedGiB).toBe(155)
      expect(row.recent?.map((point) => point.usedGiB)).toEqual([148, 147, 146, 145, 144])
      expect(resizeDisk).not.toHaveBeenCalled()
    })

    it('preserves one reading and the maximum for concurrent writes in the same minute', async () => {
      const runner = await saveRunner()
      const now = new Date()
      const roundMinute = Math.floor(now.getTime() / 60_000)
      const write = (usedGiB: number) =>
        service['upsertSample'](Object.assign(new Runner(runner), runner, { currentAllocatedDiskGiB: usedGiB }), now, {
          roundMinute,
          observedAtMs: now.getTime(),
          diskKey: 'test',
          capacityGiB: 200,
          usedGiB,
        })
      await Promise.all([write(140), write(155), write(150)])
      const [row] = await samples.findBy({ runnerId: runner.id })
      expect(row.usedGiB).toBe(155)
      expect(row.recent).toHaveLength(1)
      expect([140, 155, 150]).toContain(row.recent?.[0].usedGiB)
    })

    it.each([60_000, 60_001, 65_000])('uses a middle reading aged %d ms only while fresh', async (age) => {
      at(Date.parse('2026-12-01T12:00:00Z'))
      const runner = await saveRunner()
      await nextRound(runner, 144)
      at(Date.now() + 60_000)
      await report(runner, 150)
      const find = samples.find.bind(samples)
      jest.spyOn(samples, 'find').mockImplementationOnce(async (options) => {
        const result = await find(options)
        jest.setSystemTime(Date.now() + age)
        return result
      })
      await service.evaluateAndConfirm()
      await report(runner, 158)
      await service.evaluateAndConfirm()
      const [row] = await samples.findBy({ runnerId: runner.id })
      expect(row.recent?.map((p) => p.usedGiB)).toEqual(age === 60_000 ? [144, 150, 158] : [144, 158])
      expect(resizeDisk).toHaveBeenCalledTimes(age === 60_000 ? 1 : 0)
    })

    it('does not count a repeated report even after its first round leaves the window', async () => {
      at(Date.parse('2026-12-01T12:08:00Z'))
      const runner = await saveRunner()
      await nextRound(runner, 161)
      at(Date.now() + 60_000)
      await service.evaluateAndConfirm()
      for (let i = 0; i < 4; i++) await nextRound(runner, 161)
      expect(resizeDisk).not.toHaveBeenCalled()
      await nextRound(runner, 161)
      expect(resizeDisk).toHaveBeenCalledTimes(1)
    })

    it('clears evidence on missing identity and starts over after replacement or growth', async () => {
      const runner = await saveRunner()
      await nextRound(runner, 144)
      await nextRound(runner, 150)
      at(Date.now() + 60_000)
      await runnerService.updateRunnerHealth(runner.id, undefined, undefined, undefined, undefined, {
        diskGiB: 200,
        currentAllocatedDiskGiB: 190,
      })
      expect(await runners.findOneByOrFail({ id: runner.id })).toMatchObject({ dataDiskRef: ref, diskMetricsAt: null })
      await service.evaluateAndConfirm()
      for (const [used, capacity, diskName] of [
        [144, 200, 'a'],
        [150, 200, 'a'],
        [156, 200, 'b'],
        [162, 200, 'b'],
        [168, 201, 'b'],
      ] as const) {
        at(Date.now() + 60_000)
        await report(runner, used, capacity, { ...ref, diskName })
        await service.evaluateAndConfirm()
      }
      expect(resizeDisk).not.toHaveBeenCalled()
    })

    it('keeps the max inside a bucket and rolls into a new bucket', async () => {
      const runner = await saveRunner()
      const bucket = sampleBucketAt(new Date(), 10)

      const serviceInternals = service as unknown as { upsertSample: (r: Runner, now: Date) => Promise<void> }
      runner.currentAllocatedDiskGiB = 100
      await serviceInternals.upsertSample(runner, bucket)
      // A quieter reading in the same bucket must not drag the max down.
      runner.currentAllocatedDiskGiB = 60
      await serviceInternals.upsertSample(runner, bucket)
      runner.currentAllocatedDiskGiB = 90
      await serviceInternals.upsertSample(runner, bucket)

      const inBucket = await samples.find({ where: { runnerId: runner.id } })
      expect(inBucket).toHaveLength(1)
      expect(inBucket[0].usedGiB).toBe(100)
      expect(inBucket[0].capacityGiB).toBe(200)

      const nextBucket = new Date(bucket.getTime() + 10 * 60_000)
      await serviceInternals.upsertSample(runner, nextBucket)
      expect(await samples.count({ where: { runnerId: runner.id } })).toBe(2)
    })

    it('deletes samples past the retention window', async () => {
      const runner = await saveRunner()
      const now = new Date()
      const retentionHours = runnerDiskConfig({}).expansion.sampleRetentionHours
      await samples.save([
        {
          runnerId: runner.id,
          bucketAt: new Date(now.getTime() - (retentionHours - 1) * 3600_000),
          usedGiB: 1,
          capacityGiB: 200,
        },
        {
          runnerId: runner.id,
          bucketAt: new Date(now.getTime() - (retentionHours + 1) * 3600_000),
          usedGiB: 1,
          capacityGiB: 200,
        },
      ] as RunnerDiskUsageSample[])

      const cleanup = service as unknown as { cleanupSamples: (now: Date) => Promise<void> }
      await cleanup.cleanupSamples(now)

      const remaining = await samples.find({ where: { runnerId: runner.id }, order: { bucketAt: 'ASC' } })
      expect(remaining).toHaveLength(1)
      expect(remaining[0].usedGiB).toBe(1)
    })
  })

  describe('unschedulable state machine', () => {
    it('marks only schedulable runners and lifts only its own mark', async () => {
      const internals = service as unknown as {
        markExhausted: (runner: Runner, reason: string) => Promise<void>
        liftExhaustedMark: (runner: Runner) => Promise<void>
      }

      const fresh = await saveRunner()
      // The operator endpoint flips the boolean only and never writes the
      // reason column, so a foreign mark is `unschedulable` with a NULL
      // reason. Neither half of the state machine may touch it: marking keys
      // on `unschedulable = false`, lifting keys on the reason being ours
      // (a NULL reason never matches).
      const operatorMarked = await saveRunner({ unschedulable: true, unschedulableReason: null })

      await internals.markExhausted(fresh, 'budget exhausted')
      await internals.markExhausted(operatorMarked, 'budget exhausted')

      expect((await runners.findOneByOrFail({ id: fresh.id })).unschedulableReason).toBe(
        RunnerUnschedulableReason.DISK_EXPAND_EXHAUSTED,
      )
      // Someone else's mark is never overwritten (marking keys on
      // unschedulable = false) and never lifted (lifting keys on the reason
      // being ours; a NULL reason never matches).
      expect((await runners.findOneByOrFail({ id: operatorMarked.id })).unschedulableReason).toBeNull()

      await internals.liftExhaustedMark(operatorMarked)
      expect((await runners.findOneByOrFail({ id: operatorMarked.id })).unschedulable).toBe(true)

      await internals.liftExhaustedMark(fresh)
      const lifted = await runners.findOneByOrFail({ id: fresh.id })
      expect(lifted.unschedulable).toBe(false)
      expect(lifted.unschedulableReason).toBeNull()
    })
  })

  describe('round behavior', () => {
    const container = process.env.BOXLITE_LOOP_TEST_CONTAINER
    const loopTest = container ? it : it.skip
    loopTest(
      'drives mounted ext4 through two cloud purchases and delayed Runner confirmation',
      async () => {
        if (!container || !/^[a-zA-Z0-9][a-zA-Z0-9_.-]*$/.test(container)) throw new Error('invalid test container')
        const child = spawn(
          'docker',
          ['exec', '-i', container, '/loop.test', '-test.run=^TestLoopForAPI$', '-test.timeout=45s'],
          { stdio: ['pipe', 'pipe', 'inherit'] },
        )
        const exit = once(child, 'close')
        const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]()
        async function command(text: string): Promise<{ device: number; capacity: number; used: number }> {
          child.stdin.write(`${text}\n`)
          const line = await lines.next()
          if (line.done) throw new Error(`loop fixture exited at ${text}`)
          return JSON.parse(line.value)
        }
        try {
          const runner = await saveRunner()
          let disk = await command('start')
          expect(disk.device).toBe(2)
          const grow = jest.fn(async (_ref: RunnerDataDiskRef, size: number) => {
            disk = await command(`grow ${size}`)
            return { operation: `grow-${size}` }
          })
          const client: GcpDiskClientLike = {
            resizeDisk: grow,
            getDisk: jest.fn(async () => ({ sizeGb: String(disk.device) })),
            getZoneOperation: async () => ({ status: 'DONE' }),
          }
          const controller = makeService({ headroomFloorGiB: 1 }, client)
          const preview = makeService({ headroomFloorGiB: 1, dryRun: true }, client)
          async function round(action?: string, evaluator = controller) {
            if (action) disk = await command(action)
            at(Date.now() + 60_000)
            await report(runner, disk.used, disk.capacity)
            await evaluator.evaluateAndConfirm()
          }
          await round('fill 1100')
          await round('release')
          expect(grow).not.toHaveBeenCalled()
          // At this scale the 1 GiB floor dominates the ordinary threshold.
          await round('fill 1100')
          for (let i = 0; i < 3; i++) await round()
          expect(grow).not.toHaveBeenCalled()
          await round(undefined, preview)
          expect(client.getDisk).toHaveBeenCalledWith(ref)
          expect(grow).not.toHaveBeenCalled()
          expect(disk.device).toBe(2)
          expect(await expansions.countBy({ runnerId: runner.id })).toBe(0)
          await round()
          expect(grow).toHaveBeenCalledWith(ref, 3)
          expect(disk.device).toBe(3)
          expect(disk.capacity).toBeLessThan(2)
          await round('missing-tool')
          expect(disk.capacity).toBeLessThan(2)
          expect(grow).toHaveBeenCalledTimes(1)
          expect(await expansions.countBy({ runnerId: runner.id, status: RunnerDiskExpansionStatus.PENDING })).toBe(1)
          await round('tick')
          expect(disk.capacity).toBeGreaterThan(3 * 0.975)
          expect(await expansions.countBy({ runnerId: runner.id, status: RunnerDiskExpansionStatus.CONFIRMED })).toBe(1)
          await round('fill 2700')
          expect(grow).toHaveBeenLastCalledWith(ref, 4)
          await round('tick')
          expect(disk.capacity).toBeGreaterThan(4 * 0.975)
          expect(await expansions.countBy({ runnerId: runner.id, status: RunnerDiskExpansionStatus.CONFIRMED })).toBe(2)
          expect((await runners.findOneByOrFail({ id: runner.id })).unschedulableReason).toBe(
            RunnerUnschedulableReason.DISK_EXPAND_EXHAUSTED,
          )
          expect(grow).toHaveBeenCalledTimes(2)
        } finally {
          child.stdin.end()
          const [code] = await exit
          expect(code).toBe(0)
        }
      },
      60_000,
    )

    it.each<[number, number, string]>([
      [195.8027, 103, 'the #3882 replay'],
      [200, 161, 'a single small crossing'],
    ])('holds at %d GiB with %d used during %s', async (diskGiB, currentAllocatedDiskGiB) => {
      resizeDisk.mockClear()
      const runner = await thirstyRunner({ diskGiB, currentAllocatedDiskGiB })
      await samples.save({
        runnerId: runner.id,
        bucketAt: sampleBucketAt(new Date(Date.now() - 2 * 3600_000), 10),
        capacityGiB: diskGiB,
        usedGiB: 55.5362,
      })
      await service.evaluateAndConfirm()
      expect(resizeDisk).not.toHaveBeenCalled()
      expect(await expansions.countBy({ runnerId: runner.id })).toBe(0)
    })

    it('does not buy extra capacity for an old peak during a critical resize', async () => {
      resizeDisk.mockClear()
      const runner = await thirstyRunner()
      await samples.save({
        runnerId: runner.id,
        bucketAt: sampleBucketAt(new Date(Date.now() - 2 * 3600_000), 10),
        capacityGiB: 200,
        usedGiB: 100,
      })
      await service.evaluateAndConfirm()
      expect(resizeDisk).toHaveBeenCalledWith(runner.dataDiskRef, 250)
    })

    it('does not act on critical usage after a heartbeat without metrics', async () => {
      resizeDisk.mockClear()
      const runner = await thirstyRunner()
      await runnerService.updateRunnerHealth(runner.id)
      await service.evaluateAndConfirm()
      expect(resizeDisk).not.toHaveBeenCalled()
    })

    it('is serialized by the lease', async () => {
      const lease = await lockProvider.acquireLease(CRON_LEASE_KEY, 60)
      if (!lease) {
        throw new Error('expected to acquire the lease')
      }
      resizeDisk.mockClear()

      try {
        await thirstyRunner()
        await service.evaluateAndConfirm()
        expect(resizeDisk).not.toHaveBeenCalled()
      } finally {
        await lease.release()
      }
    })

    it('grows once and holds back while the attempt is pending', async () => {
      resizeDisk.mockClear()
      const runner = await thirstyRunner()

      await service.evaluateAndConfirm()
      expect(resizeDisk).toHaveBeenCalledTimes(1)
      expect(resizeDisk).toHaveBeenCalledWith(runner.dataDiskRef, 250)

      const attempts = await expansions.find({ where: { runnerId: runner.id } })
      expect(attempts).toHaveLength(1)
      expect(attempts[0]).toMatchObject({
        fromGiB: 200,
        toGiB: 250,
        accepted: true,
        status: RunnerDiskExpansionStatus.PENDING,
        operation: 'op-integration',
      })

      resizeDisk.mockClear()
      await service.evaluateAndConfirm()
      // The pending attempt owns the next word.
      expect(resizeDisk).not.toHaveBeenCalled()
    })

    it('records a rate-limited rejection and cools down', async () => {
      resizeDisk.mockImplementationOnce(async () => {
        throw GoogleError.parseHttpError({
          error: {
            code: 429,
            errors: [
              { domain: 'global', message: 'Quota exceeded for requests per minute', reason: 'rateLimitExceeded' },
            ],
            message: 'Quota exceeded for requests per minute',
            status: 'RESOURCE_EXHAUSTED',
          },
        })
      })
      const runner = await thirstyRunner()

      await service.evaluateAndConfirm()

      const rejected = await expansions.findOne({
        where: { runnerId: runner.id, error: EXPANSION_ERROR.RATE_LIMITED },
      })
      expect(rejected).toMatchObject({ accepted: false, status: RunnerDiskExpansionStatus.FAILED })

      // Inside the 30-minute cooldown the runner is not re-attempted, even
      // though the rejection spent no budget.
      resizeDisk.mockClear()
      await service.evaluateAndConfirm()
      expect(resizeDisk).not.toHaveBeenCalled()
    })

    it('carries provisioned performance on the same PATCH and marks the row', async () => {
      getDisk.mockResolvedValue({ sizeGb: '200', provisionedIops: '3600', provisionedThroughput: '240' })
      const runner = await thirstyRunner()

      await service.evaluateAndConfirm()

      expect(resizeDisk).toHaveBeenCalledWith(runner.dataDiskRef, 250, { iops: '4500', throughput: '300' })
      const row = await expansions.findOne({ where: { runnerId: runner.id, accepted: true } })
      expect(row).toMatchObject({ performanceUpdated: true, toGiB: 250 })
    })

    it('goes size-only within the performance cooldown after a perf-carrying attempt', async () => {
      getDisk.mockResolvedValue({ sizeGb: '200', provisionedIops: '3600', provisionedThroughput: '240' })
      const runner = await thirstyRunner()

      await service.evaluateAndConfirm()
      await expansions.update(
        { runnerId: runner.id },
        { status: RunnerDiskExpansionStatus.CONFIRMED, confirmedAt: new Date() },
      )
      resizeDisk.mockClear()

      await nextRound(runner, 190)

      expect(resizeDisk).toHaveBeenCalledTimes(1)
      expect(resizeDisk).toHaveBeenCalledWith(runner.dataDiskRef, 250)
      const row = await expansions.findOne({
        where: { runnerId: runner.id, accepted: true, performanceUpdated: false },
        order: { requestedAt: 'DESC' },
      })
      expect(row).toMatchObject({ performanceUpdated: false, toGiB: 250 })
    })

    it('converges to size-only after a rejected performance-carrying attempt', async () => {
      getDisk.mockResolvedValue({ sizeGb: '200', provisionedIops: '3600', provisionedThroughput: '240' })
      resizeDisk.mockRejectedValueOnce(
        GoogleError.parseHttpError({ error: { code: 400, message: 'New size must be larger' } }),
      )
      const runner = await thirstyRunner()

      await service.evaluateAndConfirm()

      const rejected = await expansions.findOne({
        where: { runnerId: runner.id, error: EXPANSION_ERROR.NOT_ACCEPTED },
      })
      expect(rejected).toMatchObject({ status: RunnerDiskExpansionStatus.FAILED, performanceUpdated: true })

      resizeDisk.mockClear()
      await nextRound(runner, 190)

      expect(resizeDisk).toHaveBeenCalledTimes(1)
      expect(resizeDisk).toHaveBeenCalledWith(runner.dataDiskRef, 250)
    })

    it('skips the round when the device read fails', async () => {
      resizeDisk.mockClear()
      getDisk.mockRejectedValue(new Error('read boom'))
      const runner = await thirstyRunner()

      await service.evaluateAndConfirm()

      // Without the device size the size check cannot hold: the round is
      // deferred to the next cron tick instead of PATCHing blind.
      expect(resizeDisk).not.toHaveBeenCalled()
      const row = await expansions.findOne({ where: { runnerId: runner.id } })
      expect(row).toBeNull()
    })
  })
})
