/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { metrics } from '@opentelemetry/api'
import {
  AggregationTemporality,
  InMemoryMetricExporter,
  MeterProvider,
  PeriodicExportingMetricReader,
} from '@opentelemetry/sdk-metrics'
import { EventEmitter } from 'node:events'
import axios from 'axios'
import { AuditService } from '../../audit/services/audit.service'
import { AuditLog } from '../../audit/entities/audit-log.entity'
import { AuditAction } from '../../audit/enums/audit-action.enum'
import { BoxState } from '../../box/enums/box-state.enum'
import { BoxStateWaiterService } from '../../box/services/box-state-waiter.service'
import { BOX_EVENT_CHANNEL } from '../constants/constants'
import { NotificationService } from '../../notification/services/notification.service'
import { BoxStateUpdatedEvent } from '../../box/events/box-state-updated.event'
import { BoxService } from '../../box/services/box.service'
import { RunnerService } from '../../box/services/runner.service'
import { RunnerAdapterV2 } from '../../box/runner-adapter/runnerAdapter.v2'
import { BoxManager } from '../../box/managers/box.manager'
import { BoxStartAction } from '../../box/managers/box-actions/box-start.action'
import { BoxCreatedEvent } from '../../box/events/box-create.event'
import { JobService } from '../../box/services/job.service'
import { JobStateHandlerService } from '../../box/services/job-state-handler.service'
import { Job } from '../../box/entities/job.entity'
import { JobStatus } from '../../box/enums/job-status.enum'
import { JobType } from '../../box/enums/job-type.enum'
import { ResourceType } from '../../box/enums/resource-type.enum'
import { BoxDesiredState } from '../../box/enums/box-desired-state.enum'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../../box/constants/box.constants'
import { BoxliteBoxController } from '../../boxlite-rest/boxlite-box.controller'
import { CommerceBoxLimitService } from '../../boxlite-rest/commerce-box-limit.service'
import { SecretServerClient } from '../../box/services/secret-server-client'
import { FilestoreInstanceResolver } from '../../box/services/filestore-instance.resolver'
import { ImageAdmissionService } from '../../image/services/image-admission.service'
import { ImageResolverService } from '../../image/services/image-resolver.service'
import { VolumeService } from '../../box/services/volume.service'
import { VolumeState } from '../../box/enums/volume-state.enum'
import { SecretCredentialService } from '../../box/services/secret-credential.service'
import { CuratedImagePinService } from '../../image/services/curated-image-pin.service'
import { OrganizationBoxLimitsService } from '../../organization/services/organization-box-limits.service'
import { BoxAutoResumeService } from '../../box/services/box-auto-resume.service'
import { Context } from '../context/context'

const exporter = new InMemoryMetricExporter(AggregationTemporality.DELTA)
const reader = new PeriodicExportingMetricReader({ exporter, exportIntervalMillis: 600_000 })
const provider = new MeterProvider({ readers: [reader] })

async function histogramNames(): Promise<string[]> {
  await reader.forceFlush()
  return exporter
    .getMetrics()
    .flatMap((resource) => resource.scopeMetrics)
    .flatMap((scope) => scope.metrics)
    .map((metric) => metric.descriptor.name)
}

async function expectHistograms(...names: string[]): Promise<void> {
  expect(await histogramNames()).toEqual(expect.arrayContaining(names))
}

async function histogramPoints(name: string): Promise<any[]> {
  await reader.forceFlush()
  return exporter
    .getMetrics()
    .flatMap((resource) => resource.scopeMetrics)
    .flatMap((scope) => scope.metrics)
    .filter((metric) => metric.descriptor.name === name)
    .flatMap((metric): any[] => metric.dataPoints as any[])
}

async function histogramCount(name: string): Promise<number> {
  const points = await histogramPoints(name)
  return points.reduce<number>((count, point) => count + (point.value.count ?? 0), 0)
}

