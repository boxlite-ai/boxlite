/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { context, metrics, SpanStatusCode, trace } from '@opentelemetry/api'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import {
  AggregationTemporality,
  InMemoryMetricExporter,
  MeterProvider,
  PeriodicExportingMetricReader,
} from '@opentelemetry/sdk-metrics'
import { BasicTracerProvider, InMemorySpanExporter, SimpleSpanProcessor } from '@opentelemetry/sdk-trace-base'
import { EventEmitter } from 'node:events'
import { Context } from '../context/context'
import { Singleflight } from '../utils/singleflight.util'
import { DatabaseTelemetry } from '../utils/database-telemetry'
import { describePgQuery, withPgOperation } from '../utils/pg-operation'
import { BoxRequestReplayService } from '../../boxlite-rest/box-request-replay.service'
import { TtlLruCache } from '../utils/ttl-lru-cache.util'
import { BoxService } from '../../box/services/box.service'
import { BoxActivityService } from '../../box/services/box-activity.service'
import { BoxCreationQuotaService } from '../../box/services/box-creation-quota.service'
import { SpeculativeCreateAdmissionService } from '../../boxlite-rest/speculative-create-admission.service'
import { BoxliteBoxController } from '../../boxlite-rest/boxlite-box.controller'
import { RunnerService } from '../../box/services/runner.service'
import { RunnerCapabilityCacheService } from '../../box/services/runner-capability-cache.service'
import { RunnerAdapterV2 } from '../../box/runner-adapter/runnerAdapter.v2'
import { resolveNestedVirtualization } from '../../box/runner-adapter/nested-virtualization-policy'
import { RunnerState } from '../../box/enums/runner-state.enum'
import { ImageAdmissionService } from '../../image/services/image-admission.service'
import { ImageResolverService } from '../../image/services/image-resolver.service'
import { BoxStateWaiterService } from '../../box/services/box-state-waiter.service'
import { BoxState } from '../../box/enums/box-state.enum'
import { BOX_EVENT_CHANNEL } from '../constants/constants'
import { NotificationService } from '../../notification/services/notification.service'
import { BoxStateUpdatedEvent } from '../../box/events/box-state-updated.event'
import { JobService } from '../../box/services/job.service'
import { JobType } from '../../box/enums/job-type.enum'
import { ResourceType } from '../../box/enums/resource-type.enum'
import { BoxliteProxyController } from '../../boxlite-rest/boxlite-proxy.controller'
import { BoxAutoResumeService } from '../../box/services/box-auto-resume.service'
import { BoxDesiredState } from '../../box/enums/box-desired-state.enum'
import { createProxyMiddleware } from 'http-proxy-middleware'
import { AuditService } from '../../audit/services/audit.service'
import { startTimedEvent, withResponseInstrumentation } from './otel.decorator'

jest.mock('http-proxy-middleware', () => ({
  createProxyMiddleware: jest.fn(),
  fixRequestBody: jest.fn(),
}))

const metricExporter = new InMemoryMetricExporter(AggregationTemporality.DELTA)
const metricReader = new PeriodicExportingMetricReader({ exporter: metricExporter, exportIntervalMillis: 600_000 })
const meterProvider = new MeterProvider({ readers: [metricReader] })
const spanExporter = new InMemorySpanExporter()
const tracerProvider = new BasicTracerProvider({ spanProcessors: [new SimpleSpanProcessor(spanExporter)] })

async function histogramNames(): Promise<string[]> {
  await metricReader.forceFlush()
  return metricExporter
    .getMetrics()
    .flatMap((resource) => resource.scopeMetrics)
    .flatMap((scope) => scope.metrics)
    .map((metric) => metric.descriptor.name)
}

async function histogramPoints(name: string): Promise<any[]> {
  await metricReader.forceFlush()
  return metricExporter
    .getMetrics()
    .flatMap((resource) => resource.scopeMetrics)
    .flatMap((scope) => scope.metrics)
    .filter((metric) => metric.descriptor.name === name)
    .flatMap((metric): any[] => metric.dataPoints as any[])
}

function finishedSpans() {
  return spanExporter.getFinishedSpans()
}

function expectSpanParent(childName: string, parentName: string): void {
  const child = finishedSpans().find((span) => span.name === childName)
  const parent = finishedSpans().find((span) => span.name === parentName)
  expect(child).toBeDefined()
  expect(parent).toBeDefined()
  expect(child?.parentSpanContext?.spanId).toBe(parent?.spanContext().spanId)
  expect(child?.spanContext().traceId).toBe(parent?.spanContext().traceId)
}