describe('create box instrumentation contracts', () => {
  beforeAll(() => metrics.setGlobalMeterProvider(provider))
  beforeEach(() => exporter.reset())
  afterEach(() => jest.restoreAllMocks())
  afterAll(async () => {
    await provider.shutdown()
    metrics.disable()
  })

  it('records the state wait, subscription and waiter DTO stages', async () => {
    const subscriber = new EventEmitter() as any
    subscriber.status = 'ready'
    subscriber.connect = jest.fn().mockResolvedValue(undefined)
    subscriber.subscribe = jest.fn().mockResolvedValue(1)
    subscriber.ping = jest.fn().mockResolvedValue('PONG')
    subscriber.disconnect = jest.fn()
    const boxService = {
      findOneByIdOrName: jest.fn().mockResolvedValue({ id: 'box-1', state: BoxState.STARTING }),
      toBoxDto: jest.fn(async (box) => box),
    }
    const waiter = new BoxStateWaiterService(
      boxService as any,
      { duplicate: () => subscriber } as any,
      {
        get: () => false,
      } as never,
    )

    const waiting = waiter.waitForStarted('box-1', 'org-1', 5)
    await new Promise((resolve) => setImmediate(resolve))
    subscriber.emit('message', BOX_EVENT_CHANNEL, JSON.stringify({ box: { id: 'box-1', state: BoxState.STARTED } }))
    await waiting
    waiter.onModuleDestroy()

    await expectHistograms('box_state_wait_duration', 'box_state_subscription_duration', 'box_state_wait_dto_duration')
  })

  it('times notification DTO and fire-and-forget publish independently', async () => {
    let finishPublish!: (value: number) => void
    const publishing = new Promise<number>((resolve) => (finishPublish = resolve))
    const notification = new NotificationService(
      { emitBoxStateUpdated: jest.fn() } as any,
      {} as any,
      { toBoxDto: jest.fn(async (box) => box) } as any,
      { publish: jest.fn(() => publishing) } as any,
    )
    const event = new BoxStateUpdatedEvent({ id: 'box-1' } as any, BoxState.CREATING, BoxState.STARTED)

    await notification.handleBoxStateUpdated(event)
    const beforePublish = await histogramNames()
    finishPublish(1)
    await publishing
    await new Promise(setImmediate)
    const afterPublish = await histogramNames()

    expect(beforePublish).toEqual(
      expect.arrayContaining(['box_state_notification_duration', 'box_state_notification_dto_duration']),
    )
    expect(beforePublish).not.toContain('box_state_notification_publish_duration')
    expect(afterPublish).toContain('box_state_notification_publish_duration')
  })

  it('records create orchestration, event and runner dispatch stages', async () => {
    const createContext = {
      resolveOutboundAllowNet: BoxService.prototype['resolveOutboundAllowNet'],
      organizationService: {
        readBoxCreationPolicy: async () => ({ nestedVirtualizationEnabled: false, nativeVmmEnabled: false }),
      },
      organizationBoxLimits: { resolve: async () => ({}) },
      getValidatedOrDefaultRegion: async () => {
        throw new Error('stop after admission starts')
      },
    }
    await expect(
      BoxService.prototype.create.call(
        createContext as any,
        {} as any,
        { id: 'org-1', boxLimitedNetworkEgress: false } as any,
        {} as any,
      ),
    ).rejects.toThrow('stop after admission starts')

    await (BoxService.prototype as any).persistOnAvailableRunner.call(
      { runnerService: { getRandomAvailableRunner: async () => ({ id: 'runner-1' }) } },
      { privileged: false },
      {},
      async () => ({ id: 'box-1' }),
    )
    const runnerService = Object.assign(Object.create(RunnerService.prototype), {
      findAvailableRunners: async () => [{ id: 'runner-1' }],
    })
    await runnerService.getRandomAvailableRunner({})
    await expect(RunnerAdapterV2.prototype.createBox.call({} as any, { id: 'box-1' } as any, '')).rejects.toThrow(
      'has no image',
    )
    await (BoxManager.prototype as any).handleBoxCreatedEvent.call(
      { activeJobs: new Set(), syncInstanceState: async () => undefined },
      new BoxCreatedEvent({ id: 'box-1' } as any),
    )
    await (BoxStartAction.prototype as any).run.call(
      { logger: { error: jest.fn() } },
      { id: 'box-1', state: BoxState.ERROR },
      {},
    )

    await expectHistograms(
      'box_service_create_duration',
      'box_persist_available_runner_duration',
      'box_runner_select_duration',
      'box_runner_create_dispatch_duration',
      'box_created_event_duration',
      'box_start_action_duration',
    )
  })

  it('records job submission, status update and completion stages', async () => {
    const pending = new Job({
      id: 'job-1',
      type: JobType.CREATE_BOX,
      status: JobStatus.PENDING,
      runnerId: 'runner-1',
      resourceType: ResourceType.BOX,
      resourceId: 'box-1',
    })
    const runnerJobId = '6f5e9c1a-3b3d-4c5e-8f7a-9b1c2d3e4f5a'
    const manager = {
      findOne: jest.fn().mockResolvedValue(pending),
      save: jest.fn(async (_entity, value) => value),
      query: jest
        .fn()
        .mockResolvedValue([
          [{ id: runnerJobId, status: JobStatus.COMPLETED, runnerId: 'runner-1', type: JobType.CREATE_BOX }],
          1,
        ]),
    }
    const jobs = new JobService(
      {
        insert: jest.fn().mockResolvedValue(undefined),
        manager: { transaction: jest.fn(async (operation) => operation(manager)) },
      } as any,
      {} as any,
      { lpush: jest.fn().mockResolvedValue(1) } as any,
      { handleJobCompletion: jest.fn().mockResolvedValue(undefined) } as any,
    )
    await jobs.createJob(null, JobType.CREATE_BOX, 'runner-1', ResourceType.BOX, 'box-1', { image: 'base' })
    await jobs.updateJobStatus('job-1', JobStatus.IN_PROGRESS)
    expect(await histogramCount('box_job_status_update_duration')).toBe(1)
    // The runner callback path is a separate method; it must emit the same histogram.
    await jobs.updateRunnerJobStatus(runnerJobId, 'runner-1', JobStatus.COMPLETED)
    expect(await histogramCount('box_job_status_update_duration')).toBe(2)

    const boxRepository = {
      findOne: jest.fn().mockResolvedValue({
        id: 'box-1',
        organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
        desiredState: BoxDesiredState.STARTED,
      }),
      update: jest.fn().mockResolvedValue(undefined),
      completeCreateBox: jest
        .fn()
        .mockResolvedValue({ id: 'box-1', organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION }),
    }
    const handler = new JobStateHandlerService(
      boxRepository as any,
      { unlock: jest.fn().mockResolvedValue(undefined) } as any,
      {} as any,
      {} as any,
      {} as any,
    )
    await handler.handleJobCompletion(
      new Job({
        id: 'job-1',
        type: JobType.CREATE_BOX,
        status: JobStatus.COMPLETED,
        runnerId: 'runner-1',
        resourceType: ResourceType.BOX,
        resourceId: 'box-1',
      }),
    )

    await expectHistograms(
      'box_job_create_duration',
      'box_job_notify_duration',
      'box_job_status_update_duration',
      'box_create_job_completion_duration',
      'box_create_job_completion_update_duration',
    )
  })

  it('records Commerce cache/HTTP and Audit write boundaries', async () => {
    const config = {
      get: (key: string) =>
        ({
          billingApiUrl: 'https://commerce.test/api/billing',
          'usageExport.token': 'token',
        })[key],
    }
    const commerce = new CommerceBoxLimitService(
      config as any,
      { get: jest.fn().mockResolvedValue('limit:8'), set: jest.fn().mockResolvedValue('OK') } as any,
    )
    await expect(commerce.resolveMaxCreatedBoxes('org-1')).resolves.toBe(8)
    jest
      .spyOn(axios, 'get')
      .mockImplementation(async (url: string) =>
        String(url).includes('/organization/')
          ? { data: { plan: { planId: 'pro' } } }
          : { data: [{ id: 'pro', concurrencyLimit: 8 }] },
      )
    await (commerce as any).fetchMaxCreatedBoxes('org-1', 'https://commerce.test/api/billing', 'token')
    await (commerce as any).cacheResolvedLimit('cache-key', 8)

    const audit = new AuditService({} as never, { get: () => false } as never, {} as never, {} as never, {} as never)
    ;(audit as any).writeWithDeadline = jest
      .fn()
      .mockImplementationOnce(async (_timeout: number, operation: any) => operation({ insert: async () => undefined }))
      .mockResolvedValueOnce(new AuditLog({ actorId: 'actor', actorEmail: '', action: 'create' }))
    await audit.createLog({ actorId: 'actor', actorEmail: '', action: AuditAction.CREATE })
    await audit.updateLog('audit-1', {})

    await expectHistograms(
      'commerce_box_limit_resolve_duration',
      'commerce_box_limit_cache_read_duration',
      'commerce_box_limit_fetch_duration',
      'audit_create_duration',
      'audit_update_duration',
    )
    expect(await histogramNames()).not.toContain('commerce_box_limit_cache_write_duration')
  })

  it('times only the Commerce loader when another request joins its singleflight', async () => {
    let completeRead!: (value: string) => void
    const commerce = new CommerceBoxLimitService(
      {
        get: (key: string) =>
          ({
            billingApiUrl: 'https://commerce.test/api/billing',
            'usageExport.token': 'token',
          })[key],
      } as any,
      { get: jest.fn(() => new Promise<string>((resolve) => (completeRead = resolve))) } as any,
    )

    jest
      .spyOn(axios, 'get')
      .mockResolvedValueOnce({ data: [{ id: 'pro', concurrencyLimit: 8 }] })
      .mockResolvedValueOnce({ data: { plan: { planId: 'pro' } } })
    const first = commerce.resolveMaxCreatedBoxes('org-join')
    const joined = commerce.resolveMaxCreatedBoxes('org-join')
    await new Promise((resolve) => setImmediate(resolve))
    completeRead('limit:8')
    await expect(Promise.all([first, joined])).resolves.toEqual([8, 8])
    expect(await histogramCount('commerce_box_limit_resolve_duration')).toBe(1)
  })

  const defaultNet = {
    maxNetTxKbpsPerBox: 100_000,
    maxNetRxKbpsPerBox: 200_000,
    maxNetBurstBytesPerBox: 5_242_880,
    maxNetTxPpsPerBox: 15_000,
    maxNetRxPpsPerBox: 25_000,
    maxNetActiveConnectionsPerBox: 1_024,
    maxNetNewCpsPerBox: 100,
    maxNetCpsBurstPerBox: 64,
    networkPhase2Enabled: false,
  }

  it('times only the resource-limit loader when another request joins its singleflight', async () => {
    let completeRead!: (value: string | null) => void
    const limits = new OrganizationBoxLimitsService(
      {
        get: (key: string) =>
          ({ billingApiUrl: 'https://commerce.test/api/billing', 'usageExport.token': 'token', boxLimits: defaultNet })[
            key
          ],
      } as any,
      {
        get: jest.fn(() => new Promise<string | null>((resolve) => (completeRead = resolve))),
        set: jest.fn().mockResolvedValue('OK'),
      } as any,
    )
    const grant = { maxCpuPerBox: 16, maxMemoryPerBox: 32, maxDiskPerBox: 100 }
    jest.spyOn(axios, 'get').mockResolvedValue({ data: { plan: { perBoxLimits: grant } } })
    const organization = { id: 'org-join', maxCpuPerBox: 4, maxMemoryPerBox: 8, maxDiskPerBox: 10 }

    const first = limits.resolve(organization)
    const joined = limits.resolve(organization)
    await new Promise((resolve) => setImmediate(resolve))
    completeRead(null)
    await expect(Promise.all([first, joined])).resolves.toEqual([
      { ...grant, ...defaultNet },
      { ...grant, ...defaultNet },
    ])
    expect(await histogramCount('commerce_box_resource_limits_resolve_duration')).toBe(1)
  })

  it('records a resource-limit loader error when the public path fails open', async () => {
    const limits = new OrganizationBoxLimitsService(
      {
        get: (key: string) =>
          ({ billingApiUrl: 'https://commerce.test/api/billing', 'usageExport.token': 'token', boxLimits: defaultNet })[
            key
          ],
      } as any,
      { get: jest.fn().mockResolvedValue(null), set: jest.fn().mockResolvedValue('OK') } as any,
    )
    jest.spyOn(axios, 'get').mockRejectedValue(new Error('Commerce unavailable'))

    await expect(
      limits.resolve({ id: 'org-error', maxCpuPerBox: 4, maxMemoryPerBox: 8, maxDiskPerBox: 10 }),
    ).resolves.toEqual({
      maxCpuPerBox: 4,
      maxMemoryPerBox: 8,
      maxDiskPerBox: 10,
      ...defaultNet,
      networkUnverified: true,
    })
    const points = await histogramPoints('commerce_box_resource_limits_resolve_duration')
    expect(points).toHaveLength(1)
    expect(points[0].attributes.status).toBe('error')
  })

  it('records best-effort notification and job publication failures as errors', async () => {
    const notification = new NotificationService(
      { emitBoxStateUpdated: jest.fn() } as any,
      {} as any,
      { toBoxDto: jest.fn(async (box) => box) } as any,
      { publish: jest.fn().mockRejectedValue(new Error('Redis unavailable')) } as any,
    )
    await notification.handleBoxStateUpdated(
      new BoxStateUpdatedEvent({ id: 'box-1' } as any, BoxState.CREATING, BoxState.STARTED),
    )
    await new Promise(setImmediate)

    const jobs = new JobService(
      {} as any,
      {} as any,
      { lpush: jest.fn().mockRejectedValue(new Error('Redis unavailable')) } as any,
      {} as any,
    )
    await jobs.notifyRunner('runner-1', 'job-1')

    for (const name of ['box_state_notification_publish_duration', 'box_job_notify_duration']) {
      const points = await histogramPoints(name)
      expect(points).toHaveLength(1)
      expect(points[0].attributes.status).toBe('error')
    }
  })

  it('records preview observation deadlines as timeouts', async () => {
    jest.useFakeTimers()
    try {
      const service = Object.assign(Object.create(BoxService.prototype), {
        boxActivityService: { updateLastActivityAt: jest.fn(() => new Promise<void>(() => undefined)) },
        logger: { warn: jest.fn() },
      })
      const observing = service.updateLastActivityAt('box-1', new Date(), true)
      await jest.advanceTimersByTimeAsync(2_000)
      await observing
      jest.useRealTimers()

      const points = await histogramPoints('box_activity_update_duration')
      expect(points).toHaveLength(1)
      expect(points[0].attributes.status).toBe('timeout')
    } finally {
      jest.useRealTimers()
    }
  })

  it('records secret, Filestore, image, volume and credential boundaries', async () => {
    const secret = new SecretServerClient({
      get: (key: string) => ({ 'secretServer.url': 'https://secret.test', 'secretServer.devToken': undefined })[key],
    } as any)
    ;(secret as any).auth = {
      getIdTokenClient: async () => ({
        getRequestHeaders: async () => new Headers({ authorization: 'Bearer test' }),
      }),
    }
    jest.spyOn(global, 'fetch').mockResolvedValue(
      new Response(
        JSON.stringify({
          secrets: [{ name: 'first', secret_id: '11111111-1111-4111-8111-111111111111' }],
        }),
        { status: 201, headers: { 'content-type': 'application/json' } },
      ),
    )
    await (secret as any).transfer(
      'box-1',
      'org-1',
      'user-1',
      [{ name: 'first', value: 'value', hosts: [], headers: {} }],
      new AbortController().signal,
    )

    const filestore = new FilestoreInstanceResolver({} as any, () => ({
      getInstance: async () => [
        {
          state: 2,
          protocol: 2,
          networks: [{ ipAddresses: ['10.0.0.2'] }],
          fileShares: [{ name: 'share' }],
        },
      ],
    }))
    await (filestore as any).lookup('projects/p/locations/l/instances/i', 'configured', 'i')

    await ImageAdmissionService.prototype.assert.call({} as any, {} as any, 'base')
    await ImageResolverService.prototype.resolve.call({} as any, {} as any, 'base')

    const volume = { id: 'volume-1', name: 'data', state: VolumeState.READY }
    await VolumeService.prototype.validateVolumes.call(
      { volumeRepository: { find: jest.fn().mockResolvedValue([volume]) } } as any,
      'org-1',
      ['data'],
    )

    const manager = {
      query: jest
        .fn()
        .mockResolvedValueOnce([{ id: 'box-1' }])
        .mockResolvedValueOnce([{ expires_at: new Date('2026-11-26T00:00:00Z') }]),
    }
    await new SecretCredentialService({} as any).issue(
      { runnerId: 'runner-1', boxId: 'box-1', organizationId: 'org-1', secretIds: ['secret-1'] },
      manager as any,
    )
    await new CuratedImagePinService({ hget: jest.fn().mockResolvedValue(`sha256:${'a'.repeat(64)}`) } as any).refFor(
      'runner-1',
      'boxlite/base',
    )

    await expectHistograms(
      'secret_store_transfer_duration',
      'secret_store_auth_duration',
      'secret_store_http_duration',
      'filestore_lookup_duration',
      'image_admission_duration',
      'image_resolve_duration',
      'volume_validate_duration',
      'secret_credential_issue_duration',
      'image_curated_pin_duration',
    )
  })

  it('records credential issuance once when it opens its own transaction', async () => {
    const manager = {
      query: jest
        .fn()
        .mockResolvedValueOnce([{ id: 'box-1' }])
        .mockResolvedValueOnce([{ expires_at: new Date('2026-11-26T00:00:00Z') }]),
    }
    const service = new SecretCredentialService({
      transaction: jest.fn(async (operation) => operation(manager)),
    } as any)

    await service.issue({ runnerId: 'runner-1', boxId: 'box-1', organizationId: 'org-1', secretIds: ['secret-1'] })

    expect(await histogramCount('secret_credential_issue_duration')).toBe(1)
  })

  it('attributes box_state_wait_duration by caller and auto-resume stages by entry', async () => {
    const subscriber = new EventEmitter() as any
    subscriber.subscribe = jest.fn().mockResolvedValue(1)
    const waiter = new BoxStateWaiterService(
      {
        findOneByIdOrName: jest.fn().mockResolvedValue({ id: 'box-1', state: BoxState.STARTED }),
        toBoxDto: jest.fn(async (box) => box),
      } as any,
      { duplicate: () => subscriber } as any,
      { get: () => false } as never,
    )

    await waiter.waitForStarted('box-1', 'org-1', 5, undefined, undefined, undefined, 'create')
    await waiter.waitForStarted('box-1', 'org-1', 5, undefined, undefined, undefined, 'start')

    let lockAttempts = 0
    const resume = new BoxAutoResumeService(
      {
        ensureStartedForProxy: jest
          .fn()
          .mockResolvedValueOnce({ id: 'box-1', state: BoxState.STOPPING, desiredState: BoxDesiredState.STOPPED })
          .mockResolvedValueOnce({ id: 'box-1', state: BoxState.STARTING, desiredState: BoxDesiredState.STARTED }),
      } as any,
      {
        waitForStopped: jest.fn(async (id, org, timeout, caller) => {
          await waiter.waitForStarted(id, org, timeout, undefined, undefined, undefined, caller)
          return { id, state: BoxState.STOPPED }
        }),
        waitForStarted: jest.fn(async (id, org, timeout, _onStarted, _init, _sig, caller) =>
          waiter.waitForStarted(id, org, timeout, undefined, undefined, undefined, caller),
        ),
      } as any,
      { assertOrganizationIsNotSuspended: jest.fn() } as any,
      {
        lock: jest.fn(async () => ++lockAttempts >= 2),
        unlock: jest.fn().mockResolvedValue(undefined),
      } as any,
    )

    await resume.ensureReady(
      { id: 'box-1', state: BoxState.STOPPING, desiredState: BoxDesiredState.STOPPED },
      { id: 'org-1' } as any,
      undefined,
      undefined,
      false,
      'ensure_ready',
    )

    const waitPoints = await histogramPoints('box_state_wait_duration')
    expect(waitPoints.map((point) => point.attributes.caller)).toEqual(
      expect.arrayContaining(['create', 'start', 'resume']),
    )

    for (const resumeMetric of [
      'box_auto_resume_duration',
      'box_auto_resume_start_duration',
      'box_auto_resume_lock_duration',
      'box_auto_resume_wait_stopped_duration',
    ]) {
      const points = await histogramPoints(resumeMetric)
      expect(points.length).toBeGreaterThan(0)
      expect(points.every((point) => point.attributes.entry === 'ensure_ready')).toBe(true)
    }
  })

  it('counts lifecycle submissions only through the REST controller', async () => {
    const startedBox = {
      id: 'box-1',
      organizationId: 'org-1',
      region: 'us',
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      pending: false,
    }
    const stoppedBox = {
      ...startedBox,
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STOPPED,
    }
    const fakeBoxService = {
      findOne: jest.fn().mockResolvedValue(stoppedBox),
      findOneByIdOrName: jest.fn().mockResolvedValue(stoppedBox),
      lifecycleBox: jest.fn().mockResolvedValue(startedBox),
      assertCommerciallyAdmitted: jest.fn(),
      assertDeletionNotFailed: jest.fn(),
      assertBoxNotErrored: jest.fn(),
      regionService: { findOne: jest.fn().mockResolvedValue({ id: 'us' }) },
      organizationService: { assertOrganizationIsNotSuspended: jest.fn() },
      boxRepository: {
        updateWhere: jest.fn(async (_id, { updateData }) => ({ ...startedBox, ...updateData })),
        findWithCheckpointState: jest.fn().mockResolvedValue({ box: startedBox, checkpointState: null }),
        requestDestroy: jest.fn().mockResolvedValue({ ...startedBox, desiredState: BoxDesiredState.DESTROYED }),
      },
      eventEmitter: { emit: jest.fn() },
    }

    await BoxService.prototype.start.call(fakeBoxService as any, 'box-1', { id: 'org-1' } as any, Context.user(), {
      idOnly: true,
      checkBillingAdmission: () => undefined,
    })
    await BoxService.prototype.stop.call(fakeBoxService as any, 'box-1', 'org-1', Context.user())
    await BoxService.prototype.destroy.call(fakeBoxService as any, 'box-1', 'org-1', Context.user())

    const stages = ['box_start_submit_duration', 'box_stop_duration', 'box_delete_duration']
    for (const stage of stages) expect(await histogramCount(stage)).toBe(0)

    const service = {
      ...fakeBoxService,
      start: jest.fn().mockResolvedValue(startedBox),
      stop: jest.fn().mockResolvedValue(stoppedBox),
      destroy: jest.fn(),
      toBoxDto: async (box: typeof startedBox) => box,
    }
    // Only lifecycle methods and the organization are needed for these controller calls.
    const boxes = service as unknown as BoxService
    const controller = new BoxliteBoxController(boxes, {} as never, {} as never, {} as never, {} as never)
    const auth = { organizationId: 'org-1', organization: { id: 'org-1' } } as Parameters<typeof controller.startBox>[0]
    await controller.startBox(auth, 'box-1', Context.user())
    await controller.stopBox(auth, 'box-1', Context.user())
    await controller.removeBox(auth, 'box-1', Context.user())
    for (const stage of stages) expect(await histogramCount(stage)).toBe(1)
  })
})