describe('API timing trace relationships', () => {
  beforeAll(() => {
    context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable())
    metrics.setGlobalMeterProvider(meterProvider)
    trace.setGlobalTracerProvider(tracerProvider)
  })
  beforeEach(() => {
    metricExporter.reset()
    spanExporter.reset()
    jest.mocked(createProxyMiddleware).mockReturnValue(jest.fn() as never)
  })
  afterEach(() => jest.restoreAllMocks())
  afterAll(async () => {
    await meterProvider.shutdown()
    await tracerProvider.shutdown()
    metrics.disable()
    trace.disable()
    context.disable()
  })

  function createBoxFixture() {
    const runnerService = Object.assign(Object.create(RunnerService.prototype), {
      findAvailableRunners: async () => [{ id: 'runner-1' }],
    })
    const service = {
      organizationService: {
        readBoxCreationPolicy: async () => ({ nestedVirtualizationEnabled: false, nativeVmmEnabled: false }),
        assertOrganizationIsNotSuspended: () => undefined,
      },
      getValidatedOrDefaultRegion: async () => ({ id: 'us' }),
      getValidatedOrDefaultClass: () => 'small',
      organizationBoxLimits: {
        resolve: async () => ({ maxCpuPerBox: 100, maxMemoryPerBox: 100, maxDiskPerBox: 1000 }),
      },
      imageAdmissionService: {
        assert: ImageAdmissionService.prototype.assert,
        spendColdPullBudget: async () => undefined,
      },
      imageResolverService: { resolve: ImageResolverService.prototype.resolve },
      redis: { exists: async () => 0 },
      warmPoolService: { fetchWarmPoolBox: jest.fn() },
      assignWarmPoolBox: (BoxService.prototype as any).assignWarmPoolBox,
      resolveOutboundAllowNet: BoxService.prototype['resolveOutboundAllowNet'],
      boxLookupCacheInvalidationService: { invalidateOrgId: jest.fn() },
      secretServerClient: { storeBoxSecrets: async () => [] },
      resolveLifecyclePolicy: () => ({ autoStop: 0, autoDelete: 0, autoResume: false }),
      runnerService,
      persistOnAvailableRunner: (BoxService.prototype as any).persistOnAvailableRunner,
      boxRepository: { insert: async (box) => box, update: jest.fn() },
      eventEmitter: { emitAsync: async () => [], emit: jest.fn() },
      toBoxDto: async (box) => ({ ...box, state: BoxState.STARTED }),
      create: BoxService.prototype.create,
    }
    const controller = new BoxliteBoxController(
      service as any,
      {} as any,
      { resolveMaxCreatedBoxes: async () => undefined } as any,
      {} as any,
      {} as any,
    )

    const create = () =>
      controller.createBox(
        {
          organizationId: 'org-1',
          organization: { id: 'org-1', boxLimitedNetworkEgress: false },
          userId: 'user-1',
        } as any,
        { name: 'timing-test', image: 'base' } as any,
        Context.user(),
      )
    return { service, create }
  }

  it('nests create orchestration and runner selection under their callers', async () => {
    const { create } = createBoxFixture()
    await create()
    await expect(histogramNames()).resolves.toContain('box_create_http_duration')
    expectSpanParent('box.service_create', 'box.create_http')
    expectSpanParent('image.admission', 'box.service_create')
    expectSpanParent('image.resolve', 'box.service_create')
    expectSpanParent('box.persist_available_runner', 'box.service_create')
    expectSpanParent('box.runner_select', 'box.persist_available_runner')
    for (const name of ['box.service_create', 'box.persist_available_runner', 'box.runner_select']) {
      expect(finishedSpans().find((span) => span.name === name)?.attributes['box.runner_id']).toBe('runner-1')
    }
  })

  it('attributes a warm-pool create to the claimed runner without selecting another runner', async () => {
    const { service, create } = createBoxFixture()
    const box = { id: 'pool-box', runnerId: 'pool-runner', state: BoxState.STARTED }
    service.warmPoolService.fetchWarmPoolBox.mockResolvedValue(box)
    service.boxRepository.update.mockResolvedValue(box)

    await create()

    expectSpanParent('box.warm_pool_claim', 'box.service_create')
    expect(finishedSpans().some((span) => span.name === 'box.runner_select')).toBe(false)
    for (const name of ['box.warm_pool_claim', 'box.service_create']) {
      expect(finishedSpans().find((span) => span.name === name)?.attributes['box.runner_id']).toBe(box.runnerId)
    }
  })

  it('does not attribute a failed warm-pool claim to the create span', async () => {
    const { service, create } = createBoxFixture()
    service.warmPoolService.fetchWarmPoolBox.mockResolvedValue({ id: 'pool-box', runnerId: 'pool-runner' })
    service.boxRepository.update.mockRejectedValue(new Error('claim failed'))

    await expect(create()).rejects.toThrow('claim failed')

    expectSpanParent('box.warm_pool_claim', 'box.service_create')
    expect(
      finishedSpans().find((span) => span.name === 'box.service_create')?.attributes['box.runner_id'],
    ).toBeUndefined()
  })

  it.each([false, true])('links each shared Box lookup to its loader, failure=%s', async (fail) => {
    const findOne = jest.fn()
    if (fail) findOne.mockRejectedValue(new Error('private loader detail'))
    else findOne.mockResolvedValue({ id: 'private-key', state: BoxState.STARTED })
    const service: BoxService = Object.assign(Object.create(BoxService.prototype), { boxRepository: { findOne } })

    const results = await Promise.allSettled([1, 2, 3].map(() => service.findOneByIdOrName('private-key')))
    expect(results.every((result) => result.status === (fail ? 'rejected' : 'fulfilled'))).toBe(true)
    expect(findOne).toHaveBeenCalledTimes(1)
    const lookups = finishedSpans().filter((span) => span.name === 'box.lookup')
    const waits = finishedSpans().filter((span) => span.name === 'box.lookup_sf_wait')
    expect(waits).toHaveLength(2)
    expect(new Set(waits.map((span) => span.spanContext().traceId)).size).toBe(2)
    const leader = lookups.find((span) => span.attributes['singleflight.shared'] === false)
    expect(leader).toBeDefined()
    for (const wait of waits) {
      const caller = lookups.find((span) => span.spanContext().spanId === wait.parentSpanContext?.spanId)
      expect(caller?.attributes['singleflight.shared']).toBe(true)
      expect(wait.links.map((link) => link.context)).toEqual([leader?.spanContext()])
      expect(wait.status.code).toBe(fail ? SpanStatusCode.ERROR : SpanStatusCode.OK)
      expect(JSON.stringify([wait.status, wait.attributes, wait.events])).not.toContain('private')
    }
    const points = await histogramPoints('box_lookup_sf_wait_duration')
    expect(points).toMatchObject([{ attributes: { status: fail ? 'error' : 'success' }, value: { count: 2 } }])
  })

  it('ends only the timed-out capability wait while the shared report can still populate the cache', async () => {
    jest.useFakeTimers()
    try {
      const report = { lastChecked: new Date(), state: RunnerState.READY, nestedVirtualizationEnabled: true }
      let release!: (value: typeof report) => void
      const pending = new Promise<typeof report>((resolve) => (release = resolve))
      const findOne = jest.fn().mockReturnValue(pending)
      const adapter = Object.assign(Object.create(RunnerAdapterV2.prototype), {
        runner: { id: 'runner' },
        runnerRepository: { findOne },
        capabilityCache: new RunnerCapabilityCacheService(),
      })
      const leader = adapter.runnerInfo()
      const short = resolveNestedVirtualization(adapter, 3000)
      const long = resolveNestedVirtualization(adapter, 15000)
      await jest.advanceTimersByTimeAsync(3000)
      await expect(short).resolves.toBe(false)
      const waits = () => finishedSpans().filter((span) => span.name === 'box.runner_capability_sf_wait')
      expect(waits().map((s) => s.status.message)).toEqual(['timeout'])
      release(report)
      await expect(long).resolves.toBe(true)
      await leader
      await expect(adapter.runnerInfo()).resolves.toMatchObject({ nestedVirtualizationEnabled: true })
      expect(findOne).toHaveBeenCalledTimes(1)
      expect(waits().map((s) => s.status.code)).toEqual([SpanStatusCode.ERROR, SpanStatusCode.OK])
    } finally {
      jest.useRealTimers()
    }
  })

  it('links an exec waiting on a heartbeat, without timing other heartbeats as waiters', async () => {
    const redis = { zadd: jest.fn().mockResolvedValue(1) }
    const activity = new BoxActivityService(redis as never, {} as never, {} as never, { getOrThrow: () => 0 } as never)
    const service: BoxService = Object.assign(Object.create(BoxService.prototype), { boxActivityService: activity })
    const tracer = tracerProvider.getTracer('test')
    const update = (source: 'heartbeat' | 'request') =>
      tracer.startActiveSpan(source, async (span) => {
        try {
          await service.updateLastActivityAt('box', new Date(), false, source)
        } finally {
          span.end()
        }
      })
    await Promise.all([update('heartbeat'), update('heartbeat'), update('request')])
    expect(redis.zadd).toHaveBeenCalledTimes(1)
    const waits = finishedSpans().filter((s) => s.name === 'box.activity_update_sf_wait')
    expect(waits).toHaveLength(1)
    expectSpanParent('box.activity_update_sf_wait', 'request')
    expect(waits[0].links.map((link) => link.context.spanId)).toEqual([
      finishedSpans()
        .find((s) => s.name === 'heartbeat')
        ?.spanContext().spanId,
    ])
  })

  it('distinguishes an exec snapshot hit, fallback and disabled read', async () => {
    const getStartedExecSnapshot = jest.fn().mockResolvedValueOnce({ updatedAt: new Date() }).mockResolvedValue(null)
    const service: BoxService = Object.assign(Object.create(BoxService.prototype), {
      boxLookupCacheInvalidationService: { getStartedExecSnapshot },
      boxRepository: { manager: { create: (_entity: unknown, snapshot: unknown) => snapshot } },
    })
    jest.replaceProperty(process, 'env', { ...process.env, BOX_EXEC_SNAPSHOT_READ_ENABLED: 'true' })
    await service.findStartedExecAdmissionById('box', 'org')
    await service.findStartedExecAdmissionById('box', 'org')
    process.env.BOX_EXEC_SNAPSHOT_READ_ENABLED = 'false'
    await service.findStartedExecAdmissionById('box', 'org')
    expect(getStartedExecSnapshot).toHaveBeenCalledTimes(2)
    const reads = finishedSpans().filter((span) => span.name === 'box.exec_snapshot_lookup')
    expect(reads.map((span) => span.attributes['cache.result'])).toEqual(['hit', 'miss', 'bypass'])
  })

  it('retains transaction outcomes and one histogram while leaving nested statements unlabelled', async () => {
    const manager = { transaction: async (work: () => Promise<void>) => work() }
    new DatabaseTelemetry({ options: { type: 'postgres' }, driver: {}, manager } as never).onModuleInit()
    const tracer = tracerProvider.getTracer('test')
    const failure = new Error('private transaction data')
    const write = (fail: boolean) =>
      withPgOperation({ name: 'box.admission_finalize_pg_txn' }, () =>
        manager.transaction(async () => {
          const query = tracer.startSpan('pg.query:UPDATE')
          describePgQuery(query)
          query.end()
          if (fail) throw failure
        }),
      )
    await write(false)
    await expect(write(true)).rejects.toBe(failure)
    const transactions = finishedSpans().filter((s) => s.name === 'box.admission_finalize_pg_txn')
    expect(transactions.map((s) => s.attributes['db.transaction.outcome'])).toEqual(['commit', 'rollback'])
    expect(JSON.stringify([transactions[1].status, transactions[1].events])).not.toContain('private')
    const queries = finishedSpans().filter((s) => s.name === 'pg.query:UPDATE')
    expect(queries.map((s) => s.parentSpanContext?.spanId)).toEqual(transactions.map((s) => s.spanContext().spanId))
    expect(await histogramPoints('db_transaction_duration')).toEqual(
      expect.arrayContaining(['success', 'error'].map((status) => expect.objectContaining({ attributes: { status } }))),
    )
  })

  it('records only a pending replay connection wait, ending before a stalled Redis command', async () => {
    jest.useFakeTimers()
    const connection = {
      status: 'ready',
      on: jest.fn(),
      info: jest.fn().mockResolvedValue('maxmemory_policy:noeviction\r\n'),
      eval: jest.fn(() => new Promise(() => undefined)),
      disconnect: jest.fn(),
    }
    const replay = new BoxRequestReplayService({ duplicate: () => connection } as never)
    const tracer = tracerProvider.getTracer('test')
    const peek = (name: string) =>
      tracer.startActiveSpan(name, async (span) => {
        try {
          await replay.peekCompleted('org', 'user', 'op', name, 'fingerprint')
        } finally {
          span.end()
        }
      })
    try {
      const calls = Promise.allSettled([peek('leader'), peek('joiner')])
      await jest.advanceTimersByTimeAsync(10)
      const waits = finishedSpans().filter((s) => s.name === 'box.replay_connect_sf_wait')
      expect(waits).toHaveLength(1)
      expect(waits[0].status.code).toBe(SpanStatusCode.OK)
      const warm = Promise.allSettled([peek('warm')])
      await jest.advanceTimersByTimeAsync(1000)
      expect([...(await calls), ...(await warm)].every((r) => r.status === 'rejected')).toBe(true)
      expect(connection.info).toHaveBeenCalledTimes(1)
      expect(connection.eval).toHaveBeenCalledTimes(3)
      expectSpanParent('box.replay_connect_sf_wait', 'joiner')
      expect(finishedSpans().filter((s) => s.name.endsWith('_sf_wait'))).toHaveLength(1)
      expect(waits[0].links[0].context.spanId).toBe(
        finishedSpans()
          .find((s) => s.name === 'leader')
          ?.spanContext().spanId,
      )
    } finally {
      replay.onModuleDestroy()
      jest.useRealTimers()
    }
  })

  it('ends a shared replay connection wait once at the caller deadline', async () => {
    jest.useFakeTimers()
    const connection = {
      status: 'ready',
      on: jest.fn(),
      info: jest.fn(() => new Promise(() => undefined)),
      eval: jest.fn(),
      disconnect: jest.fn(),
    }
    const replay = new BoxRequestReplayService({ duplicate: () => connection } as never)
    try {
      const calls = Promise.allSettled(['a', 'b'].map((id) => replay.peekCompleted('org', 'user', 'op', id, 'key')))
      await jest.advanceTimersByTimeAsync(1000)
      expect((await calls).map((result) => result.status)).toEqual(['rejected', 'rejected'])
      expect(connection.info).toHaveBeenCalledTimes(1)
      expect(connection.eval).not.toHaveBeenCalled()
      const waits = finishedSpans().filter((s) => s.name === 'box.replay_connect_sf_wait')
      expect(waits.map((s) => s.status.message)).toEqual(['timeout'])
    } finally {
      replay.onModuleDestroy()
      jest.useRealTimers()
    }
  })

  it('ends a joining admission at its own quota deadline even if the repair stays pending', async () => {
    jest.useFakeTimers()
    try {
      const redis = { eval: jest.fn().mockResolvedValue([-1, 0]) }
      const locks = { acquireLease: jest.fn(() => new Promise(() => undefined)) }
      const quota = new BoxCreationQuotaService(redis as never, {} as never, {} as never, locks as never)
      const service = Object.assign(Object.create(SpeculativeCreateAdmissionService.prototype), {
        creationQuota: quota,
      })
      const start = (id: string) =>
        service.finalize({ id, organizationId: 'org' }, { maxCreatedBoxes: Promise.resolve(10) })
      const results = Promise.allSettled([start('one'), start('two')])
      await jest.advanceTimersByTimeAsync(1000)
      expect((await results).map((result) => result.status)).toEqual(['rejected', 'rejected'])
      expect(locks.acquireLease).toHaveBeenCalledTimes(1)
      const waits = finishedSpans().filter((span) => span.name === 'box.quota_repair_sf_wait')
      expect(waits).toHaveLength(1)
      expect(waits[0].status.code).toBe(SpanStatusCode.ERROR)
      expect(finishedSpans().filter((span) => span.name === 'box.admission_finalize')).toHaveLength(2)
    } finally {
      jest.useRealTimers()
    }
    expect(await histogramPoints('box_quota_repair_sf_wait_duration')).toMatchObject([
      { attributes: { status: 'timeout' }, value: { count: 1 } },
    ])
  })

  it('closes a shared subscription wait on abort and skips an already connected subscriber', async () => {
    let connect!: () => void
    const subscriber = Object.assign(new EventEmitter(), {
      status: 'ready',
      connect: () =>
        new Promise<void>((resolve) => {
          connect = resolve
        }),
      subscribe: async () => 1,
      disconnect: jest.fn(),
    })
    const service = {
      findOneByIdOrName: async () => ({ id: 'box', state: BoxState.STARTED }),
      toBoxDto: async (box) => box,
    }
    const waiter = new BoxStateWaiterService(
      service as never,
      { duplicate: () => subscriber } as never,
      { get: () => false } as never,
    )
    try {
      waiter.onModuleInit()
      const abort = new AbortController()
      const start = (signal?: AbortSignal) =>
        waiter.waitForStarted('box', 'org', 5, undefined, { id: 'box', state: BoxState.STARTING }, signal)
      const cancelled = start(abort.signal)
      abort.abort()
      await expect(cancelled).rejects.toBeDefined()
      const wait = finishedSpans().find((s) => s.name === 'box.state_subscription_sf_wait')
      expect(wait?.status.code).toBe(SpanStatusCode.ERROR)
      connect()
      await new Promise(setImmediate)
      await expect(start()).resolves.toMatchObject({ state: BoxState.STARTED })
      expect(finishedSpans().filter((s) => s.name.endsWith('_sf_wait'))).toHaveLength(1)
      expect(wait?.links).toHaveLength(1)
    } finally {
      waiter.onModuleDestroy()
    }
  })

  it('runs deletion diagnostics in the request waiting for the Box, even on a subscriber callback', async () => {
    const subscriber = Object.assign(new EventEmitter(), {
      status: 'ready',
      connect: async () => undefined,
      subscribe: async () => 1,
      disconnect: jest.fn(),
    })
    const tracer = tracerProvider.getTracer('test')
    const boxService = Object.assign(Object.create(BoxService.prototype), {
      findOneByIdOrName: async () => ({ id: 'box-1', state: BoxState.STARTING }),
      jobRepository: { findOne: async () => tracer.startSpan('diagnostic.read').end() },
    })
    const waiter = new BoxStateWaiterService(boxService, { duplicate: () => subscriber } as never, {} as never)
    try {
      const waiting = waiter.waitForStarted('box-1', 'org', 5)
      await new Promise(setImmediate)
      const box = { id: 'box-1', state: BoxState.ERROR, desiredState: BoxDesiredState.DESTROYED }
      tracer.startActiveSpan('subscriber', (span) => {
        subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box }))
        span.end()
      })
      await expect(waiting).rejects.toThrow('being deleted')
      expectSpanParent('diagnostic.read', 'box.state_wait')
    } finally {
      waiter.onModuleDestroy()
    }
  })

  it('keeps waiter, notification and job children attached to their operations', async () => {
    const subscriber = new EventEmitter() as any
    subscriber.status = 'ready'
    subscriber.connect = jest.fn().mockResolvedValue(undefined)
    subscriber.subscribe = jest.fn().mockResolvedValue(1)
    subscriber.ping = jest.fn().mockResolvedValue('PONG')
    subscriber.disconnect = jest.fn()
    const waiter = new BoxStateWaiterService(
      {
        findOneByIdOrName: jest.fn().mockResolvedValue({ id: 'box-1', state: BoxState.STARTING }),
        toBoxDto: jest.fn(async (box) => box),
      } as any,
      { duplicate: () => subscriber } as any,
      { get: () => false } as never,
    )
    const waiting = waiter.waitForStarted('box-1', 'org-1', 5)
    await new Promise((resolve) => setImmediate(resolve))
    subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box: { id: 'box-1', state: BoxState.STARTED } }))
    await waiting
    waiter.onModuleDestroy()

    expectSpanParent('box.state_subscription', 'box.state_wait')
    expectSpanParent('box.state_wait_dto', 'box.state_wait')

    const notification = new NotificationService(
      { emitBoxStateUpdated: jest.fn() } as any,
      {} as any,
      { toBoxDto: jest.fn(async (box) => box) } as any,
      { publish: jest.fn().mockResolvedValue(1) } as any,
    )
    await notification.handleBoxStateUpdated(
      new BoxStateUpdatedEvent({ id: 'box-1' } as any, BoxState.CREATING, BoxState.STARTED),
    )
    await new Promise(setImmediate)

    expectSpanParent('box.state_notification_dto', 'box.state_notification')
    expectSpanParent('box.state_notification_publish', 'box.state_notification')

    const jobs = new JobService(
      { insert: jest.fn().mockResolvedValue(undefined) } as any,
      {} as any,
      { lpush: jest.fn().mockResolvedValue(1) } as any,
      {} as any,
    )
    await jobs.createJob(null, JobType.CREATE_BOX, 'runner-1', ResourceType.BOX, 'box-1', { image: 'base' })
    expectSpanParent('box.job_notify', 'box.job_create')
  })

  it('keeps best-effort child operations under their manual timing spans', async () => {
    const activeParents: Record<string, string | undefined> = {}
    const notification = new NotificationService(
      { emitBoxStateUpdated: jest.fn() } as any,
      {} as any,
      { toBoxDto: jest.fn(async (box) => box) } as any,
      {
        publish: jest.fn(async () => {
          activeParents.notification = trace.getSpan(context.active())?.spanContext().spanId
          throw new Error('Redis unavailable')
        }),
      } as any,
    )
    await notification.handleBoxStateUpdated(
      new BoxStateUpdatedEvent({ id: 'box-1' } as any, BoxState.CREATING, BoxState.STARTED),
    )
    await new Promise(setImmediate)

    const jobs = new JobService(
      {} as any,
      {} as any,
      {
        lpush: jest.fn(async () => {
          activeParents.job = trace.getSpan(context.active())?.spanContext().spanId
          throw new Error('Redis unavailable')
        }),
      } as any,
      {} as any,
    )
    await jobs.notifyRunner('runner-1', 'job-1')

    const boxes = Object.assign(Object.create(BoxService.prototype), {
      boxActivityService: {
        updateLastActivityAt: jest.fn(async () => {
          activeParents.preview = trace.getSpan(context.active())?.spanContext().spanId
        }),
      },
      redis: { set: jest.fn().mockResolvedValue(null) },
    })
    await boxes.updateLastActivityAt('box-1', new Date(), true)

    for (const [key, spanName] of [
      ['notification', 'box.state_notification_publish'],
      ['job', 'box.job_notify'],
      ['preview', 'box.activity_update'],
    ]) {
      const operation = finishedSpans().find((span) => span.name === spanName)
      expect(operation).toBeDefined()
      expect(activeParents[key]).toBe(operation?.spanContext().spanId)
    }
    await metricReader.forceFlush()
    metricExporter.reset()
  })

  it.each(['timeout', 'abort'])(
    'closes the caller’s shared state read on %s before the loader finishes',
    async (exit) => {
      jest.useFakeTimers()
      const subscriber = Object.assign(new EventEmitter(), {
        status: 'ready',
        connect: async () => undefined,
        subscribe: async () => 1,
        disconnect: jest.fn(),
      })
      const box = { id: 'box-1', state: BoxState.CREATING }
      let release!: (value: typeof box) => void
      const pending = new Promise<typeof box>((resolve) => (release = resolve))
      const findOne = jest.fn().mockReturnValueOnce(pending).mockResolvedValue(box)
      const service: BoxService = Object.assign(Object.create(BoxService.prototype), { boxRepository: { findOne } })
      const waiter = new BoxStateWaiterService(
        service,
        { duplicate: () => subscriber } as never,
        { get: () => false } as never,
      )
      try {
        const abort = new AbortController()
        const leader = service.findOneByIdOrName(box.id, 'org', exit === 'timeout' ? true : undefined)
        const waiting = waiter.waitForStarted(box.id, 'org', 1, undefined, box, abort.signal).catch((error) => error)
        await jest.advanceTimersByTimeAsync(0)
        if (exit === 'abort') abort.abort()
        else await jest.advanceTimersByTimeAsync(3000)
        await expect(waiting).resolves.toMatchObject(exit === 'abort' ? { name: 'AbortError' } : { status: 408 })
        const waits = () => finishedSpans().filter((span) => span.name === 'box.lookup_sf_wait')
        expect(waits().map((s) => s.status.message)).toEqual([exit === 'abort' ? 'error' : 'timeout'])
        release(box)
        await expect(leader).resolves.toMatchObject(box)
        await jest.advanceTimersByTimeAsync(0)
        expect(waits()).toHaveLength(1)
        expect(findOne).toHaveBeenCalledTimes(exit === 'abort' ? 1 : 2)
      } finally {
        waiter.onModuleDestroy()
        jest.useRealTimers()
      }
    },
  )

  it('keeps timeout DTO enrichment under the original wait span', async () => {
    jest.useFakeTimers()
    try {
      const subscriber = new EventEmitter() as any
      subscriber.status = 'ready'
      subscriber.connect = jest.fn().mockResolvedValue(undefined)
      subscriber.subscribe = jest.fn().mockResolvedValue(1)
      subscriber.ping = jest.fn().mockResolvedValue('PONG')
      subscriber.disconnect = jest.fn()
      const waiter = new BoxStateWaiterService(
        {
          findOneByIdOrName: jest.fn().mockResolvedValue({ id: 'box-1', state: BoxState.CREATING }),
          toBoxDto: jest.fn(async (box) => box),
        } as any,
        { duplicate: () => subscriber } as any,
        { get: () => false } as never,
      )
      const waiting = expect(waiter.waitForStarted('box-1', 'org-1', 1)).rejects.toThrow(
        'Timed out waiting for box box-1 to reach started',
      )
      await Promise.resolve()
      await jest.advanceTimersByTimeAsync(1000)
      await waiting
      waiter.onModuleDestroy()

      expectSpanParent('box.state_wait_dto', 'box.state_wait')
    } finally {
      jest.useRealTimers()
    }
  })

  function execFixture(sync?: boolean) {
    const box = {
      id: 'box-1',
      organizationId: 'org-1',
      runnerId: 'runner-1',
      autoResume: true,
      autoStop: 0,
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      inboundEnabled: true,
    }
    const boxService = Object.assign(Object.create(BoxService.prototype), {
      boxRepository: { findOne: jest.fn().mockResolvedValue(box) },
      boxActivityService: { updateLastActivityAt: jest.fn().mockResolvedValue(undefined) },
      organizationService: { assertOrganizationIsNotSuspended: jest.fn() },
      eventEmitter: { emit: jest.fn() },
      findStartedExecAdmissionById: jest.fn().mockResolvedValue(null),
      findOneByIdOrName: BoxService.prototype.findOneByIdOrName,
      loadOneByIdOrName: (BoxService.prototype as unknown as { loadOneByIdOrName: () => unknown }).loadOneByIdOrName,
      updateLastActivityAt: BoxService.prototype.updateLastActivityAt,
      ensureStartedForProxy: BoxService.prototype.ensureStartedForProxy,
    })
    const autoResume = Object.assign(Object.create(BoxAutoResumeService.prototype), {
      boxService,
      boxStateWaiter: {},
      organizationService: { assertOrganizationIsNotSuspended: jest.fn() },
      redisLockProvider: { lock: jest.fn().mockResolvedValue(true), unlock: jest.fn().mockResolvedValue(undefined) },
    })
    const runnerService = Object.assign(Object.create(RunnerService.prototype), {
      runnerRepository: {
        findOne: jest.fn().mockResolvedValue({ apiUrl: 'http://runner.local', apiKey: 'runner-key' }),
      },
      lookupSingleflight: new Singleflight(),
      runnerLookupCache: new TtlLruCache<string, { apiUrl: string; apiKey: string }>(10_000, 3_000),
      runnerApiVersionCache: new TtlLruCache<string, string>(10_000, 60 * 60 * 1000),
    })
    const controller = new BoxliteProxyController(
      boxService as any,
      runnerService,
      autoResume,
      {} as any,
      { forTarget: () => ({}), forTransfer: () => ({}) } as never,
      { assertOrganizationIsNotSuspended: () => undefined } as never,
    )
    const req = {
      method: 'POST',
      url: '/exec',
      body: { sync },
      user: { userId: 'user-1', role: 'user', email: 'user@boxlite.dev', apiKey: {}, organizationId: 'org-1' },
      get: () => undefined,
    }
    const res = Object.assign(new EventEmitter(), {
      statusCode: 200,
      writableFinished: false,
      destroyed: false,
      closed: false,
    })

    const exec = () =>
      controller.proxyExec(
        { organizationId: 'org-1', organization: { id: 'org-1', suspended: false } } as any,
        'box-1',
        req as any,
        res as any,
        jest.fn(),
      )
    return { exec, res, autoResume, runnerService }
  }

  it('measures exec setup separately from the response and preserves parentage', async () => {
    const { exec, res } = execFixture()
    await exec()

    const beforeFinish = await histogramNames()
    expect(beforeFinish).not.toContain('box_exec_http_duration')
    expect(finishedSpans().some((span) => span.name === 'box.exec.http')).toBe(false)

    res.emit('finish')
    await new Promise(setImmediate)

    await expect(histogramNames()).resolves.toEqual(
      expect.arrayContaining([
        'box_exec_http_duration',
        'box_runner_proxy_setup_duration',
        'box_exec_http_duration',
        'box_lookup_duration',
        'box_auto_resume_duration',
        'box_runner_lookup_duration',
      ]),
    )
    expect(finishedSpans().find((span) => span.name === 'box.exec.http')?.parentSpanContext).toBeUndefined()
    expectSpanParent('box.runner_proxy_setup', 'box.exec.http')
    expect(finishedSpans().some((span) => span.name === 'box.activity_update')).toBe(false)
    expect(await histogramPoints('box_activity_update_duration')).toHaveLength(0)
    // A STARTED box takes the auto-resume fast path: nothing to start, so the
    // start spans (and their parentage) never exist for this request.
    expect(finishedSpans().some((span) => span.name === 'box.auto_resume_start')).toBe(false)
    expect(finishedSpans().some((span) => span.name === 'box.proxy_start')).toBe(false)
    expectSpanParent('box.auto_resume', 'box.runner_proxy_setup')
    expectSpanParent('box.runner_lookup', 'box.runner_proxy_setup')
    expect(finishedSpans().find((span) => span.name === 'box.lookup')?.parentSpanContext?.spanId).toBe(
      finishedSpans()
        .find((span) => span.name === 'box.runner_proxy_setup')
        ?.spanContext().spanId,
    )
  })

  it('ends a shared Runner wait when auto-resume rejects without cancelling the original read', async () => {
    const { exec, autoResume, runnerService } = execFixture(true)
    const refusal = new Error('resume refused')
    autoResume.ensureReady = jest.fn().mockRejectedValue(refusal)
    let release!: (value: null) => void
    runnerService.runnerRepository.findOne.mockReturnValue(new Promise<null>((resolve) => (release = resolve)))
    const leader = runnerService.findOne('runner-1')
    await expect(exec()).rejects.toBe(refusal)
    const waits = () => finishedSpans().filter((span) => span.name === 'box.runner_lookup_sf_wait')
    expect(waits().map((s) => s.status.code)).toEqual([SpanStatusCode.ERROR])
    release(null)
    await expect(leader).resolves.toBeNull()
    expect(runnerService.runnerRepository.findOne).toHaveBeenCalledTimes(1)
    expect(waits()).toHaveLength(1)
    expect(await histogramPoints('box_runner_lookup_sf_wait_duration')).toMatchObject([
      { attributes: { status: 'error' }, value: { count: 1 } },
    ])
  })

  it('records response audit lease acquisition and completion writes', async () => {
    const query = jest.fn().mockResolvedValue([[{ id: 'audit' }], 1])
    const service = new AuditService({} as never, { get: () => false } as never, {} as never, {} as never, {} as never)
    jest
      .spyOn(service as any, 'writeWithDeadline')
      .mockImplementation(async (_deadline, operation: any) => operation({ query }))

    const lease = await service.keepPendingLogAlive('audit')
    await lease.complete({ statusCode: 200 })

    await expect(histogramNames()).resolves.toEqual(
      expect.arrayContaining(['audit_pending_lease_duration', 'audit_pending_lease_complete_duration']),
    )
  })

  it('closes exec timing once with an error when the client disconnects', async () => {
    const response = Object.assign(new EventEmitter(), {
      statusCode: 200,
      writableFinished: false,
      destroyed: false,
      closed: false,
    })

    await expect(withResponseInstrumentation('box.exec.http', response as any, async () => 'accepted')).resolves.toBe(
      'accepted',
    )
    response.emit('close')
    response.emit('finish')
    await new Promise(setImmediate)

    const points = await histogramPoints('box_exec_http_duration')
    expect(points).toHaveLength(1)
    expect(points[0].attributes.status).toBe('error')
    expect(finishedSpans().find((span) => span.name === 'box.exec.http')?.status.code).toBe(SpanStatusCode.ERROR)
  })

  it('ends exec timing and removes listeners when proxy setup rejects', async () => {
    const response = Object.assign(new EventEmitter(), {
      statusCode: 200,
      writableFinished: false,
      destroyed: false,
      closed: false,
    })

    await expect(
      withResponseInstrumentation('box.exec.http', response as any, async () => {
        throw new Error('start failed')
      }),
    ).rejects.toThrow('start failed')

    const points = await histogramPoints('box_exec_http_duration')
    expect(points).toHaveLength(1)
    expect(points[0].attributes.status).toBe('error')
    expect(response.listenerCount('finish')).toBe(0)
    expect(response.listenerCount('close')).toBe(0)
    expect(response.listenerCount('error')).toBe(0)
  })

  it('records a timed event on its parent without dereferencing a child span', async () => {
    const parent = trace.getTracer('test').startSpan('parent')
    await context.with(trace.setSpan(context.active(), parent), async () => {
      const operation = startTimedEvent('cache.access', { 'cache.name': 'api_key' })
      operation.setAttributes({ 'cache.result': 'hit' })
      operation.finish('success', undefined, { duration_ms: 1 })
    })
    parent.end()

    expect(finishedSpans().some((span) => span.name === 'cache.access')).toBe(false)
    const event = finishedSpans()
      .find((span) => span.spanContext().spanId === parent.spanContext().spanId)
      ?.events.find((event) => event.name === 'cache.access')
    expect(event?.attributes).toMatchObject({
      'cache.name': 'api_key',
      'cache.result': 'hit',
      status: 'success',
      duration_ms: expect.any(Number),
    })
  })

  it('uses a monotonic clock for response durations', async () => {
    const response = Object.assign(new EventEmitter(), {
      statusCode: 200,
      writableFinished: false,
      destroyed: false,
      closed: false,
    })
    let wallClock = 5_000
    const dateNow = jest.spyOn(Date, 'now').mockImplementation(() => wallClock)
    const pending = withResponseInstrumentation('box.exec.http', response as any, async () => 'accepted')
    wallClock = 4_000
    await pending
    response.writableFinished = true
    response.emit('finish')
    await new Promise(setImmediate)
    dateNow.mockRestore()

    const points = await histogramPoints('box_exec_http_duration')
    expect(points).toHaveLength(1)
    expect(points[0].value.sum).toBeGreaterThanOrEqual(0)
  })

  it('reports a failed unlock as an auto-resume start error', async () => {
    const failure = new Error('unlock failed')
    const resume = new BoxAutoResumeService(
      {
        ensureStartedForProxy: async () => ({
          id: 'box-1',
          state: BoxState.STARTED,
          desiredState: BoxDesiredState.STARTED,
        }),
      } as any,
      {} as any,
      { assertOrganizationIsNotSuspended: jest.fn() } as any,
      { lock: async () => true, unlock: jest.fn().mockRejectedValue(failure) } as any,
    )

    await expect(
      resume.ensureReady({ id: 'box-1', state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED }, {
        id: 'org-1',
      } as any),
    ).rejects.toBe(failure)
    const points = await histogramPoints('box_auto_resume_start_duration')
    expect(points.map((point) => point.attributes.status)).toEqual(['error'])
  })

  it('nests auto-resume lock and wait-stopped spans under box.auto_resume with entry attribution', async () => {
    const resume = new BoxAutoResumeService(
      {
        ensureStartedForProxy: jest
          .fn()
          .mockResolvedValueOnce({ id: 'box-1', state: BoxState.STOPPING, desiredState: BoxDesiredState.STOPPED })
          .mockResolvedValueOnce({ id: 'box-1', state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED }),
      } as any,
      {
        waitForStopped: jest.fn().mockResolvedValue({ id: 'box-1', state: BoxState.STOPPED }),
        waitForStarted: jest.fn().mockResolvedValue({ id: 'box-1', state: BoxState.STARTED }),
      } as any,
      { assertOrganizationIsNotSuspended: jest.fn() } as any,
      {
        lock: jest.fn().mockResolvedValue(true),
        unlock: jest.fn().mockResolvedValue(undefined),
      } as any,
    )

    await resume.ensureReady(
      { id: 'box-1', state: BoxState.STOPPING, desiredState: BoxDesiredState.STOPPED },
      { id: 'org-1' } as any,
      undefined,
      undefined,
      false,
      'exec',
    )

    expectSpanParent('box.auto_resume_start', 'box.auto_resume')
    expectSpanParent('box.auto_resume_lock', 'box.auto_resume_start')
    expectSpanParent('box.auto_resume_wait_stopped', 'box.auto_resume')
    expect(finishedSpans().find((span) => span.name === 'box.auto_resume')?.attributes.entry).toBe('exec')
    expect(finishedSpans().find((span) => span.name === 'box.auto_resume_lock')?.attributes.entry).toBe('exec')
    expect(finishedSpans().find((span) => span.name === 'box.auto_resume_wait_stopped')?.attributes.entry).toBe('exec')
  })
})
