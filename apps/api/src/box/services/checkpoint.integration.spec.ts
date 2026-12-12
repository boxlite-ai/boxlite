import { billingAdmission } from './billing-admission'
import { BoxSecretCleanup1796083200000 } from '../../migrations/pre-deploy/1796083200000-box-secret-cleanup-migration'
import { SecretCredentialService } from './secret-credential.service'
import { AddSecretCredential1794873600000 } from '../../migrations/pre-deploy/1794873600000-add-secret-credential-migration'
// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { createHash, randomUUID } from 'node:crypto'
import type { AddressInfo } from 'node:net'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { ConfigService } from '@nestjs/config'
import { PassportModule } from '@nestjs/passport'
import { Test } from '@nestjs/testing'
import { ThrottlerModule } from '@nestjs/throttler'
import { DataSource, Repository } from 'typeorm'
import { AdminRunnerController } from '../../admin/controllers/runner.controller'
import { ApiKeyStrategy } from '../../auth/api-key.strategy'
import { JwtStrategy } from '../../auth/jwt.strategy'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { ProtectedCheckpointJobController } from '../controllers/protected-checkpoint-job.controller'
import { RunnerController } from '../controllers/runner.controller'
import { CompleteOutboundSnapshot, RunnerOutboundControl } from '../runner-adapter/outbound-control'
import { Box } from '../entities/box.entity'
import {
  CompleteOutboundControlRecord,
  CompleteReplaceIntent,
  replaceAttempt,
} from '../entities/outbound-control-record'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { Runner } from '../entities/runner.entity'
import { Checkpoint, CheckpointArchive } from '../entities/checkpoint.entity'
import { Job } from '../entities/job.entity'
import { RunnerState } from '../enums/runner-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { JobStatus } from '../enums/job-status.enum'
import { JobType } from '../enums/job-type.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { JobService } from './job.service'
import { CheckpointService } from './checkpoint.service'
import { CheckpointJobReceiver } from './checkpoint-job-receiver.service'
import { BoxMigration } from '../entities/box-migration.entity'
import { BoxMigrationState } from '../enums/box-migration-state.enum'
import { BoxliteCheckpointController } from '../../boxlite-rest/boxlite-checkpoint.controller'
import { CheckpointOperation } from '../entities/checkpoint-operation.entity'
import { CheckpointRecoverService } from './checkpoint-recover.service'
import { BoxRepository } from '../repositories/box.repository'
import { Organization } from '../../organization/entities/organization.entity'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { ServiceUnavailableException } from '@nestjs/common'
import { Image } from '../../image/entities/image.entity'
import { ImageVersion } from '../../image/entities/image-version.entity'
import { ImageAlias } from '../../image/entities/image-alias.entity'
import { ImageAliasEvent } from '../../image/entities/image-alias-event.entity'
import { ImageCatalogService } from '../../image/services/image-catalog.service'
import { catalogNameOf } from '../../image/utils/image-ref.util'
import { RegistryCredential } from '../../registry/entities/registry-credential.entity'
import { RegistriesService } from '../../registry/services/registries.service'
import { BoxService } from './box.service'
import { Context } from '../../common/context/context'
import { BoxManager } from '../managers/box.manager'
import { BoxEvents } from '../constants/box-events.constants'
import { BoxCreatedEvent } from '../events/box-create.event'
import { subscribeBusinessEvents } from '../../common/utils/business-event.util'
import type { RunnerContext } from '../../common/interfaces/runner-context.interface'
import { AddCompleteOutboundEnrollmentAndClaims1795096803000 } from '../../migrations/pre-deploy/1795096803000-add-complete-outbound-enrollment-and-claims-migration'
import { AddCompleteOutboundReleaseControl1795096806000 } from '../../migrations/pre-deploy/1795096806000-add-complete-outbound-release-control-migration'
import { AddProtectedCheckpointControl1795096807000 } from '../../migrations/pre-deploy/1795096807000-add-protected-checkpoint-control-migration'
import { AddProtectedCheckpointQueueIndexes1795096808000 } from '../../migrations/pre-deploy/1795096808000-add-protected-checkpoint-queue-indexes-migration'
import { ProtectedCheckpointJobService } from './protected-checkpoint-job.service'
import { GetRunnerParams, RunnerService } from './runner.service'
import { requireProtectedCheckpointOwner } from '../stores/protected-checkpoint.store'
import {
  fenceRunnerInstallation,
  observeRunnerReadiness,
  recordRunnerInstallation,
  runnerInstallationStatus,
} from '../stores/runner-readiness.store'
import { verifiedCompleteRunner } from '../stores/outbound-policy.store'
import { RegionService } from '../../region/services/region.service'
import { SystemRole } from '../../user/enums/system-role.enum'

const describeWithDatabase = process.env.DB_HOST ? describe : describe.skip
const schema = `checkpoint_api_${process.pid}_${randomUUID().replaceAll('-', '')}`
const organizationId = randomUUID()
const otherOrganizationId = randomUUID()

// Export and recovery scenarios span several transactions on the integration database.
jest.setTimeout(60_000)
describeWithDatabase('checkpoint create/export/upload (real PostgreSQL)', () => {
  let dataSource: DataSource
  let checkpoints: Repository<Checkpoint>
  let boxes: Repository<Box>
  let states: Repository<BoxCheckpointState>
  let jobs: Repository<Job>
  let runner: Runner
  let service: CheckpointService
  let receiver: CheckpointJobReceiver
  let recovery: CheckpointRecoverService
  let jobService: JobService
  let protectedJobs: ProtectedCheckpointJobService
  let repository: BoxRepository
  const events = { emit: jest.fn(), emitAsync: jest.fn().mockResolvedValue([]) }
  const organization = { id: organizationId } as Organization
  const resourceLimits = { resolve: jest.fn() }
  const imageAdmission = { assert: jest.fn() }
  const runnerSelection = {
    getRandomAvailableRunner: jest.fn(),
    findAvailableRunners: jest.fn(),
    getProtectedCheckpointOwner: jest.fn(),
  }
  const archiveStore = { remove: jest.fn() }
  let settings: { archivePrefix?: string; maxPerOrganization: number; enabled?: boolean; memoryEnabled?: boolean }
  const cache = {
    invalidateAndWait: jest.fn().mockResolvedValue(undefined),
    invalidateOrgId: jest.fn(),
    invalidateAuthToken: jest.fn(),
  }
  const jobNotifications: { visible: boolean; boxUnlocked: boolean }[] = []
  const uploadNotifications = { lpush: jest.fn() }

  beforeAll(async () => {
    dataSource = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema,
      entities: [
        Checkpoint,
        CheckpointOperation,
        BoxCheckpointState,
        Job,
        Box,
        BoxLastActivity,
        Runner,
        BoxMigration,
        Image,
        ImageVersion,
        ImageAlias,
        ImageAliasEvent,
        RegistryCredential,
      ],
      namingStrategy: new CustomNamingStrategy(),
      entitySkipConstructor: true,
      synchronize: false,
      extra: { options: `-c search_path=${schema},public` },
    }).initialize()
    await dataSource.query(`CREATE SCHEMA "${schema}"`)
    await dataSource.synchronize()
    const migration = dataSource.createQueryRunner()
    try {
      await new AddSecretCredential1794873600000().up(migration)
      await new BoxSecretCleanup1796083200000().up(migration)
      await migration.query(
        'ALTER TABLE "job" DROP COLUMN "completeOutboundReconciling", DROP COLUMN "checkpointCleanupRequired"',
      )
      await migration.query('ALTER TABLE "checkpoint" DROP COLUMN "captureOutbound"')
      await migration.query('ALTER TABLE "runner" DROP COLUMN "completeOutboundFence"')
      await migration.query('ALTER TABLE "runner" DROP COLUMN "completeOutboundInstallation"')
      await migration.query('ALTER TABLE "checkpoint_operation" DROP COLUMN "protectedDisposalConfirmed"')
      await new AddCompleteOutboundEnrollmentAndClaims1795096803000().up(migration)
      await new AddCompleteOutboundReleaseControl1795096806000().up(migration)
      await new AddProtectedCheckpointControl1795096807000().up(migration)
      await new AddProtectedCheckpointQueueIndexes1795096808000().up(migration)
    } finally {
      await migration.release()
    }
    checkpoints = dataSource.getRepository(Checkpoint)
    boxes = dataSource.getRepository(Box)
    states = dataSource.getRepository(BoxCheckpointState)
    jobs = dataSource.getRepository(Job)
    jobService = new JobService(
      jobs,
      { find: async () => [] } as any,
      {
        lpush: async (_queue: string, id: string) => {
          const observed = await jobs.findOneBy({ id })
          let boxUnlocked = false
          if (observed) {
            const observer = dataSource.createQueryRunner()
            await observer.startTransaction()
            try {
              await observer.query('SELECT id FROM box WHERE id = $1 FOR UPDATE NOWAIT', [observed.resourceId])
              boxUnlocked = true
            } finally {
              await observer.rollbackTransaction()
              await observer.release()
            }
          }
          jobNotifications.push({ visible: !!observed, boxUnlocked })
        },
      } as any,
      {} as any,
    )
    const config = { get: (key: string) => (key === 'checkpoint' ? settings : undefined) } as ConfigService
    service = new CheckpointService(dataSource, config, jobService, cache as any, archiveStore as never)
    receiver = new CheckpointJobReceiver(
      dataSource,
      cache as never,
      events as unknown as EventEmitter2,
      uploadNotifications as never,
    )
    protectedJobs = new ProtectedCheckpointJobService(
      dataSource,
      jobService,
      archiveStore as never,
      cache as never,
      events as unknown as EventEmitter2,
    )
    repository = new BoxRepository(dataSource, events as unknown as EventEmitter2, cache as any)
    recovery = new CheckpointRecoverService(
      service,
      jobService,
      { assertOrganizationIsNotSuspended: jest.fn() } as any,
      resourceLimits as any,
      imageAdmission as any,
      repository,
      runnerSelection as never,
      events as unknown as EventEmitter2,
    )
  })

  afterAll(async () => {
    if (!dataSource?.isInitialized) return
    try {
      await dataSource.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
    } finally {
      await dataSource.destroy()
    }
  })

  beforeEach(async () => {
    jobNotifications.length = 0
    uploadNotifications.lpush.mockReset().mockResolvedValue(1)
    await dataSource.query(
      `TRUNCATE TABLE "${schema}"."checkpoint_operation", "${schema}"."checkpoint", "${schema}"."job", "${schema}"."box", "${schema}"."runner", "${schema}"."image", "${schema}"."registry_credential" CASCADE`,
    )
    settings = { archivePrefix: 'gs://checkpoint-tests/checkpoints/', maxPerOrganization: 10, enabled: true }
    runner = new Runner({
      region: 'us',
      name: 'runner',
      apiKey: 'fixture-key',
      apiVersion: '2',
      cpu: 64,
      memoryGiB: 128,
      diskGiB: 1000,
    })
    runner.state = RunnerState.READY
    runner.apiUrl = 'http://127.0.0.1:32802'
    await dataSource.getRepository(Runner).save(runner)
    cache.invalidateAndWait.mockClear()
    events.emit.mockClear()
    events.emitAsync.mockReset().mockResolvedValue([])
    resourceLimits.resolve.mockReset().mockResolvedValue({ maxCpuPerBox: 16, maxMemoryPerBox: 128, maxDiskPerBox: 100 })
    imageAdmission.assert.mockReset().mockResolvedValue(undefined)
    runnerSelection.getRandomAvailableRunner.mockReset().mockImplementation(async () => runner)
    runnerSelection.findAvailableRunners.mockReset().mockImplementation(async () => [runner])
    runnerSelection.getProtectedCheckpointOwner
      .mockReset()
      .mockImplementation((id: string) => requireProtectedCheckpointOwner(dataSource.manager, id))
    jest.spyOn(RunnerOutboundControl.prototype, 'prepareCreate').mockImplementation(async (revision, policy) => ({
      snapshot: { revision, admission: 'extended_ipv4', policy: { ...policy, deny_net: policy.deny_net ?? [] } },
      deny_present: policy.deny_net !== undefined,
    }))
    archiveStore.remove.mockReset().mockResolvedValue(undefined)
  })

  afterEach(() => jest.restoreAllMocks())

  // Read persisted coordination separately; service responses remain plain Boxes.
  async function withCheckpointState(box: Box) {
    const state = await states.findOneBy({ boxId: box.id })
    return { ...box, activeJobId: state?.activeJobId ?? null, sequence: state?.sequence ?? 0 }
  }

  function lifecycleService(): BoxService {
    return Object.assign(Object.create(BoxService.prototype), {
      findOneByIdOrName: (id: string, organizationId: string) => boxes.findOneByOrFail({ id, organizationId }),
      boxRepository: repository,
      configService: { get: () => undefined },
      eventEmitter: events,
      logger: { debug: jest.fn() },
    })
  }

  async function source(name = 'source'): Promise<Box> {
    const box = new Box('us', name)
    Object.assign(box, {
      organizationId,
      runnerId: runner.id,
      osUser: 'boxlite',
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STOPPED,
      image: 'registry.example/app:tag',
      cpu: 4,
      mem: 8,
      disk: 12,
      env: { APP_ENV: 'test' },
      entrypoint: ['/app'],
      cmd: ['serve'],
      workingDir: '/work',
    })
    await boxes.save(box)
    return box
  }

  it.each(['disk', 'full'] as const)(
    'blocks a %s checkpoint without a job and preserves resource ownership',
    async (kind) => {
      settings.memoryEnabled = true
      const box = await source()
      billingAdmission.replace([organizationId])
      try {
        await expect(service.create(organizationId, box.id, undefined, kind)).rejects.toMatchObject({
          response: { code: 'insufficient_balance' },
        })
        await expect(service.create(randomUUID(), box.id, undefined, kind)).rejects.toMatchObject({ status: 404 })
        expect(await jobs.count()).toBe(0)
      } finally {
        billingAdmission.replace([])
      }
    },
  )

  function archive(checkpoint: Checkpoint): CheckpointArchive {
    return {
      checkpointId: checkpoint.id,
      exportJobId: checkpoint.exportJobId!,
      sourceBoxId: checkpoint.sourceBoxId,
      arcPath: checkpoint.arcPath,
      sizeBytes: 1024,
      sha256: 'a'.repeat(64),
      pinnedImage: 'registry.example/app@sha256:' + 'b'.repeat(64),
      kind: checkpoint.kind,
    }
  }

  async function finish(jobId: string, result?: unknown, status = JobStatus.COMPLETED): Promise<Job> {
    await jobs.update(jobId, {
      status,
      completedAt: new Date(),
      ...(result ? { resultMetadata: JSON.stringify(result) } : {}),
    })
    const job = await jobs.findOneByOrFail({ id: jobId })
    await receiver.handleJobCompletion(job)
    return job
  }

  async function readyCheckpoint(image?: string, suffix = ''): Promise<Checkpoint> {
    const captured = await source(`captured${suffix}`)
    if (image) await boxes.update(captured.id, { image, imageIsOrgOwned: true })
    const checkpoint = await service.create(organizationId, captured.id, `ready-base${suffix}`)
    await finish(checkpoint.exportJobId!, archive(checkpoint))
    const uploading = await service.get(organizationId, checkpoint.id)
    await finish(uploading.activeJobId!, archive(checkpoint))
    return service.get(organizationId, checkpoint.id)
  }

  async function fullSource(name?: string): Promise<Box> {
    const box = await source(name)
    await boxes.update(box.id, { state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED })
    return box
  }

  async function enableRunnerMemory(): Promise<void> {
    runner.capabilities = ['memory_checkpoint']
    await dataSource.getRepository(Runner).save(runner)
  }

  it('requires full rollout, a started source and runner capability for full capture', async () => {
    const box = await source()
    const capture = () => service.create(organizationId, box.id, undefined, 'full')
    await expect(capture()).rejects.toMatchObject({ status: 400, response: { code: 'unsupported' } })
    settings.memoryEnabled = true
    await expect(capture()).rejects.toMatchObject({ status: 409, response: { code: 'invalid_state' } })
    await boxes.update(box.id, { state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED })
    await expect(capture()).rejects.toMatchObject({
      status: 400,
      response: { message: 'Source runner does not support full checkpoints', code: 'unsupported' },
    })
    expect(await checkpoints.count()).toBe(0)
  })

  it('persists full metadata and routes restore only to a memory-capable runner', async () => {
    settings.memoryEnabled = true
    await enableRunnerMemory()
    const box = await fullSource()
    const checkpoint = await service.create(organizationId, box.id, 'full-base', 'full')
    const exportJob = await jobs.findOneByOrFail({ id: checkpoint.exportJobId! })
    expect(exportJob.getPayload()).toEqual({ checkpointId: checkpoint.id, arcPath: checkpoint.arcPath, kind: 'full' })
    expect(checkpoint).toMatchObject({ kind: 'full', memorySizeBytes: null })

    const metadata = { ...archive(checkpoint), memorySizeBytes: 0 }
    await finish(exportJob.id, metadata)
    const uploading = await service.get(organizationId, checkpoint.id)
    expect(uploading).toMatchObject({ kind: 'full', memorySizeBytes: 0, archive: metadata })
    const controller = new BoxliteCheckpointController(service)
    const auth = { organizationId } as never
    const response = await controller.get(auth, checkpoint.id)
    expect(response).toMatchObject({ kind: 'full', state: 'creating' })
    expect(response).not.toHaveProperty('memory_size_bytes')
    expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({ state: BoxState.STARTED, pending: false })
    await finish(uploading.activeJobId!, metadata)
    expect(await controller.get(auth, checkpoint.id)).toMatchObject({ state: 'ready', memory_size_bytes: 0 })

    const restore = () => recovery.createBox(organization, checkpoint.id, 'full-target', undefined)
    settings.memoryEnabled = false
    await expect(restore()).rejects.toMatchObject({ status: 400, response: { code: 'unsupported' } })
    expect(runnerSelection.getRandomAvailableRunner).not.toHaveBeenCalled()
    settings.memoryEnabled = true
    await dataSource.getRepository(Runner).update(runner.id, { capabilities: [] })
    await expect(restore()).rejects.toMatchObject({ status: 409 })
    expect(runnerSelection.getRandomAvailableRunner).toHaveBeenCalledWith(
      expect.objectContaining({ requiredCapability: 'memory_checkpoint' }),
    )
    await enableRunnerMemory()
    const target = await restore().then(withCheckpointState)
    const importJob = await jobs.findOneByOrFail({ id: target.activeJobId! })
    expect(importJob.getPayload()).toMatchObject({ kind: 'full', archive: metadata })
  })

  it.each([
    ['full', 'export', undefined],
    ['full', 'export', -1],
    ['full', 'export', Number.MAX_SAFE_INTEGER + 1],
    ['full', 'upload', 2],
    ['disk', 'export', 0],
  ] as const)('rejects invalid %s %s memory metadata (%s)', async (kind, phase, memorySizeBytes) => {
    settings.memoryEnabled = true
    await enableRunnerMemory()
    const box = await (kind === 'full' ? fullSource() : source())
    const checkpoint = await service.create(organizationId, box.id, undefined, kind)
    let jobId = checkpoint.exportJobId!
    if (phase === 'upload') {
      await finish(jobId, { ...archive(checkpoint), memorySizeBytes: 1 })
      jobId = (await service.get(organizationId, checkpoint.id)).activeJobId!
    }
    await finish(jobId, { ...archive(checkpoint), memorySizeBytes })
    expect(await service.get(organizationId, checkpoint.id)).toMatchObject({ state: 'failed', activeJobId: null })
  })

  it('rejects omitted kind on full receipts and null kind on all receipts while keeping legacy disk omission', async () => {
    settings.memoryEnabled = true
    await enableRunnerMemory()

    const fullExportBox = await fullSource('full-export-omitted-kind')
    const fullExportCp = await service.create(organizationId, fullExportBox.id, undefined, 'full')
    const { kind: _omit1, ...fullExportNoKind } = archive(fullExportCp)
    await finish(fullExportCp.exportJobId!, { ...fullExportNoKind, memorySizeBytes: 0 })
    expect(await service.get(organizationId, fullExportCp.id)).toMatchObject({ state: 'failed', activeJobId: null })

    const fullUploadBox = await fullSource('full-upload-omitted-kind')
    const fullUploadCp = await service.create(organizationId, fullUploadBox.id, undefined, 'full')
    await finish(fullUploadCp.exportJobId!, { ...archive(fullUploadCp), memorySizeBytes: 0 })
    const uploading = await service.get(organizationId, fullUploadCp.id)
    const { kind: _omit2, ...fullUploadNoKind } = archive(fullUploadCp)
    await finish(uploading.activeJobId!, { ...fullUploadNoKind, memorySizeBytes: 0 })
    expect(await service.get(organizationId, fullUploadCp.id)).toMatchObject({ state: 'failed', activeJobId: null })

    const diskBox = await source('legacy-disk-omitted-kind')
    const diskCp = await service.create(organizationId, diskBox.id)
    const { kind: _omit3, ...diskNoKind } = archive(diskCp)
    await finish(diskCp.exportJobId!, diskNoKind)
    const diskUploading = await service.get(organizationId, diskCp.id)
    await finish(diskUploading.activeJobId!, diskNoKind)
    expect(await service.get(organizationId, diskCp.id)).toMatchObject({ state: 'ready', kind: 'disk' })

    const nullKindBox = await source('null-kind')
    const nullKindCp = await service.create(organizationId, nullKindBox.id)
    await finish(nullKindCp.exportJobId!, { ...archive(nullKindCp), kind: null })
    expect(await service.get(organizationId, nullKindCp.id)).toMatchObject({ state: 'failed', activeJobId: null })
  })

  it('notifies checkpoint export and import only after their transactions commit', async () => {
    const checkpoint = await readyCheckpoint()
    await recovery.createBox(organization, checkpoint.id, 'notification-target', undefined)
    expect(jobNotifications).toEqual([
      { visible: true, boxUnlocked: true },
      { visible: true, boxUnlocked: true },
    ])
  })

  it('preserves exact MiB through checkpoint capture and new-Box recovery', async () => {
    const original = await source('memory-source')
    Object.assign(original, { mem: 1, memoryMib: 300 })
    await boxes.save(original)
    const captured = await service.create(organizationId, original.id, 'memory-checkpoint')
    await finish(captured.exportJobId!, archive(captured))
    const uploading = await service.get(organizationId, captured.id)
    await finish(uploading.activeJobId!, archive(captured))
    const checkpoint = await service.get(organizationId, captured.id)
    expect(checkpoint.environment).toMatchObject({ mem: 1, memoryMib: 300 })
    const target = await recovery.createBox(organization, checkpoint.id, 'memory-restored', undefined)
    expect(await boxes.findOneByOrFail({ id: target.id })).toMatchObject({ mem: 1, memoryMib: 300 })
  })

  it.each(['success', 'failed', 'invalid-receipt'])(
    'records the committed checkpoint-create outcome once for %s',
    async (outcome) => {
      const checkpoint = await readyCheckpoint()
      const admitted = await recovery
        .createBox(organization, checkpoint.id, 'event-target', undefined)
        .then(withCheckpointState)
      const operation = await dataSource
        .getRepository(CheckpointOperation)
        .findOneByOrFail({ jobId: admitted.activeJobId! })
      const observed: Readonly<Record<string, string>>[] = []
      const dispose = subscribeBusinessEvents((event) => observed.push(event))
      try {
        const receipt =
          outcome === 'success'
            ? {
                operationId: operation.id,
                targetSequence: operation.sequence,
                nativeId: 'restored-native',
              }
            : undefined
        const job = await finish(
          operation.jobId,
          receipt,
          outcome === 'failed' ? JobStatus.FAILED : JobStatus.COMPLETED,
        )
        await receiver.handleJobCompletion(job)
        await receiver.reconcile()
        expect(observed.filter((event) => event['event.name'] === 'box.create')).toEqual([
          expect.objectContaining({
            'event.name': 'box.create',
            'event.outcome': outcome === 'success' ? 'success' : 'exception',
            'correlation.id': admitted.id,
            'job.id': job.id,
            'job.completed_at': job.completedAt!.toISOString(),
            'event.timestamp': job.completedAt!.toISOString(),
            'event.id': expect.any(String),
          }),
        ])
        const uses = observed.filter((event) => event['event.name'] === 'cloud.feature.use')
        expect(uses).toEqual(
          outcome === 'success'
            ? [
                expect.objectContaining({
                  'feature.name': 'checkpoint',
                  'feature.evidence': 'box_restored',
                  'organization.id': organizationId,
                  'correlation.id': admitted.id,
                  'event.timestamp': job.completedAt!.toISOString(),
                }),
              ]
            : [],
        )
        if (uses.length) expect(uses[0]['event.id']).not.toBe(observed[0]['event.id'])
        expect(await boxes.findOneByOrFail({ id: admitted.id })).toMatchObject({
          state: outcome === 'success' ? BoxState.STOPPED : BoxState.ERROR,
        })
      } finally {
        dispose()
      }
    },
  )

  it('records archive readiness only after an owned upload succeeds, once across replay', async () => {
    const box = await source()
    const checkpoint = await service.create(organizationId, box.id, 'ready-evidence')
    const observed: Readonly<Record<string, string>>[] = []
    const dispose = subscribeBusinessEvents((event) => {
      if (event['event.name'] === 'cloud.feature.use') observed.push(event)
    })
    try {
      await finish(checkpoint.exportJobId!, archive(checkpoint))
      expect(observed).toEqual([])
      const uploading = await service.get(organizationId, checkpoint.id)
      const job = await finish(uploading.activeJobId!, archive(checkpoint))
      await receiver.handleJobCompletion(job)
      expect(observed).toEqual([
        expect.objectContaining({
          'feature.name': 'checkpoint',
          'feature.evidence': 'archive_ready',
          'correlation.id': box.id,
          'organization.id': organizationId,
          'event.timestamp': job.completedAt!.toISOString(),
        }),
      ])
      expect(observed[0]['user.id']).toBeUndefined()
    } finally {
      dispose()
    }
  })

  it('prefers the exact Box ID over a colliding name during capture', async () => {
    const target = await source('exact-source')
    const shadow = await source(target.id)
    await boxes.update(target.id, { name: 'updated-exact-source', env: { ROLE: 'exact-source' } })
    const captured = await service.create(organizationId, target.id, 'id-selected-source')
    expect(captured.sourceBoxId).toBe(target.id)
    expect(captured.environment.env).toEqual({ ROLE: 'exact-source' })
    expect(await jobs.findOneByOrFail({ id: captured.exportJobId! })).toMatchObject({ resourceId: target.id })
    expect((await boxes.findOneByOrFail({ id: shadow.id })).pending).toBe(false)
  })

  async function protectedSource(snapshot: Partial<CompleteOutboundSnapshot> = {}) {
    const box = await source('complete-outbound-source')
    await boxes.update(box.id, {
      completeOutboundControl: {
        version: 2,
        committed: {
          revision: randomUUID(),
          admission: 'extended_ipv4',
          policy: { mode: 'enabled', allow_net: [], deny_net: [] },
          ...snapshot,
        },
      },
    })
    return box
  }

  async function expectBlockedBy(pid: number) {
    let waiting = false
    for (let attempt = 0; attempt < 100 && !waiting; attempt++) {
      const [row] = await dataSource.query(
        'SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))) AS waiting',
        [pid],
      )
      waiting = row.waiting
      if (!waiting) await new Promise((resolve) => setTimeout(resolve, 5))
    }
    expect(waiting).toBe(true)
  }

  it('captures only the settled policy after waiting for each replacement transaction', async () => {
    await enrollProtectedRunner()
    const [{ lease_id: runnerLeaseId }] = await dataSource.query(
      'SELECT lease_id FROM complete_outbound_runner_enrollment WHERE runner_id = $1',
      [runner.id],
    )
    const previous: CompleteOutboundSnapshot = {
      revision: randomUUID(),
      admission: 'extended_ipv4',
      policy: { mode: 'enabled', allow_net: ['192.0.2.1'], deny_net: [] },
    }
    const box = await protectedSource(previous)
    const committed: CompleteOutboundSnapshot = {
      revision: randomUUID(),
      admission: 'extended_ipv4',
      policy: { mode: 'enabled', allow_net: ['198.51.100.0/24'], deny_net: ['198.51.100.9'] },
    }
    const pending: CompleteReplaceIntent = {
      kind: 'replace',
      incarnation: randomUUID(),
      attemptId: randomUUID(),
      generation: 1,
      runnerId: runner.id,
      runnerLeaseId,
      previousProtected: true,
      candidate: { snapshot: committed, deny_present: true },
    }
    const finalization = {
      attempt: replaceAttempt(pending, previous),
      runnerId: runner.id,
      runnerLeaseId,
      retainProtection: true,
    }

    async function captureBehindWriter(control: CompleteOutboundControlRecord) {
      const writer = dataSource.createQueryRunner()
      await writer.connect()
      try {
        await writer.startTransaction()
        const [{ pid }] = await writer.query('SELECT pg_backend_pid() AS pid')
        await writer.manager.update(Box, box.id, { completeOutboundControl: control, completeOutboundGeneration: 1 })
        const capture = service.create(organizationId, box.id)
        // Attach the rejection handler before the lock check so an early rejection is reported.
        const result = Promise.allSettled([capture])
        await expectBlockedBy(pid)
        await writer.commitTransaction()
        const [outcome] = await result
        if (outcome.status === 'rejected') throw outcome.reason
        return outcome.value
      } finally {
        if (writer.isTransactionActive) await writer.rollbackTransaction()
        await writer.release()
      }
    }

    for (const control of [
      { committed: previous, pending },
      { committed, finalization },
    ]) {
      await expect(captureBehindWriter({ version: 2, ...control })).rejects.toMatchObject({
        status: 409,
        message: 'Checkpoint source outbound policy is unresolved',
      })
      expect(await checkpoints.count()).toBe(0)
      expect(await jobs.count()).toBe(0)
    }
    const checkpoint = await captureBehindWriter({ version: 2, committed })
    const saved = await checkpoints.findOneByOrFail({ id: checkpoint.id })
    const job = await jobs.findOneByOrFail({ id: saved.exportJobId! })
    expect(saved.captureOutbound).toEqual(committed)
    expect(job.type).toBe(JobType.EXPORT_PROTECTED_CHECKPOINT)
    expect(job.getPayload()).toEqual(expect.objectContaining({ captureOutbound: committed, sourceGeneration: 1 }))
  })

  it('refuses capture when a protected source has no committed policy or active operation', async () => {
    await enrollProtectedRunner()
    const box = await source()
    await boxes.update(box.id, { completeOutboundControl: { version: 2, committed: null } })

    await expect(service.create(organizationId, box.id)).rejects.toMatchObject({
      status: 503,
      message: 'Stored complete outbound control metadata is invalid',
    })
    expect(await jobs.count()).toBe(0)
    expect(await checkpoints.count()).toBe(0)
    expect(await states.findOneBy({ boxId: box.id })).toBeNull()
    expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({ state: BoxState.STOPPED, pending: false })
  })

  it('refuses protected checkpoint capture without an enrolled Runner', async () => {
    const protectedBox = await protectedSource()
    await expect(service.create(organizationId, protectedBox.id)).rejects.toMatchObject({
      status: 503,
    })
    expect(await jobs.count()).toBe(0)
    expect(await checkpoints.count()).toBe(0)
    expect(await states.findOneBy({ boxId: protectedBox.id })).toBeNull()
  })

  it('admits each Runner independently after both installed artifact digests match', async () => {
    const peer = Object.assign(
      new Runner({
        region: 'us',
        name: 'peer',
        apiKey: 'peer-key',
        apiVersion: '2',
        cpu: 64,
        memoryGiB: 128,
        diskGiB: 1000,
      }),
      { state: RunnerState.READY },
    )
    await dataSource.getRepository(Runner).save(peer)
    const evidence = {
      version: 'fixture',
      runner_sha256: 'a'.repeat(64),
      runtime_sha256: 'b'.repeat(64),
      token_sha256: 'c'.repeat(64),
    }
    const observe = (current: Runner, proof: unknown, credential = current) =>
      dataSource.transaction((manager) =>
        observeRunnerReadiness(manager, { role: 'runner', runnerId: current.id, runner: credential }, proof),
      )
    const eligible = async () => {
      const rows: { runner_id: string }[] = await dataSource.query(
        'SELECT runner_id FROM complete_outbound_runner_enrollment WHERE expires_at > clock_timestamp() ORDER BY runner_id',
      )
      return rows.map(({ runner_id }) => runner_id)
    }

    await observe(runner, evidence)
    expect(await eligible()).toEqual([])
    for (const current of [runner, peer]) {
      await dataSource.transaction((manager) => recordRunnerInstallation(manager, current.id, evidence))
    }
    await observe(runner, evidence, peer)
    expect(await eligible()).toEqual([])
    await observe(runner, evidence)
    await observe(peer, { ...evidence, runtime_sha256: 'd'.repeat(64) })
    expect(await eligible()).toEqual([runner.id])
    const status = (current: Runner) =>
      dataSource.transaction((manager) => runnerInstallationStatus(manager, current.id))
    await expect(status(runner)).resolves.toEqual({ ready: true, busy: false, fence: null })
    await expect(status(peer)).resolves.toEqual({ ready: false, busy: false, fence: null })
    await observe(peer, evidence)
    expect(await eligible()).toEqual([runner.id, peer.id].sort())
    const older = randomUUID()
    const fence = randomUUID()
    await dataSource.transaction((manager) => fenceRunnerInstallation(manager, runner.id, older))
    await expect(
      dataSource.transaction((manager) => fenceRunnerInstallation(manager, runner.id, fence)),
    ).rejects.toMatchObject({ status: 409 })
    await dataSource.transaction((manager) => fenceRunnerInstallation(manager, runner.id, older))
    await observe(runner, evidence)
    await expect(status(runner)).resolves.toEqual({ ready: false, busy: false, fence: older })
    await expect(
      dataSource.transaction((manager) => verifiedCompleteRunner(manager, runner.id, undefined, false, true)),
    ).rejects.toMatchObject({ status: 503 })
    await expect(
      dataSource.transaction((manager) => verifiedCompleteRunner(manager, runner.id)),
    ).resolves.toMatchObject({ runner: { id: runner.id } })
    await expect(
      dataSource.transaction((manager) => recordRunnerInstallation(manager, runner.id, { ...evidence, fence })),
    ).rejects.toMatchObject({ status: 409 })
    await dataSource.transaction((manager) =>
      recordRunnerInstallation(manager, runner.id, { ...evidence, fence: older }),
    )
    await expect(
      dataSource.transaction((manager) => verifiedCompleteRunner(manager, runner.id, undefined, false, true)),
    ).resolves.toMatchObject({ runner: { id: runner.id } })
    await observe(runner, { ...evidence, runner_sha256: 'e'.repeat(64) })
    expect(await eligible()).toEqual([peer.id])
  })

  const leaseToken = 'p'.repeat(48)
  const writer = {
    provider: 'gcp',
    project: 'test-project',
    zone: 'test-zone',
    instanceId: '123',
    workDiskIds: ['456'],
  }

  it('keeps a concurrent writer out and qualifies a late Runner from a settled assignment', async () => {
    const runners = dataSource.getRepository(Runner)
    runner.apiUrl = 'http://10.0.0.10:3003'
    await runners.save(runner)
    const peer = await runners.save(
      Object.assign(
        new Runner({
          region: 'us',
          name: 'late-runner',
          apiKey: 'late-runner-key',
          apiVersion: '0',
          apiUrl: 'http://10.0.0.11:3003',
          cpu: 64,
          memoryGiB: 128,
          diskGiB: 1000,
        }),
        { state: RunnerState.READY },
      ),
    )
    const rollout: RunnerService = Object.assign(Object.create(RunnerService.prototype), {
      runnerRepository: runners,
      dataSource,
    })
    const fence = randomUUID()
    const competingFence = randomUUID()
    const evidence = {
      version: 'installed-version',
      runner_sha256: 'a'.repeat(64),
      runtime_sha256: 'b'.repeat(64),
      token_sha256: 'c'.repeat(64),
    }
    const measure = jest.spyOn(globalThis, 'fetch').mockResolvedValue(new Response(null, { status: 503 }))
    const observe = (current: Runner, proof = evidence) =>
      rollout.observeOutboundReadiness({ role: 'runner', runnerId: current.id, runner: current }, proof)
    const assignment = (host: string) => ({ host, writer, fence, version: evidence.version })

    await rollout.fenceOutboundInstallation([peer.id], fence)
    await expect(rollout.fenceOutboundInstallation([runner.id, peer.id], competingFence)).rejects.toMatchObject({
      status: 409,
    })
    await expect(rollout.outboundInstallationStatus(runner.id)).resolves.toMatchObject({ fence: null })
    await rollout.fenceOutboundInstallation([runner.id, peer.id], fence)
    await observe(peer)
    expect(measure).not.toHaveBeenCalled()

    await rollout.recordOutboundInstallation(runner.id, assignment('10.0.0.10'))
    await expect(rollout.fenceOutboundInstallation([runner.id, peer.id], fence)).resolves.toEqual({ settled: true })
    await rollout.recordOutboundInstallation(peer.id, assignment('10.0.0.11'))
    expect(measure).not.toHaveBeenCalled()
    await observe(peer)
    await expect(rollout.outboundInstallationStatus(peer.id)).resolves.toMatchObject({ fence, ready: false })

    measure.mockImplementation(async () => Response.json(evidence))
    await observe(runner)
    await expect(rollout.outboundInstallationStatus(runner.id)).resolves.toMatchObject({ fence: null, ready: true })
    await observe(peer, { ...evidence, runtime_sha256: 'd'.repeat(64) })
    await expect(rollout.outboundInstallationStatus(peer.id)).resolves.toMatchObject({ fence, ready: false })

    await observe(peer)
    await expect(rollout.outboundInstallationStatus(peer.id)).resolves.toMatchObject({ fence: null, ready: true })
    expect(measure).toHaveBeenLastCalledWith(
      'http://10.0.0.11:3003/v1/runner/complete-outbound/readiness',
      expect.objectContaining({ headers: { Authorization: 'Bearer late-runner-key' }, redirect: 'error' }),
    )
    await expect(rollout.recordOutboundInstallation(peer.id, assignment('10.0.0.11'))).resolves.toBeUndefined()
    await expect(rollout.fenceOutboundInstallation([peer.id], fence)).resolves.toEqual({ settled: true })
    await expect(rollout.outboundInstallationStatus(peer.id)).resolves.toMatchObject({ fence: null, ready: true })
    await rollout.fenceOutboundInstallation([peer.id], competingFence)
    await expect(rollout.recordOutboundInstallation(peer.id, assignment('10.0.0.11'))).rejects.toMatchObject({
      status: 409,
    })
  })

  const deletionProof = (type: string, targetId: string) => ({
    project: writer.project,
    zone: writer.zone,
    targetId,
    status: 'DONE',
    operationType: 'delete',
    targetLink: `/projects/${writer.project}/zones/${writer.zone}/${type}/fixture`,
  })

  async function enrollProtectedRunner(current = runner): Promise<RunnerContext> {
    await dataSource.query(
      `INSERT INTO complete_outbound_runner_enrollment
      (runner_id, lease_id, token_sha256, runner_key_sha256, verified_floor, expires_at, protected_checkpoint_identity)
      VALUES ($1, $2, $3, $4, 'protected-test', clock_timestamp() + interval '1 hour', $5)`,
      [
        current.id,
        randomUUID(),
        createHash('sha256').update(leaseToken).digest('hex'),
        createHash('sha256').update(current.apiKey).digest('hex'),
        JSON.stringify(writer),
      ],
    )
    return { role: 'runner', runnerId: current.id, runner: current } as RunnerContext
  }

  async function exportProtectedCheckpoint(worker: RunnerContext, checkpoint: Checkpoint) {
    const job = await protectedJobs.claim(worker, leaseToken)
    expect(job).toMatchObject({ id: checkpoint.exportJobId, type: JobType.EXPORT_PROTECTED_CHECKPOINT })
    await protectedJobs.authorize(worker, leaseToken, job!.id, false)
    await protectedJobs.accept(worker, leaseToken, job!.id, {
      kind: job!.type,
      outcome: 'completed',
      captureOutbound: checkpoint.captureOutbound,
      archive: archive(checkpoint),
    })
    return service.get(organizationId, checkpoint.id)
  }

  async function readyProtectedCheckpoint(worker: RunnerContext, checkpoint: Checkpoint) {
    const uploading = await exportProtectedCheckpoint(worker, checkpoint)
    const upload = await protectedJobs.claim(worker, leaseToken)
    await protectedJobs.accept(worker, leaseToken, upload!.id, {
      kind: upload!.type,
      outcome: 'completed',
      archive: uploading.archive,
      captureOutbound: checkpoint.captureOutbound,
    })
    await protectedJobs.accept(worker, leaseToken, upload!.id, { kind: upload!.type, outcome: 'cleaned' })
  }

  it('finds the IPv6 restore target beyond the ordinary shortlist even with IPv4-only rules', async () => {
    const worker = await enrollProtectedRunner()
    const runnerRepository = dataSource.getRepository(Runner)
    const enrolled = async (name: string, changes: Partial<Runner>) => {
      const candidate = await runnerRepository.save({
        ...runner,
        id: randomUUID(),
        name,
        apiKey: `key-${name}`,
        ...changes,
      })
      await enrollProtectedRunner(candidate)
      return candidate
    }
    const dualStack = await enrolled('dual-stack-runner', { availabilityScore: 1 })
    const ipv6 = { interface: 'eth0', guest: 'fd42:424f:584c:1::2', gateway: 'fd42:424f:584c:1::1' } as const
    const policy: CompleteOutboundSnapshot['policy'] = { mode: 'enabled', allow_net: ['192.0.2.7:443'], deny_net: [] }
    const original = await protectedSource({ admission: 'extended_dual_stack', ipv6, policy })
    const checkpoint = await service.create(organizationId, original.id)
    await readyProtectedCheckpoint(worker, checkpoint)

    const prepare = jest.mocked(RunnerOutboundControl.prototype.prepareCreate)
    runnerSelection.findAvailableRunners.mockResolvedValueOnce([runner])
    await expect(
      recovery.createBox(organization, checkpoint.id, 'no-qualified-runner', undefined),
    ).rejects.toMatchObject({ status: 503 })
    expect(await boxes.findOneBy({ name: 'no-qualified-runner' })).toBeNull()
    expect(await jobs.countBy({ type: JobType.IMPORT_PROTECTED_CHECKPOINT })).toBe(0)

    const ipv4Pool: Runner[] = []
    for (let i = 0; i < 10; i++) ipv4Pool.push(await enrolled(`ipv4-${i}`, { availabilityScore: 100 }))
    const placement = new RunnerService(
      { find: async () => [dualStack, ...ipv4Pool] } as never,
      {} as never,
      repository,
      {} as never,
      { getOrThrow: () => 0 } as never,
      {} as never,
      events as never,
      dataSource,
      {} as never,
    )
    runnerSelection.findAvailableRunners.mockImplementationOnce((params: GetRunnerParams) =>
      placement.findAvailableRunners(params),
    )
    let probed = 0
    prepare.mockImplementation(async (revision, requested) => {
      const qualified = ++probed > ipv4Pool.length
      return {
        snapshot: {
          revision,
          admission: qualified ? 'extended_dual_stack' : 'extended_ipv4',
          ipv6: qualified ? ipv6 : undefined,
          policy: { ...requested, deny_net: [] },
        },
        deny_present: requested.deny_net !== undefined,
      }
    })
    const copy = await recovery.createBox(organization, checkpoint.id, 'qualified-copy', undefined)
    expect(copy.runnerId).toBe(dualStack.id)
    expect(probed).toBe(11)
    const job = await jobs.findOneByOrFail({ type: JobType.IMPORT_PROTECTED_CHECKPOINT, resourceId: copy.id })
    expect(job.getPayload()).toMatchObject({
      restore: { targetOutbound: { admission: 'extended_dual_stack', ipv6, policy } },
    })

    const small = await enrolled('small-runner', { cpu: 2 })
    const stale = await enrolled('stale-runner', {})
    stale.apiKey = 'rotated-fixture-key'
    await runnerRepository.save(stale)
    runnerSelection.findAvailableRunners.mockResolvedValueOnce([small, stale, dualStack])
    prepare.mockClear()
    const healthy = await recovery.createBox(organization, checkpoint.id, 'healthy-copy', undefined)
    expect(healthy.runnerId).toBe(dualStack.id)
    expect(prepare).toHaveBeenCalledTimes(1)
  })

  it('requires a Runner bearer and matching lease at each protected checkpoint HTTP route', async () => {
    await enrollProtectedRunner()
    const source = await protectedSource()
    const checkpoint = await service.create(organizationId, source.id)
    const config = { get: (name: string) => (name === 'proxy.apiKey' ? 'checkpoint-proxy-test-key' : undefined) }
    const module = await Test.createTestingModule({
      imports: [PassportModule.register({ session: false })],
      controllers: [ProtectedCheckpointJobController],
      providers: [
        { provide: ProtectedCheckpointJobService, useValue: protectedJobs },
        {
          provide: ApiKeyStrategy,
          useFactory: () =>
            new ApiKeyStrategy(
              { get: async () => null } as never,
              { getApiKeyByValue: async () => null } as never,
              {} as never,
              config as never,
              { findByApiKey: (apiKey: string) => dataSource.getRepository(Runner).findOneBy({ apiKey }) } as never,
              { findOneByProxyApiKey: async () => null } as never,
            ),
        },
        {
          provide: JwtStrategy,
          useFactory: () =>
            new JwtStrategy(
              { issuer: 'http://127.0.0.1', audience: 'checkpoint-test', jwksUri: 'http://127.0.0.1/jwks' },
              {} as never,
              config as never,
              {} as never,
            ),
        },
      ],
    }).compile()
    const app = module.createNestApplication()
    try {
      app.setGlobalPrefix('api')
      await app.listen(0, '127.0.0.1')
      const { port } = app.getHttpServer().address() as AddressInfo
      const request = (path: string, bearer?: string, lease = leaseToken, proof?: object) =>
        fetch(`http://127.0.0.1:${port}/api/jobs/protected-checkpoints/${path}`, {
          method: 'POST',
          headers: {
            'content-type': 'application/json',
            'x-boxlite-complete-lease': lease,
            ...(bearer ? { authorization: `Bearer ${bearer}` } : {}),
          },
          ...(proof ? { body: JSON.stringify(proof) } : {}),
        })
      const { exportJobId } = checkpoint
      const failed = { kind: JobType.EXPORT_PROTECTED_CHECKPOINT, outcome: 'failed' }
      for (const path of ['claim', `${exportJobId}/start`, `${exportJobId}/receipt`, `${exportJobId}/cleanup`]) {
        const proof = path.endsWith('/receipt') ? failed : undefined
        expect((await request(path, undefined, leaseToken, proof)).status).toBe(401)
        expect((await request(path, 'checkpoint-proxy-test-key', leaseToken, proof)).status).toBe(401)
        expect((await request(path, runner.apiKey, 'x'.repeat(48), proof)).status).toBe(403)
      }
      expect(await jobs.findOneByOrFail({ id: exportJobId! })).toMatchObject({ status: JobStatus.PENDING })
      const claim = await request('claim', runner.apiKey)
      expect(claim.status).toBe(200)
      expect(await claim.json()).toMatchObject({ job: { id: exportJobId } })
      expect((await request(`${exportJobId}/start`, runner.apiKey)).status).toBe(204)
      expect((await request(`${exportJobId}/cleanup`, runner.apiKey)).status).toBe(409)
      expect((await request(`${exportJobId}/receipt`, runner.apiKey, leaseToken, failed)).status).toBe(204)
      expect((await request(`${exportJobId}/cleanup`, runner.apiKey)).status).toBe(204)
      const cleaned = { ...failed, outcome: 'cleaned' }
      expect((await request(`${exportJobId}/receipt`, runner.apiKey, leaseToken, cleaned)).status).toBe(204)
      expect(await jobs.findOneByOrFail({ id: exportJobId! })).toMatchObject({
        status: JobStatus.FAILED,
        checkpointCleanupRequired: false,
      })
    } finally {
      await app.close()
    }
  })

  it('restricts installation and fencing to administrators and readiness to the authenticated Runner', async () => {
    const runners = dataSource.getRepository(Runner)
    runner.apiUrl = 'http://10.0.0.10:3003'
    await runners.save(runner)
    const rollout: RunnerService = Object.assign(Object.create(RunnerService.prototype), {
      runnerRepository: runners,
      dataSource,
    })
    const adminId = randomUUID()
    const adminKey = 'checkpoint-admin-test-key'
    const proxyKey = 'checkpoint-proxy-test-key'
    const redis = { get: async () => null }
    const config = { get: (name: string) => (name === 'proxy.apiKey' ? proxyKey : undefined) }
    const regions = { findOneByProxyApiKey: async () => null }
    const module = await Test.createTestingModule({
      imports: [PassportModule.register({ session: false }), ThrottlerModule.forRoot([{ limit: 100, ttl: 60000 }])],
      controllers: [AdminRunnerController, RunnerController],
      providers: [
        { provide: RunnerService, useValue: rollout },
        { provide: RegionService, useValue: regions },
        { provide: BoxService, useValue: {} },
        {
          provide: ApiKeyStrategy,
          useFactory: () =>
            new ApiKeyStrategy(
              redis as never,
              {
                getApiKeyByValue: async (value: string) =>
                  value === adminKey ? { userId: adminId, organizationId, name: 'admin-http-fixture' } : null,
                updateLastUsedAt: async () => undefined,
              } as never,
              { findOne: async () => ({ id: adminId, role: SystemRole.ADMIN, email: 'admin@example.test' }) } as never,
              config as never,
              { findByApiKey: (apiKey: string) => runners.findOneBy({ apiKey }) } as never,
              regions as never,
            ),
        },
        {
          provide: JwtStrategy,
          useFactory: () =>
            new JwtStrategy(
              { issuer: 'http://127.0.0.1', audience: 'checkpoint-test', jwksUri: 'http://127.0.0.1/jwks' },
              {} as never,
              config as never,
              {} as never,
            ),
        },
        { provide: getRedisConnectionToken('throttler'), useValue: redis },
      ],
    }).compile()
    const app = module.createNestApplication()
    const requestOverLoopback = globalThis.fetch
    try {
      app.setGlobalPrefix('api')
      await app.listen(0, '127.0.0.1')
      const { port } = app.getHttpServer().address() as AddressInfo
      const request = (method: string, path: string, bearer?: string, body?: object) =>
        requestOverLoopback(`http://127.0.0.1:${port}/api/${path}`, {
          method,
          headers: {
            'content-type': 'application/json',
            ...(bearer ? { authorization: `Bearer ${bearer}` } : {}),
          },
          ...(body ? { body: JSON.stringify(body) } : {}),
        })
      const fence = randomUUID()
      const evidence = {
        version: 'installed-version',
        runner_sha256: 'a'.repeat(64),
        runtime_sha256: 'b'.repeat(64),
        token_sha256: 'c'.repeat(64),
      }
      const fenceRoute = `admin/runners/complete-outbound/fence/${fence}`
      const installationRoute = `admin/runners/${runner.id}/complete-outbound/installation`
      const readinessRoute = 'runners/complete-outbound/readiness'
      const fenceBody = { runnerIds: [runner.id] }
      const assignment = { host: '10.0.0.10', fence, version: evidence.version, writer }

      expect((await request('PUT', fenceRoute, undefined, fenceBody)).status).toBe(401)
      expect((await request('PUT', fenceRoute, runner.apiKey, fenceBody)).status).toBe(403)
      expect(await runners.findOneByOrFail({ id: runner.id })).toMatchObject({ completeOutboundFence: null })
      expect((await request('PUT', fenceRoute, adminKey, fenceBody)).status).toBe(200)

      expect((await request('PUT', installationRoute, undefined, assignment)).status).toBe(401)
      expect((await request('PUT', installationRoute, runner.apiKey, assignment)).status).toBe(403)
      expect(await runners.findOneByOrFail({ id: runner.id })).toMatchObject({ completeOutboundInstallation: null })
      expect((await request('PUT', installationRoute, adminKey, assignment)).status).toBe(204)
      expect((await request('GET', installationRoute)).status).toBe(401)
      expect((await request('GET', installationRoute, runner.apiKey)).status).toBe(403)
      const installing = await request('GET', installationRoute, adminKey)
      expect(installing.status).toBe(200)
      expect(await installing.json()).toMatchObject({ ready: false, fence })

      const measure = jest.spyOn(globalThis, 'fetch').mockImplementation(async () => Response.json(evidence))
      for (const bearer of [undefined, proxyKey, adminKey]) {
        expect((await request('POST', readinessRoute, bearer, { evidence })).status).toBe(401)
      }
      expect(measure).not.toHaveBeenCalled()
      expect((await request('POST', readinessRoute, runner.apiKey, { evidence })).status).toBe(204)
      expect(measure).toHaveBeenCalledTimes(1)
      const installed = await request('GET', installationRoute, adminKey)
      expect(installed.status).toBe(200)
      expect(await installed.json()).toMatchObject({ ready: true, fence: null })
    } finally {
      await app.close()
    }
  })

  it.each(['completed', 'failed'] as const)(
    'publishes committed source admission after a %s protected export',
    async (outcome) => {
      const worker = await enrollProtectedRunner()
      const original = await protectedSource()
      const checkpoint = await service.create(organizationId, original.id)
      expect(cache.invalidateAndWait).toHaveBeenLastCalledWith(
        expect.objectContaining({ id: original.id, pending: true }),
      )
      await boxes
        .createQueryBuilder()
        .update(Box)
        .set({ updatedAt: () => "clock_timestamp() + interval '1 minute'" })
        .where({ id: original.id })
        .execute()
      const before = await boxes.findOneByOrFail({ id: original.id })
      const job = await protectedJobs.claim(worker, leaseToken)
      expect(job).toMatchObject({ id: checkpoint.exportJobId })

      let published = false
      cache.invalidateAndWait.mockImplementationOnce(async (snapshot) => {
        const committed = await boxes.findOneByOrFail({ id: original.id })
        expect(snapshot).toMatchObject({ id: original.id, pending: false, updatedAt: committed.updatedAt })
        published = true
      })
      try {
        await protectedJobs.accept(worker, leaseToken, job!.id, {
          kind: job!.type,
          outcome,
          captureOutbound: checkpoint.captureOutbound,
          archive: archive(checkpoint),
        })
        const after = await boxes.findOneByOrFail({ id: original.id })
        expect(after.pending).toBe(false)
        expect(published).toBe(true)
        expect(after.updatedAt.getTime()).toBeGreaterThan(before.updatedAt.getTime())
      } finally {
        cache.invalidateAndWait.mockReset()
      }
    },
  )

  it('captures the committed policy and restores it after source deletion through owned jobs', async () => {
    const worker = await enrollProtectedRunner()
    const original = await protectedSource()
    settings.memoryEnabled = true
    await expect(service.create(organizationId, original.id, undefined, 'full')).rejects.toMatchObject({
      status: 409,
      response: { code: 'complete_policy_required' },
    })
    expect(await jobs.count()).toBe(0)
    const checkpoint = await service.create(organizationId, original.id)
    expect(checkpoint.captureOutbound?.policy.deny_net).toEqual([])
    expect(await jobService.findPendingJobsForRunner(runner.id)).toEqual([])
    const before = await jobService.findOne(checkpoint.exportJobId!)
    await expect(
      jobService.updateRunnerJobStatus(checkpoint.exportJobId!, runner.id, JobStatus.IN_PROGRESS),
    ).rejects.toMatchObject({ status: 409 })
    expect(await jobService.findOne(checkpoint.exportJobId!)).toEqual(before)
    await expect(jobService.updateJobStatus(checkpoint.exportJobId!, JobStatus.IN_PROGRESS)).rejects.toMatchObject({
      status: 409,
    })
    await jobs.update(checkpoint.exportJobId!, { status: JobStatus.IN_PROGRESS })
    expect(await jobs.findOneByOrFail({ id: checkpoint.exportJobId! })).toMatchObject({ status: JobStatus.PENDING })
    await expect(protectedJobs.claim(worker, 'x'.repeat(48))).rejects.toMatchObject({ status: 403 })
    const uploading = await exportProtectedCheckpoint(worker, checkpoint)
    await boxes.delete(original.id)
    const upload = await protectedJobs.claim(worker, leaseToken)
    expect(upload).toMatchObject({ id: uploading.activeJobId, type: JobType.UPLOAD_PROTECTED_CHECKPOINT })
    await protectedJobs.accept(worker, leaseToken, upload!.id, {
      kind: upload!.type,
      outcome: 'completed',
      captureOutbound: checkpoint.captureOutbound,
      archive: uploading.archive,
    })
    expect(await protectedJobs.claim(worker, leaseToken)).toMatchObject({
      id: upload!.id,
      cleanup: true,
      cleanupPublished: true,
    })
    await protectedJobs.accept(worker, leaseToken, upload!.id, { kind: upload!.type, outcome: 'cleaned' })

    const restored = await recovery.createBox(organization, checkpoint.id, 'protected-copy', undefined)
    expect(restored.state).toBe(BoxState.RESTORING)
    const job = await protectedJobs.claim(worker, leaseToken)
    expect(job).toMatchObject({ type: JobType.IMPORT_PROTECTED_CHECKPOINT })
    const expected = job!.payload.restore!.targetOutbound
    expect(expected.policy).toEqual(checkpoint.captureOutbound?.policy)
    expect(expected.revision).not.toBe(checkpoint.captureOutbound?.revision)
    expect(await boxes.findOneByOrFail({ id: restored.id })).toMatchObject({ state: BoxState.RESTORING })
    await protectedJobs.accept(worker, leaseToken, job!.id, {
      kind: job!.type,
      outcome: 'completed',
      nativeId: 'native-protected-copy',
      operationId: job!.payload.restore!.operationId,
      targetSequence: job!.payload.restore!.targetSequence,
      targetOutbound: expected,
    })
    const persisted = await boxes
      .createQueryBuilder('box')
      .addSelect('box.completeOutboundControl')
      .where({ id: restored.id })
      .getOneOrFail()
    expect(persisted.state).toBe(BoxState.STOPPED)
    expect(persisted.desiredState).toBe(BoxDesiredState.STARTED)
    expect(persisted.pending).toBe(true)
    expect(persisted.completeOutboundControl?.committed).toEqual(expected)
  })

  it.each(['retirement', 'expiry'])('fences an import receipt waiting across Runner %s', async (mode) => {
    const worker = await enrollProtectedRunner()
    const original = await protectedSource()
    const checkpoint = await service.create(organizationId, original.id)
    await readyProtectedCheckpoint(worker, checkpoint)
    const copy = await recovery.createBox(organization, checkpoint.id, 'protected-copy', undefined)
    const job = (await protectedJobs.claim(worker, leaseToken))!
    const restore = job.payload.restore!
    const blocker = dataSource.createQueryRunner()
    await blocker.connect()
    await blocker.startTransaction()
    const [{ pid }] = await blocker.query('SELECT pg_backend_pid() AS pid')
    const [lease] =
      mode === 'expiry'
        ? await dataSource.query(
            `WITH updated AS (UPDATE complete_outbound_runner_enrollment
              SET expires_at = clock_timestamp() + interval '2 seconds' WHERE runner_id = $1 RETURNING expires_at)
              SELECT expires_at FROM updated`,
            [runner.id],
          )
        : await blocker.query(
            "UPDATE complete_outbound_runner_enrollment SET protected_checkpoint_retirement = '{}' WHERE runner_id = $1",
            [runner.id],
          )
    await blocker.query('SELECT id FROM "job" WHERE id = $1 FOR UPDATE', [job.id])
    const receipt = protectedJobs
      .accept(worker, leaseToken, job.id, {
        kind: job.type,
        outcome: 'completed',
        nativeId: 'protected-copy',
        operationId: restore.operationId,
        targetSequence: restore.targetSequence,
        targetOutbound: restore.targetOutbound,
      })
      .then(
        () => 204,
        (error) => error.status,
      )
    try {
      await expectBlockedBy(pid)
      if (mode === 'expiry') {
        await blocker.query('SELECT pg_sleep(GREATEST(0, extract(epoch FROM ($1::timestamptz - clock_timestamp()))))', [
          lease.expires_at,
        ])
      }
    } finally {
      await blocker.commitTransaction()
      await blocker.release()
    }
    expect(await receipt).toBe(409)
    expect(await boxes.findOneByOrFail({ id: copy.id })).toMatchObject({ state: BoxState.RESTORING })
  })

  it('retries cleanup without starving another protected checkpoint', async () => {
    const worker = await enrollProtectedRunner()
    const original = await protectedSource()
    const failed = await service.create(organizationId, original.id)
    const job = (await protectedJobs.claim(worker, leaseToken))!
    expect(job.id).toBe(failed.exportJobId)
    await protectedJobs.accept(worker, leaseToken, job.id, { kind: job.type, outcome: 'failed' })

    const followup = await service.create(organizationId, original.id)
    await expect(protectedJobs.claim(worker, leaseToken)).resolves.toMatchObject({ id: job.id, cleanup: true })
    // The worker polls again without acknowledging a failed disposal.
    await expect(protectedJobs.claim(worker, leaseToken)).resolves.toMatchObject({
      id: followup.exportJobId,
      cleanup: false,
    })
    await expect(protectedJobs.claim(worker, leaseToken)).resolves.toMatchObject({ id: job.id, cleanup: true })
    expect(await jobs.findOneByOrFail({ id: job.id })).toMatchObject({ checkpointCleanupRequired: true })
  })

  it('uses partial queue indexes instead of scanning completed ordinary jobs', async () => {
    const worker = await enrollProtectedRunner()
    await dataSource.query(
      `INSERT INTO "job" (id, version, type, status, "runnerId", "resourceType", "resourceId", "completedAt")
       SELECT gen_random_uuid(), 1, 'CREATE_BOX', 'COMPLETED', $1, 'BOX', gen_random_uuid(), clock_timestamp()
       FROM generate_series(1, 30000)`,
      [runner.id],
    )
    await dataSource.query('ANALYZE "job"')
    const logger = jest.spyOn(dataSource.logger, 'logQuery')
    try {
      await expect(protectedJobs.claim(worker, leaseToken)).resolves.toBeNull()
      await protectedJobs.reconcile()
      const selects = logger.mock.calls.filter(([sql]) => sql.startsWith('SELECT') && sql.includes('AS "job_id"'))
      expect(selects).toHaveLength(2)
      const plans = await Promise.all(
        selects.map(([sql, parameters]) =>
          dataSource.query(`EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) ${sql}`, parameters),
        ),
      )
      for (const [result] of plans) {
        const [{ Plan }] = result['QUERY PLAN']
        expect(Plan['Shared Hit Blocks'] + Plan['Shared Read Blocks']).toBeLessThan(32)
        expect(JSON.stringify(Plan)).toMatch(/"Index Name":"idx_job_protected_checkpoint_(claim|reconcile)"/)
      }
    } finally {
      logger.mockRestore()
    }
  })

  it('fences a rejected protected export and keeps its artifact owned until valid cleanup', async () => {
    const worker = await enrollProtectedRunner()
    const original = await protectedSource()
    const checkpoint = await service.create(organizationId, original.id)
    const job = await protectedJobs.claim(worker, leaseToken)
    const receipt = {
      kind: job!.type,
      outcome: 'completed',
      archive: archive(checkpoint),
      captureOutbound: {
        ...checkpoint.captureOutbound,
        policy: { mode: 'enabled', allow_net: [], deny_net: ['192.0.2.7'] },
      },
    }
    await expect(protectedJobs.accept(worker, leaseToken, job!.id, receipt)).rejects.toMatchObject({ status: 409 })
    expect(await service.get(organizationId, checkpoint.id)).toMatchObject({ state: 'failed', activeJobId: job!.id })
    expect(await states.findOneByOrFail({ boxId: original.id })).toMatchObject({ activeJobId: null })
    expect(await boxes.findOneByOrFail({ id: original.id })).toMatchObject({ state: BoxState.STOPPED, pending: false })
    expect(await jobs.count()).toBe(1)
    expect(await protectedJobs.claim(worker, leaseToken)).toMatchObject({ cleanup: true, cleanupPublished: false })
    await expect(protectedJobs.authorize(worker, leaseToken, job!.id, false)).rejects.toMatchObject({ status: 409 })
    await protectedJobs.authorize(worker, leaseToken, job!.id, true)
    await protectedJobs.accept(worker, leaseToken, job!.id, { kind: job!.type, outcome: 'cleaned' })
    expect(await service.get(organizationId, checkpoint.id)).toMatchObject({ state: 'failed', activeJobId: null })
    await expect(protectedJobs.accept(worker, leaseToken, job!.id, receipt)).rejects.toMatchObject({ status: 409 })
  })

  it('lets the same writer reconnect and clear its cleanup hold after its lease expires', async () => {
    const worker = await enrollProtectedRunner()
    const original = await protectedSource()
    const checkpoint = await service.create(organizationId, original.id)
    const uploading = await exportProtectedCheckpoint(worker, checkpoint)
    await dataSource.query(
      'UPDATE complete_outbound_runner_enrollment SET expires_at = clock_timestamp() WHERE runner_id = $1',
      [runner.id],
    )

    await protectedJobs.reconcile()
    expect(await service.get(organizationId, checkpoint.id)).toMatchObject({
      state: 'failed',
      activeJobId: uploading.activeJobId,
    })
    expect(archiveStore.remove).not.toHaveBeenCalled()

    const cleanup = await protectedJobs.claim(worker, leaseToken)
    expect(cleanup).toMatchObject({ id: uploading.activeJobId, cleanup: true })
    await protectedJobs.authorize(worker, leaseToken, cleanup!.id, true)
    await protectedJobs.accept(worker, leaseToken, cleanup!.id, { kind: cleanup!.type, outcome: 'cleaned' })
    expect(await jobs.findOneByOrFail({ id: cleanup!.id })).toMatchObject({ checkpointCleanupRequired: false })
    expect(await service.get(organizationId, checkpoint.id)).toMatchObject({ state: 'failed', activeJobId: null })
    const [enrollment] = await dataSource.query(
      'SELECT protected_checkpoint_retirement FROM complete_outbound_runner_enrollment WHERE runner_id = $1',
      [runner.id],
    )
    expect(enrollment.protected_checkpoint_retirement).toBeNull()
  })

  it('keeps an expired upload owned until the disconnected writer and volume are retired', async () => {
    const worker = await enrollProtectedRunner()
    const original = await protectedSource()
    const checkpoint = await service.create(organizationId, original.id)
    const uploading = await exportProtectedCheckpoint(worker, checkpoint)
    await dataSource.query(
      'UPDATE complete_outbound_runner_enrollment SET expires_at = clock_timestamp() WHERE runner_id = $1',
      [runner.id],
    )
    await dataSource.getRepository(Runner).update(runner.id, { state: RunnerState.DECOMMISSIONED })
    await protectedJobs.reconcile()
    expect(await jobs.findOneByOrFail({ id: uploading.activeJobId! })).toMatchObject({
      status: JobStatus.FAILED,
      checkpointCleanupRequired: true,
    })
    const recordRetirement = (instanceId: string, disks: unknown[]) =>
      dataSource.query(
        'UPDATE complete_outbound_runner_enrollment SET protected_checkpoint_retirement = $1 WHERE runner_id = $2',
        [JSON.stringify({ instance: deletionProof('instances', instanceId), disks }), runner.id],
      )
    const retired = async (instanceId: string, disks: unknown[]) => {
      await recordRetirement(instanceId, disks)
      await protectedJobs.reconcile()
    }
    await retired('124', [deletionProof('disks', '456')])
    await retired('123', [])
    expect(archiveStore.remove).not.toHaveBeenCalled()
    expect(await service.get(organizationId, checkpoint.id)).toMatchObject({
      state: 'failed',
      activeJobId: uploading.activeJobId,
    })
    let entered!: () => void
    let release!: () => void
    const removing = new Promise<void>((resolve) => (entered = resolve))
    const blocked = new Promise<void>((resolve) => (release = resolve))
    archiveStore.remove.mockImplementationOnce(async () => {
      entered()
      await blocked
      throw new ServiceUnavailableException('storage unavailable')
    })
    const reconciling = retired('123', [deletionProof('disks', '456')])
    try {
      await Promise.race([
        removing,
        reconciling.then(() => {
          throw new Error('Retired writer cleanup did not reach object storage')
        }),
      ])
      await dataSource.transaction(async (manager) => {
        await manager.query("SET LOCAL lock_timeout = '750ms'")
        await manager.update(Runner, runner.id, { unschedulable: true })
      })
      expect(await service.get(organizationId, checkpoint.id)).toMatchObject({
        state: 'failed',
        activeJobId: uploading.activeJobId,
      })
    } finally {
      release()
      await reconciling
    }
    expect(await jobs.findOneByOrFail({ id: uploading.activeJobId! })).toMatchObject({
      checkpointCleanupRequired: true,
    })
    archiveStore.remove.mockImplementationOnce(async () => {
      await recordRetirement('124', [deletionProof('disks', '456')])
    })
    await protectedJobs.reconcile()
    expect(await jobs.findOneByOrFail({ id: uploading.activeJobId! })).toMatchObject({
      checkpointCleanupRequired: true,
    })

    await retired('123', [deletionProof('disks', '456')])
    expect(archiveStore.remove).toHaveBeenCalledWith(expect.objectContaining({ id: checkpoint.id }), true)
    expect(await service.get(organizationId, checkpoint.id)).toMatchObject({ state: 'failed', activeJobId: null })
  })

  it.each([false, true])(
    'fences new restore claims while allowing an already claimed import to settle (%s)',
    async (claimed) => {
      const worker = await enrollProtectedRunner()
      const original = await protectedSource()
      const checkpoint = await service.create(organizationId, original.id)
      await readyProtectedCheckpoint(worker, checkpoint)
      const copy = await recovery.createBox(organization, checkpoint.id, 'protected-copy', undefined)
      const kind = JobType.IMPORT_PROTECTED_CHECKPOINT
      const importJob = await jobs.findOneByOrFail({ type: kind, resourceId: copy.id })
      if (claimed) expect(await protectedJobs.claim(worker, leaseToken)).toMatchObject({ id: importJob.id })
      await dataSource.getRepository(Runner).update(runner.id, { draining: true })
      await protectedJobs.reconcile()
      if (claimed) {
        const claim = await protectedJobs.claim(worker, leaseToken)
        expect(claim).toMatchObject({ id: importJob.id, cleanup: false })
        const restore = claim!.payload.restore!
        await protectedJobs.authorize(worker, leaseToken, importJob.id, false)
        await protectedJobs.accept(worker, leaseToken, importJob.id, {
          kind,
          outcome: 'completed',
          nativeId: 'protected-copy',
          operationId: restore.operationId,
          targetSequence: restore.targetSequence,
          targetOutbound: restore.targetOutbound,
        })
        expect(await jobs.findOneByOrFail({ id: importJob.id })).toMatchObject({ status: JobStatus.COMPLETED })
        expect(await boxes.findOneByOrFail({ id: copy.id })).toMatchObject({ state: BoxState.STOPPED })
      } else {
        expect(await protectedJobs.claim(worker, leaseToken)).toBeNull()
        expect(await jobs.findOneByOrFail({ id: importJob.id })).toMatchObject({ status: JobStatus.PENDING })
        await dataSource.getRepository(Runner).update(runner.id, { draining: false })
        expect(await protectedJobs.claim(worker, leaseToken)).toMatchObject({ id: importJob.id })
      }
    },
  )

  it.each(['unclaimed', 'cleaned', 'deleted-before-cleanup'])(
    'releases a failed protected restore and its checkpoint use after %s',
    async (scenario) => {
      const worker = await enrollProtectedRunner()
      const original = await protectedSource()
      const checkpoint = await service.create(organizationId, original.id)
      await readyProtectedCheckpoint(worker, checkpoint)
      const copy = await recovery.createBox(organization, checkpoint.id, 'protected-copy', undefined)
      const kind = JobType.IMPORT_PROTECTED_CHECKPOINT
      const restore = await jobs.findOneByOrFail({ type: kind, resourceId: copy.id })
      const destroy = () => lifecycleService().destroy(copy.id, organizationId, Context.user())
      if (scenario === 'unclaimed') {
        await dataSource.query(
          'UPDATE complete_outbound_runner_enrollment SET expires_at = clock_timestamp() WHERE runner_id = $1',
          [runner.id],
        )
        await protectedJobs.reconcile()
      } else {
        expect(await protectedJobs.claim(worker, leaseToken)).toMatchObject({ id: restore.id })
        if (scenario === 'deleted-before-cleanup') {
          await destroy()
          await boxes.update(copy.id, { state: BoxState.DESTROYED })
          await expect(service.remove(organizationId, checkpoint.id)).rejects.toMatchObject({ status: 409 })
          await expect(protectedJobs.authorize(worker, leaseToken, restore.id, false)).rejects.toMatchObject({
            status: 409,
          })
          await protectedJobs.reconcile()
        } else {
          await protectedJobs.accept(worker, leaseToken, restore.id, { kind, outcome: 'failed' })
        }
        expect(await jobs.findOneByOrFail({ id: restore.id })).toMatchObject({
          status: JobStatus.FAILED,
          checkpointCleanupRequired: true,
        })
        await protectedJobs.accept(worker, leaseToken, restore.id, { kind, outcome: 'cleaned' })
      }
      if (scenario !== 'deleted-before-cleanup') {
        await expect(destroy()).resolves.toMatchObject({ desiredState: BoxDesiredState.DESTROYED })
        await boxes.update(copy.id, { state: BoxState.DESTROYED })
      }
      await service.remove(organizationId, checkpoint.id)
      expect(await checkpoints.findOneBy({ id: checkpoint.id })).toBeNull()
    },
  )

  it.each([false, true])(
    'releases restores on a retired Runner when deletion happens first: %s',
    async (deleteFirst) => {
      const worker = await enrollProtectedRunner()
      const original = await protectedSource()
      const checkpoint = await service.create(organizationId, original.id)
      await readyProtectedCheckpoint(worker, checkpoint)
      const copy = await recovery.createBox(organization, checkpoint.id, 'protected-copy', undefined)
      const restore = await protectedJobs.claim(worker, leaseToken)
      expect(restore).toMatchObject({ type: JobType.IMPORT_PROTECTED_CHECKPOINT, resourceId: copy.id })
      const destroy = () => lifecycleService().destroy(copy.id, organizationId, Context.user())
      if (deleteFirst) await destroy()
      await dataSource.query(
        'UPDATE complete_outbound_runner_enrollment SET expires_at = clock_timestamp(), protected_checkpoint_retirement = $1 WHERE runner_id = $2',
        [
          JSON.stringify({ instance: deletionProof('instances', '123'), disks: [deletionProof('disks', '456')] }),
          runner.id,
        ],
      )
      await dataSource.getRepository(Runner).update(runner.id, { state: RunnerState.DECOMMISSIONED })
      await protectedJobs.reconcile()
      await protectedJobs.reconcile()
      if (!deleteFirst) await destroy()
      expect(await boxes.findOneByOrFail({ id: copy.id })).toMatchObject({
        state: BoxState.DESTROYED,
        desiredState: BoxDesiredState.DESTROYED,
        pending: false,
      })
      await service.remove(organizationId, checkpoint.id)
      expect(await checkpoints.findOneBy({ id: checkpoint.id })).toBeNull()
    },
  )

  it('marks only the legacy Box for drain migration', async () => {
    await protectedSource()
    const legacyBox = await source('legacy-source')
    expect(await repository.markParkedBoxesForExport([runner.id])).toBe(1)
    const migrations = await dataSource.getRepository(BoxMigration).find()
    expect(migrations.map(({ boxId }) => boxId)).toEqual([legacyBox.id])
  })

  async function legacyCheckpointNameCollision() {
    const checkpoint = await readyCheckpoint()
    const id = randomUUID()
    const arcPath = `${settings.archivePrefix}${organizationId}/${id}/archive.boxlite`
    const shadow = await checkpoints.save(
      checkpoints.create({
        ...checkpoint,
        id,
        name: checkpoint.id,
        arcPath,
        archive: { ...checkpoint.archive!, checkpointId: id, arcPath },
      }),
    )
    // A normal update changes heap order; identifier precedence must not depend on it.
    await checkpoints.update(checkpoint.id, { updatedAt: new Date() })
    return { checkpoint, shadow }
  }

  it('prefers the exact checkpoint ID over a legacy colliding name when reading', async () => {
    const { checkpoint } = await legacyCheckpointNameCollision()
    expect((await service.get(organizationId, checkpoint.id)).id).toBe(checkpoint.id)
  })

  it('prefers the exact checkpoint ID over a legacy colliding name when importing', async () => {
    const { checkpoint } = await legacyCheckpointNameCollision()
    const created = await recovery.createBox(organization, checkpoint.id, 'exact-import', undefined)
    expect(await dataSource.getRepository(CheckpointOperation).findOneByOrFail({ boxId: created.id })).toMatchObject({
      checkpointId: checkpoint.id,
    })
  })

  it('prefers the exact checkpoint ID over a legacy colliding name when deleting', async () => {
    const { checkpoint, shadow } = await legacyCheckpointNameCollision()
    await service.remove(organizationId, checkpoint.id)
    expect(archiveStore.remove).toHaveBeenCalledWith(expect.objectContaining({ id: checkpoint.id }))
    expect(await checkpoints.findOneBy({ id: checkpoint.id })).toBeNull()
    expect(await checkpoints.findOneBy({ id: shadow.id })).not.toBeNull()
  })

  it('rejects a checkpoint name that collides with an existing checkpoint ID', async () => {
    const checkpoint = await readyCheckpoint()
    const box = await source('name-collision-source')
    const previousJobs = await jobs.count()
    await expect(service.create(organizationId, box.id, checkpoint.id)).rejects.toMatchObject({ status: 409 })
    expect(await checkpoints.count()).toBe(1)
    expect(await jobs.count()).toBe(previousJobs)
    expect((await boxes.findOneByOrFail({ id: box.id })).pending).toBe(false)
  })

  it('emits BoxCreatedEvent only after checkpoint import admission commits', async () => {
    const checkpoint = await readyCheckpoint()
    events.emitAsync.mockImplementation(async (type: string, event: BoxCreatedEvent) => {
      expect(type).toBe(BoxEvents.CREATED)
      expect(event).toBeInstanceOf(BoxCreatedEvent)
      const operation = await dataSource.getRepository(CheckpointOperation).findOneByOrFail({ boxId: event.box.id })
      expect(await boxes.findOneByOrFail({ id: event.box.id })).toMatchObject({ state: BoxState.RESTORING })
      expect(await jobs.findOneByOrFail({ id: operation.jobId })).toMatchObject({ resourceId: event.box.id })
      return []
    })
    const created = await recovery.createBox(organization, checkpoint.id, 'announced-import', undefined)
    expect(events.emitAsync).toHaveBeenCalledTimes(1)
    expect(events.emitAsync).toHaveBeenCalledWith(BoxEvents.CREATED, expect.objectContaining({ box: created }))
    await events.emitAsync.mock.results[0].value
  })

  it('keeps a committed checkpoint import successful when a creation listener fails', async () => {
    const checkpoint = await readyCheckpoint()
    events.emitAsync.mockRejectedValueOnce(new Error('creation listener unavailable'))
    const created = await recovery.createBox(organization, checkpoint.id, 'listener-failure-import', undefined)
    expect(events.emitAsync).toHaveBeenCalledTimes(1)
    expect(await boxes.findOneByOrFail({ id: created.id })).toMatchObject({ name: 'listener-failure-import' })
    expect(await jobs.countBy({ type: JobType.IMPORT_CHECKPOINT })).toBe(1)
  })

  it('allows a UUID-shaped checkpoint name when no checkpoint owns that ID', async () => {
    const box = await source()
    const name = randomUUID()
    const checkpoint = await service.create(organizationId, box.id, name)
    expect((await service.get(organizationId, name)).id).toBe(checkpoint.id)
    await expect(service.get(otherOrganizationId, name)).rejects.toMatchObject({ status: 404 })
  })

  it('requires a stopped source before accepting checkpoint capture', async () => {
    const box = await source()
    await boxes.update(box.id, { state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED })
    await expect(service.create(organizationId, box.id, 'running-source')).rejects.toMatchObject({
      status: 409,
      response: expect.objectContaining({ code: 'invalid_state' }),
    })
    expect(await checkpoints.count()).toBe(0)
    expect(await jobs.count()).toBe(0)
    expect(await states.count()).toBe(0)
    expect((await boxes.findOneByOrFail({ id: box.id })).pending).toBe(false)
    await boxes.update(box.id, { state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED })
    await expect(service.create(organizationId, box.id, 'stopped-source')).resolves.toMatchObject({ state: 'creating' })
  })

  it('refuses new checkpoint work until rollout is explicitly enabled despite provisioned storage', async () => {
    const checkpoint = await readyCheckpoint()
    const target = await source('rollout-target')
    settings.enabled = false
    const priorJobs = await jobs.count()
    await expect(service.create(organizationId, target.id, 'must-not-capture')).rejects.toBeInstanceOf(
      ServiceUnavailableException,
    )
    await expect(recovery.createBox(organization, checkpoint.id, 'must-not-import', undefined)).rejects.toBeInstanceOf(
      ServiceUnavailableException,
    )
    expect(await jobs.count()).toBe(priorJobs)
    expect((await service.get(organizationId, checkpoint.id)).state).toBe('ready')
  })

  it('keeps ordinary Box reads independent and loads coordination only when requested', async () => {
    const target = await source()
    expect(await states.count()).toBe(0)
    expect(await repository.findWithCheckpointState(target.id)).toMatchObject({
      box: { id: target.id },
      checkpointState: null,
    })
    const checkpoint = await service.create(organizationId, target.id)
    const ordinary = await boxes.findOneByOrFail({ id: target.id })
    expect(ordinary).not.toHaveProperty('activeJobId')
    expect(ordinary).not.toHaveProperty('sequence')
    expect(ordinary).not.toHaveProperty('checkpointState')
    expect(await repository.findWithCheckpointState(target.id, organizationId)).toMatchObject({
      box: { id: target.id, pending: true },
      checkpointState: { boxId: target.id, activeJobId: checkpoint.exportJobId, sequence: 0 },
    })
    await expect(repository.findWithCheckpointState(target.id, otherOrganizationId)).rejects.toMatchObject({
      status: 404,
    })
    await expect(repository.findWithCheckpointState('missing')).rejects.toMatchObject({ status: 404 })
  })

  it('deletes an ordinary Box without creating checkpoint coordination', async () => {
    const box = await source()
    const deleted = await lifecycleService().destroy(box.id, organizationId, Context.user())
    expect(deleted).toMatchObject({ desiredState: BoxDesiredState.DESTROYED, pending: true })
    expect(await states.count()).toBe(0)
  })

  it('blocks deletion and proxy start during export, then allows start after release', async () => {
    const box = await source()
    const checkpoint = await service.create(organizationId, box.id)
    await expect(lifecycleService().destroy(box.id, organizationId, Context.user())).rejects.toThrow(
      'another state change',
    )
    expect(await repository.conditionalStartForProxy(box.id, organizationId)).toBeNull()
    expect(await states.findOneByOrFail({ boxId: box.id })).toMatchObject({ activeJobId: checkpoint.exportJobId })
    await finish(checkpoint.exportJobId!, archive(checkpoint))
    expect(await repository.conditionalStartForProxy(box.id, organizationId)).toMatchObject({
      desiredState: BoxDesiredState.STARTED,
      pending: true,
    })
    expect(await states.findOneByOrFail({ boxId: box.id })).toMatchObject({ activeJobId: null })
  })

  it('retains the import sequence across later exports and ignores a replayed import receipt', async () => {
    const checkpoint = await readyCheckpoint()
    const target = await recovery.createBox(organization, checkpoint.id, 'sequence-target', undefined)
    const operation = await dataSource.getRepository(CheckpointOperation).findOneByOrFail({ boxId: target.id })
    const receipt = { operationId: operation.id, targetSequence: operation.sequence, nativeId: 'first-native' }
    await finish(operation.jobId, receipt)
    await boxes.update(target.id, { desiredState: BoxDesiredState.STOPPED, pending: false })
    for (const name of ['export-one', 'export-two']) {
      const captured = await service.create(organizationId, target.id, name)
      expect(await states.findOneByOrFail({ boxId: target.id })).toMatchObject({
        activeJobId: captured.exportJobId,
        sequence: operation.sequence,
      })
      await finish(captured.exportJobId!, archive(captured))
      expect(await states.findOneByOrFail({ boxId: target.id })).toMatchObject({
        activeJobId: null,
        sequence: operation.sequence,
      })
    }
    const settled = await states.findOneByOrFail({ boxId: target.id })
    await finish(operation.jobId, { ...receipt, nativeId: 'late-native' })
    expect(await states.findOneByOrFail({ boxId: target.id })).toEqual(settled)
    expect(await dataSource.getRepository(CheckpointOperation).findOneByOrFail({ id: operation.id })).toMatchObject({
      state: 'completed',
      nativeId: 'first-native',
    })
    expect(await boxes.findOneByOrFail({ id: target.id })).toMatchObject({ state: BoxState.STOPPED, pending: false })
  })

  it('rolls back a new Box, operation and job if coordination cannot be persisted', async () => {
    const checkpoint = await readyCheckpoint()
    const initialStates = await states.count()
    await dataSource.query(`CREATE FUNCTION "${schema}".reject_checkpoint_state() RETURNS trigger AS $$
      BEGIN RAISE EXCEPTION 'coordination unavailable'; END; $$ LANGUAGE plpgsql`)
    await dataSource.query(`CREATE TRIGGER reject_checkpoint_state BEFORE INSERT ON "box_checkpoint_state"
      FOR EACH ROW EXECUTE FUNCTION "${schema}".reject_checkpoint_state()`)
    try {
      await expect(recovery.createBox(organization, checkpoint.id, 'rolled-back-target', undefined)).rejects.toThrow(
        'coordination unavailable',
      )
      expect(await boxes.findOneBy({ name: 'rolled-back-target' })).toBeNull()
      expect(await states.count()).toBe(initialStates)
      expect(await jobs.countBy({ type: JobType.IMPORT_CHECKPOINT })).toBe(0)
      expect(await dataSource.getRepository(CheckpointOperation).count()).toBe(0)
      expect(events.emitAsync).not.toHaveBeenCalled()
    } finally {
      await dataSource.query('DROP TRIGGER reject_checkpoint_state ON "box_checkpoint_state"')
      await dataSource.query(`DROP FUNCTION "${schema}".reject_checkpoint_state()`)
    }
  })

  it.each(['', 'x'.repeat(129), 'bad\0name'])('rejects invalid imported Box name %j before admission', async (name) => {
    const checkpoint = await readyCheckpoint()
    await expect(
      recovery.createBox(organization, checkpoint.id, name, undefined).then(withCheckpointState),
    ).rejects.toThrow('Invalid box name')
    expect(await jobs.countBy({ type: JobType.IMPORT_CHECKPOINT })).toBe(0)
    expect(await dataSource.getRepository(CheckpointOperation).count()).toBe(0)
  })

  it('assigns an omitted imported Box name through ordinary name admission', async () => {
    const checkpoint = await readyCheckpoint()
    const created = await recovery
      .createBox(organization, checkpoint.id, undefined, undefined)
      .then(withCheckpointState)
    expect(created.name).toBeTruthy()
    expect(created.name).not.toBe('captured')
    expect(await boxes.findOneByOrFail({ id: created.id }).then(withCheckpointState)).toMatchObject({
      name: created.name,
    })
    expect(await jobs.countBy({ type: JobType.IMPORT_CHECKPOINT })).toBe(1)
  })

  it('refuses a selected v1 runner before target creation', async () => {
    const checkpoint = await readyCheckpoint()
    runnerSelection.getRandomAvailableRunner.mockResolvedValue({ ...runner, apiVersion: '1' })
    await expect(
      recovery.createBox(organization, checkpoint.id, 'legacy-target', undefined).then(withCheckpointState),
    ).rejects.toThrow('v2 runner')
    expect(await boxes.findOneBy({ name: 'legacy-target' })).toBeNull()
    expect(await jobs.countBy({ type: JobType.IMPORT_CHECKPOINT })).toBe(0)
  })

  it('refuses a ready checkpoint with missing captured image metadata before creating a target', async () => {
    const checkpoint = await readyCheckpoint()
    await checkpoints.update(checkpoint.id, { environment: { ...checkpoint.environment, image: '' } })
    await expect(
      recovery.createBox(organization, checkpoint.id, 'invalid-image-target', undefined).then(withCheckpointState),
    ).rejects.toThrow('no OCI image')
    expect(await boxes.findOneBy({ name: 'invalid-image-target' })).toBeNull()
    expect(await jobs.countBy({ type: JobType.IMPORT_CHECKPOINT })).toBe(0)
  })

  it('creates a fresh target after source deletion with inherited settings and new platform identity', async () => {
    const checkpoint = await readyCheckpoint()
    await boxes.delete(checkpoint.sourceBoxId)
    const created = await recovery
      .createBox(organization, checkpoint.id, 'from-checkpoint', 1)
      .then(withCheckpointState)
    expect(created).toMatchObject({
      organizationId,
      name: 'from-checkpoint',
      cpu: 4,
      mem: 8,
      disk: 12,
      state: BoxState.RESTORING,
      desiredState: BoxDesiredState.STARTED,
      pending: true,
      env: { APP_ENV: 'test' },
    })
    expect(created.id).not.toBe(checkpoint.sourceBoxId)
    const operation = await dataSource
      .getRepository(CheckpointOperation)
      .findOneByOrFail({ jobId: created.activeJobId! })
    expect(operation).toMatchObject({ mode: 'create', boxId: created.id, checkpointId: checkpoint.id })
    expect((await jobs.findOneByOrFail({ id: operation.jobId })).getPayload()).toMatchObject({
      mode: 'create',
      archive: checkpoint.archive,
      targetBoxId: created.id,
      platformEnv: {
        BOXLITE_BOX_ID: created.id,
        BOXLITE_ORGANIZATION_ID: organizationId,
        BOXLITE_REGION_ID: created.region,
      },
    })
    expect(runnerSelection.getRandomAvailableRunner).toHaveBeenCalledWith({
      regions: ['us'],
      boxClass: checkpoint.environment.class,
      requiresPrivileged: false,
    })
    await finish(operation.jobId, {
      operationId: operation.id,
      targetSequence: operation.sequence,
      nativeId: 'created-native',
    })
    expect(await boxes.findOneByOrFail({ id: created.id }).then(withCheckpointState)).toMatchObject({
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STARTED,
      activeJobId: null,
      cpu: 4,
      env: { APP_ENV: 'test' },
    })
    expect(await dataSource.getRepository(CheckpointOperation).findOneByOrFail({ id: operation.id })).toMatchObject({
      state: 'completed',
      nativeId: 'created-native',
    })
    expect(events.emit).toHaveBeenCalledWith(
      expect.anything(),
      expect.objectContaining({ box: expect.objectContaining({ id: created.id, cpu: 4 }) }),
    )
  })

  it('rolls back the import job and ownership when a new target name conflicts', async () => {
    const checkpoint = await readyCheckpoint()
    await expect(
      recovery.createBox(organization, checkpoint.id, 'captured', undefined).then(withCheckpointState),
    ).rejects.toMatchObject({
      status: 409,
    })
    expect(await jobs.countBy({ type: JobType.IMPORT_CHECKPOINT })).toBe(0)
    expect(await dataSource.getRepository(CheckpointOperation).count()).toBe(0)
    expect(await boxes.count()).toBe(1)
  })

  it('serializes new checkpoint targets with ordinary organization creation admission', async () => {
    const checkpoint = await readyCheckpoint()
    const results = await Promise.allSettled(
      ['first', 'second'].map((name) =>
        recovery.createBox(organization, checkpoint.id, name, 2).then(withCheckpointState),
      ),
    )
    expect(results.filter((result) => result.status === 'fulfilled')).toHaveLength(1)
    expect(results.filter((result) => result.status === 'rejected')).toHaveLength(1)
    expect(await boxes.count()).toBe(2)
    expect(await jobs.countBy({ type: JobType.IMPORT_CHECKPOINT })).toBe(1)
    expect(await dataSource.getRepository(CheckpointOperation).count()).toBe(1)
  })

  it('rechecks checkpoint availability and runner eligibility before inserting a new target', async () => {
    const checkpoint = await readyCheckpoint()
    runnerSelection.getRandomAvailableRunner.mockImplementation(async () => {
      await checkpoints.update(checkpoint.id, { state: 'deleting' })
      return runner
    })
    await expect(
      recovery.createBox(organization, checkpoint.id, 'deleted-race', undefined).then(withCheckpointState),
    ).rejects.toMatchObject({
      status: 409,
    })
    await checkpoints.update(checkpoint.id, { state: 'ready' })
    runnerSelection.getRandomAvailableRunner.mockImplementation(async () => {
      await dataSource.getRepository(Runner).update(runner.id, { draining: true })
      return runner
    })
    await expect(
      recovery.createBox(organization, checkpoint.id, 'drain-race', undefined).then(withCheckpointState),
    ).rejects.toMatchObject({
      status: 409,
    })
    expect(await boxes.count()).toBe(1)
    expect(await jobs.countBy({ type: JobType.IMPORT_CHECKPOINT })).toBe(0)
  })

  it('retains deleting metadata after object failure and retries before releasing the quota', async () => {
    const checkpoint = await readyCheckpoint()
    archiveStore.remove.mockRejectedValueOnce(new ServiceUnavailableException('storage unavailable'))
    await expect(service.remove(organizationId, checkpoint.id)).rejects.toMatchObject({ status: 503 })
    expect(await service.get(organizationId, checkpoint.id)).toMatchObject({ state: 'deleting' })
    settings.maxPerOrganization = 1
    await expect(service.create(organizationId, checkpoint.sourceBoxId, 'another')).rejects.toMatchObject({
      status: 409,
    })
    await service.remove(organizationId, checkpoint.id)
    expect(archiveStore.remove).toHaveBeenCalledTimes(2)
    await expect(service.get(organizationId, checkpoint.id)).rejects.toMatchObject({ status: 404 })
    expect(await boxes.findOneByOrFail({ id: checkpoint.sourceBoxId }).then(withCheckpointState)).toMatchObject({
      state: BoxState.STOPPED,
    })
    await expect(service.remove(organizationId, checkpoint.id, true)).resolves.toBeUndefined()
  })

  it('refuses new uses while object deletion runs without holding the database row lock', async () => {
    const checkpoint = await readyCheckpoint()
    let release!: () => void
    let entered!: () => void
    const waiting = new Promise<void>((resolve) => {
      release = resolve
    })
    const deleting = new Promise<void>((resolve) => {
      entered = resolve
    })
    archiveStore.remove.mockImplementation(async () => {
      entered()
      await waiting
    })
    const removal = service.remove(organizationId, checkpoint.id)
    await deleting
    try {
      expect(await service.get(organizationId, checkpoint.id)).toMatchObject({ state: 'deleting' })
      await expect(
        recovery.createBox(organization, checkpoint.id, 'must-not-exist', undefined).then(withCheckpointState),
      ).rejects.toMatchObject({
        status: 409,
      })
      expect(await jobs.countBy({ type: JobType.IMPORT_CHECKPOINT })).toBe(0)
    } finally {
      release()
      await removal
    }
    expect(await checkpoints.count()).toBe(0)
  })

  it('keeps pending and failed checkpoint uses even for force deletion', async () => {
    const checkpoint = await readyCheckpoint()
    const admitted = await recovery
      .createBox(organization, checkpoint.id, 'target', undefined)
      .then(withCheckpointState)
    await expect(service.remove(organizationId, checkpoint.id, true)).rejects.toMatchObject({ status: 409 })
    await finish(admitted.activeJobId!, undefined, JobStatus.FAILED)
    await expect(service.remove(organizationId, checkpoint.id, true)).rejects.toMatchObject({ status: 409 })
    expect(archiveStore.remove).not.toHaveBeenCalled()
    expect(await dataSource.getRepository(CheckpointOperation).countBy({ state: 'failed' })).toBe(1)
  })

  it('releases a completed checkpoint use so the checkpoint can be deleted', async () => {
    const checkpoint = await readyCheckpoint()
    const admitted = await recovery
      .createBox(organization, checkpoint.id, 'target', undefined)
      .then(withCheckpointState)
    const operation = await dataSource
      .getRepository(CheckpointOperation)
      .findOneByOrFail({ jobId: admitted.activeJobId! })
    await finish(operation.jobId, {
      operationId: operation.id,
      targetSequence: operation.sequence,
      nativeId: 'kept-box',
    })
    await service.remove(organizationId, checkpoint.id)
    expect(await dataSource.getRepository(CheckpointOperation).count()).toBe(0)
    expect(await boxes.findOneByOrFail({ id: admitted.id }).then(withCheckpointState)).toMatchObject({
      state: BoxState.STOPPED,
      cpu: 4,
    })
  })

  it('rejects foreign checkpoint deletion before object access and cannot force a creating checkpoint', async () => {
    const sourceBox = await source()
    const checkpoint = await service.create(organizationId, sourceBox.id)
    await expect(service.remove(otherOrganizationId, checkpoint.id, true)).resolves.toBeUndefined()
    await expect(service.remove(organizationId, checkpoint.id, true)).rejects.toMatchObject({ status: 409 })
    expect(archiveStore.remove).not.toHaveBeenCalled()
    expect(await checkpoints.count()).toBe(1)
  })

  it('protects an organization image through a retained checkpoint after source deletion', async () => {
    const checkpoint = await readyCheckpoint()
    await boxes.delete(checkpoint.sourceBoxId)
    const images = dataSource.getRepository(Image)
    const image = await images.save(
      images.create({ organizationId, name: catalogNameOf(checkpoint.environment.image)! }),
    )
    const otherImage = await images.save(images.create({ organizationId: otherOrganizationId, name: image.name }))
    const catalog = new ImageCatalogService(
      images,
      dataSource.getRepository(ImageVersion),
      dataSource.getRepository(ImageAlias),
      dataSource.getRepository(ImageAliasEvent),
      boxes,
    )
    await expect(catalog.delete(organization, image.id)).rejects.toThrow(checkpoint.id)
    expect((await images.findOneByOrFail({ id: image.id })).deletedAt).toBeNull()
    await catalog.delete({ id: otherOrganizationId } as Organization, otherImage.id)
    await service.remove(organizationId, checkpoint.id)
    await catalog.delete(organization, image.id)
    expect((await images.findOneByOrFail({ id: image.id })).deletedAt).toBeInstanceOf(Date)
  })

  it('fences import callbacks and retains checkpoint use until native target destruction', async () => {
    const checkpoint = await readyCheckpoint()
    const created = await recovery
      .createBox(organization, checkpoint.id, 'cancelled-target', undefined)
      .then(withCheckpointState)
    const operation = await dataSource
      .getRepository(CheckpointOperation)
      .findOneByOrFail({ jobId: created.activeJobId! })
    const credentials = new SecretCredentialService(dataSource)
    const issued = await credentials.issue({
      boxId: created.id,
      runnerId: created.runnerId,
      organizationId,
      secretIds: [randomUUID()],
    })
    const deleted = await lifecycleService()
      .destroy(created.id, organizationId, Context.user())
      .then(withCheckpointState)
    expect(await credentials.consume(issued.token, created.runnerId)).toEqual({ active: false })
    expect(deleted).toMatchObject({
      desiredState: BoxDesiredState.DESTROYED,
      pending: true,
      activeJobId: null,
      sequence: operation.sequence + 1,
    })
    await finish(operation.jobId, {
      operationId: operation.id,
      targetSequence: operation.sequence,
      nativeId: 'late-import',
    })
    expect(await boxes.findOneByOrFail({ id: created.id }).then(withCheckpointState)).toMatchObject({
      desiredState: BoxDesiredState.DESTROYED,
      activeJobId: null,
    })
    expect(await dataSource.getRepository(CheckpointOperation).findOneByOrFail({ id: operation.id })).toMatchObject({
      state: 'cancelled',
    })
    await expect(service.remove(organizationId, checkpoint.id)).rejects.toMatchObject({ status: 409 })
    expect(archiveStore.remove).not.toHaveBeenCalled()
    expect(await dataSource.getRepository(CheckpointOperation).findOneByOrFail({ id: operation.id })).toMatchObject({
      state: 'cancelled',
    })
    await boxes.update(created.id, { state: BoxState.DESTROYED })
    await service.remove(organizationId, checkpoint.id)
    expect(await checkpoints.count()).toBe(0)
  })

  it('retries native destruction of a cancelled checkpoint target through periodic reconciliation', async () => {
    const checkpoint = await readyCheckpoint()
    const target = await recovery.createBox(organization, checkpoint.id, 'delete-reconcile', undefined)
    await lifecycleService().destroy(target.id, organizationId, Context.user())
    await expect(service.remove(organizationId, checkpoint.id)).rejects.toMatchObject({ status: 409 })
    expect(archiveStore.remove).not.toHaveBeenCalled()
    let destroyed: () => void
    const attempted = new Promise<void>((resolve) => {
      destroyed = resolve
    })
    const destroy = {
      run: jest.fn().mockImplementation(async () => {
        destroyed()
        return false
      }),
    }
    const locks = {
      lock: jest.fn().mockResolvedValue(true),
      unlock: jest.fn(),
      isLocked: jest.fn().mockResolvedValue(false),
    }
    const manager = new BoxManager(
      repository,
      { getRunnerApiVersion: async () => '2' } as never,
      {} as never,
      locks as never,
      {} as never,
      {} as never,
      destroy as never,
      {} as never,
      { get: () => undefined } as never,
    )
    await manager.syncStates()
    expect(
      await new Promise<boolean>((resolve) => {
        const deadline = setTimeout(() => resolve(false), 2000)
        void attempted.then(() => {
          clearTimeout(deadline)
          resolve(true)
        })
      }),
    ).toBe(true)
    expect(destroy.run).toHaveBeenCalledWith(expect.objectContaining({ id: target.id }), expect.anything(), false)
  })

  it('retains cancelled checkpoint targets until native destruction is confirmed', async () => {
    const checkpoint = await readyCheckpoint()
    const target = await recovery.createBox(organization, checkpoint.id, 'delete-retained', undefined)
    await lifecycleService().destroy(target.id, organizationId, Context.user())
    await expect(service.remove(organizationId, checkpoint.id, true)).rejects.toMatchObject({ status: 409 })
    expect(archiveStore.remove).not.toHaveBeenCalled()
    const ordinary = await source('ordinary-error')
    const old = new Date(Date.now() - 8 * 24 * 60 * 60 * 1000)
    const refs = [
      { name: 'key', hosts: ['example.org'], secretId: randomUUID(), headers: { Authorization: '{value}' } },
    ]
    await boxes.update(target.id, { secrets: refs, updatedAt: old })
    await boxes.update(ordinary.id, {
      secrets: refs,
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.DESTROYED,
      updatedAt: old,
    })
    await lifecycleService().cleanupStaleErrorBoxes()
    expect(await boxes.findOneBy({ id: target.id })).not.toBeNull()
    expect(await boxes.findOneBy({ id: ordinary.id })).toBeNull()
    expect(
      await dataSource.query('SELECT organization_id, box_id FROM box_secret_cleanup WHERE box_id IN ($1, $2)', [
        ordinary.id,
        target.id,
      ]),
    ).toEqual([{ organization_id: organizationId, box_id: ordinary.id }])
  })

  it('protects the selected registry login through a checkpoint without blocking a shadowed prefix', async () => {
    const previousProxy = process.env.REGISTRY_PROXY_HOST
    process.env.REGISTRY_PROXY_HOST = 'checkpoint-proxy.example'
    const secretStore = {
      put: jest.fn().mockResolvedValue('test-version'),
      destroy: jest.fn().mockResolvedValue(undefined),
    }
    const registries = new RegistriesService(dataSource.getRepository(RegistryCredential), secretStore as never)
    try {
      const shorter = await registries.create(organizationId, null, {
        registryHost: 'ghcr.io',
        repositoryPrefix: 'acme/',
        username: 'fixture',
        password: 'fixture',
      })
      const selected = await registries.create(organizationId, null, {
        registryHost: 'ghcr.io',
        repositoryPrefix: 'acme/team/',
        username: 'fixture',
        password: 'fixture',
      })
      const checkpoint = await readyCheckpoint(`checkpoint-proxy.example/${organizationId}/ghcr.io/acme/team/app:tag`)
      await boxes.delete(checkpoint.sourceBoxId)
      await registries.delete(organizationId, shorter.id)
      secretStore.destroy.mockClear()
      await expect(registries.delete(organizationId, selected.id)).rejects.toThrow(checkpoint.id)
      expect(secretStore.destroy).not.toHaveBeenCalled()
      await service.remove(organizationId, checkpoint.id)
      await registries.delete(organizationId, selected.id)
      expect(secretStore.destroy).toHaveBeenCalledWith('test-version')
    } finally {
      if (previousProxy === undefined) delete process.env.REGISTRY_PROXY_HOST
      else process.env.REGISTRY_PROXY_HOST = previousProxy
    }
  })

  it('keeps a failed import failed and ignores its late completion', async () => {
    const checkpoint = await readyCheckpoint()
    const first = await recovery.createBox(organization, checkpoint.id, 'target', undefined).then(withCheckpointState)
    const operation = await dataSource.getRepository(CheckpointOperation).findOneByOrFail({ jobId: first.activeJobId! })
    await finish(operation.jobId, undefined, JobStatus.FAILED)
    const failed = {
      state: BoxState.ERROR,
      pending: true,
      activeJobId: operation.jobId,
      sequence: operation.sequence,
    }
    expect(await boxes.findOneByOrFail({ id: first.id }).then(withCheckpointState)).toMatchObject(failed)
    await finish(operation.jobId, {
      operationId: operation.id,
      targetSequence: operation.sequence,
      nativeId: 'late-old-attempt',
    })
    expect(await boxes.findOneByOrFail({ id: first.id }).then(withCheckpointState)).toMatchObject(failed)
    expect(await dataSource.getRepository(CheckpointOperation).findOneByOrFail({ id: operation.id })).toMatchObject({
      state: 'failed',
      nativeId: null,
    })
    expect(await jobs.countBy({ type: JobType.IMPORT_CHECKPOINT })).toBe(1)
  })

  it('rejects resource admission and foreign checkpoints before scheduling import', async () => {
    const checkpoint = await readyCheckpoint()
    resourceLimits.resolve.mockResolvedValue({ maxCpuPerBox: 1, maxMemoryPerBox: 1, maxDiskPerBox: 1 })
    await expect(recovery.createBox(organization, checkpoint.id, 'over-limit', undefined)).rejects.toMatchObject({
      status: 400,
    })
    resourceLimits.resolve.mockResolvedValue({ maxCpuPerBox: 16, maxMemoryPerBox: 128, maxDiskPerBox: 100 })
    await expect(
      recovery.createBox({ id: otherOrganizationId } as Organization, checkpoint.id, 'foreign', undefined),
    ).rejects.toMatchObject({ status: 404 })
    expect(await boxes.count()).toBe(1)
    expect(await jobs.countBy({ type: JobType.IMPORT_CHECKPOINT })).toBe(0)
    expect(await dataSource.getRepository(CheckpointOperation).count()).toBe(0)
  })

  it('replays a native success after the completion transaction rolls back', async () => {
    const checkpoint = await readyCheckpoint()
    const target = await recovery.createBox(organization, checkpoint.id, 'target', undefined).then(withCheckpointState)
    const operation = await dataSource
      .getRepository(CheckpointOperation)
      .findOneByOrFail({ jobId: target.activeJobId! })
    // Fail the second write, after the Box update, inside the real transaction.
    await dataSource.query(`CREATE FUNCTION "${schema}".reject_checkpoint_commit() RETURNS trigger AS $$
      BEGIN IF NEW.state = 'completed' THEN RAISE EXCEPTION 'checkpoint commit unavailable'; END IF;
      RETURN NEW; END; $$ LANGUAGE plpgsql`)
    await dataSource.query(`CREATE TRIGGER reject_checkpoint_commit BEFORE UPDATE ON "checkpoint_operation"
      FOR EACH ROW EXECUTE FUNCTION "${schema}".reject_checkpoint_commit()`)
    try {
      await expect(
        finish(operation.jobId, {
          operationId: operation.id,
          targetSequence: operation.sequence,
          nativeId: 'already-imported',
        }),
      ).rejects.toThrow('checkpoint commit unavailable')
      expect(await boxes.findOneByOrFail({ id: target.id }).then(withCheckpointState)).toMatchObject({
        state: BoxState.RESTORING,
        pending: true,
        activeJobId: operation.jobId,
      })
      expect(await dataSource.getRepository(CheckpointOperation).findOneByOrFail({ id: operation.id })).toMatchObject({
        state: 'pending',
        nativeId: null,
      })
    } finally {
      await dataSource.query('DROP TRIGGER reject_checkpoint_commit ON "checkpoint_operation"')
      await dataSource.query(`DROP FUNCTION "${schema}".reject_checkpoint_commit()`)
    }
    await Promise.all([receiver.reconcile(), receiver.reconcile()])
    expect(await boxes.findOneByOrFail({ id: target.id }).then(withCheckpointState)).toMatchObject({
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STARTED,
      activeJobId: null,
      cpu: 4,
      mem: 8,
      disk: 12,
      env: { APP_ENV: 'test' },
    })
    expect(await dataSource.getRepository(CheckpointOperation).findOneByOrFail({ id: operation.id })).toMatchObject({
      state: 'completed',
      nativeId: 'already-imported',
    })
    expect(events.emit.mock.calls.filter(([, event]) => event.box?.id === target.id)).toHaveLength(1)
    expect(await jobs.countBy({ type: JobType.IMPORT_CHECKPOINT })).toBe(1)
  })

  it.each(['operationId', 'targetSequence', 'nativeId'])(
    'retains ownership and the checkpoint use on an invalid %s receipt',
    async (field) => {
      const checkpoint = await readyCheckpoint()
      const admitted = await recovery
        .createBox(organization, checkpoint.id, 'target', undefined)
        .then(withCheckpointState)
      const operation = await dataSource
        .getRepository(CheckpointOperation)
        .findOneByOrFail({ jobId: admitted.activeJobId! })
      const receipt: Record<string, unknown> = {
        operationId: operation.id,
        targetSequence: operation.sequence,
        nativeId: 'new-native',
      }
      delete receipt[field]
      await finish(operation.jobId, receipt)
      expect(await boxes.findOneByOrFail({ id: admitted.id }).then(withCheckpointState)).toMatchObject({
        state: BoxState.ERROR,
        pending: true,
        activeJobId: operation.jobId,
        sequence: operation.sequence,
      })
      expect(await dataSource.getRepository(CheckpointOperation).findOneByOrFail({ id: operation.id })).toMatchObject({
        state: 'failed',
        nativeId: null,
      })
      expect(await service.get(organizationId, checkpoint.id)).toMatchObject({ state: 'ready' })
      await expect(service.remove(organizationId, checkpoint.id)).rejects.toMatchObject({ status: 409 })
    },
  )

  it('wakes the runner for upload only after the export transaction commits', async () => {
    const box = await source()
    const checkpoint = await service.create(organizationId, box.id, 'notify-upload')
    const observed: unknown[] = []
    uploadNotifications.lpush.mockImplementation(async (queue: string, jobId: string) => {
      // This repository uses a separate connection from the transaction.
      observed.push({
        queue,
        jobId,
        job: await jobs.findOneBy({ id: jobId }),
        checkpoint: await checkpoints.findOneBy({ id: checkpoint.id }),
      })
      return 1
    })
    const completed = await finish(checkpoint.exportJobId!, archive(checkpoint))
    expect(uploadNotifications.lpush).toHaveBeenCalledTimes(1)
    const jobId = uploadNotifications.lpush.mock.calls[0][1]
    expect(observed).toEqual([
      {
        queue: `runner:jobs:${runner.id}`,
        jobId,
        job: expect.objectContaining({ id: jobId, type: JobType.UPLOAD_CHECKPOINT }),
        checkpoint: expect.objectContaining({ activeJobId: jobId }),
      },
    ])
    await receiver.handleJobCompletion(completed)
    expect(uploadNotifications.lpush).toHaveBeenCalledTimes(1)
  })

  it('keeps a committed upload available for polling when its Redis wakeup fails', async () => {
    const box = await source()
    const checkpoint = await service.create(organizationId, box.id, 'notify-unavailable')
    uploadNotifications.lpush.mockRejectedValue(new Error('Redis temporarily unavailable'))
    await finish(checkpoint.exportJobId!, archive(checkpoint))
    const pending = await checkpoints.findOneByOrFail({ id: checkpoint.id })
    expect(await jobs.findOneByOrFail({ id: pending.activeJobId! })).toMatchObject({ type: JobType.UPLOAD_CHECKPOINT })
    expect(uploadNotifications.lpush).toHaveBeenCalledTimes(1)
  })

  it('releases the source after export and becomes ready only after upload', async () => {
    const box = await source()
    const created = await new BoxliteCheckpointController(service).create({ organizationId } as never, {
      source_box_id: box.id,
      name: 'base',
    })
    expect(created).toMatchObject({ name: 'base', state: 'creating', source_box_id: box.id, size_bytes: 0 })
    expect(Number.isNaN(Date.parse(created.created_at))).toBe(false)
    const checkpoint = await service.get(organizationId, created.id)
    expect(checkpoint.state).toBe('creating')
    expect(checkpoint.environment).toMatchObject({
      cpu: 4,
      mem: 8,
      disk: 12,
      env: { APP_ENV: 'test' },
      entrypoint: ['/app'],
      cmd: ['serve'],
    })
    expect(await boxes.findOneByOrFail({ id: box.id }).then(withCheckpointState)).toMatchObject({
      pending: true,
      activeJobId: checkpoint.exportJobId,
    })
    expect(await jobs.findOneByOrFail({ id: checkpoint.exportJobId! })).toMatchObject({
      type: JobType.EXPORT_CHECKPOINT,
      resourceType: ResourceType.BOX,
      resourceId: box.id,
    })
    await finish(checkpoint.exportJobId!, archive(checkpoint))
    const uploading = await checkpoints.findOneByOrFail({ id: checkpoint.id })
    expect(uploading.state).toBe('creating')
    expect(uploading.activeJobId).not.toBe(checkpoint.exportJobId)
    expect(await boxes.findOneByOrFail({ id: box.id }).then(withCheckpointState)).toMatchObject({
      pending: false,
      activeJobId: null,
      state: BoxState.STOPPED,
    })
    expect(await jobs.findOneByOrFail({ id: uploading.activeJobId! })).toMatchObject({
      type: JobType.UPLOAD_CHECKPOINT,
      resourceType: ResourceType.CHECKPOINT,
      resourceId: checkpoint.id,
    })
    await finish(uploading.activeJobId!, archive(checkpoint))
    expect(await service.get(organizationId, 'base')).toMatchObject({
      state: 'ready',
      activeJobId: null,
      archive: archive(checkpoint),
    })
  })

  it('accepts export callbacks once and ignores their later replay during a newer capture', async () => {
    const box = await source()
    const first = await service.create(organizationId, box.id, 'first')
    await jobs.update(first.exportJobId!, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify(archive(first)),
    })
    const job = await jobs.findOneByOrFail({ id: first.exportJobId! })
    await Promise.all(Array.from({ length: 8 }, () => receiver.handleJobCompletion(job)))
    expect(await jobs.countBy({ type: JobType.UPLOAD_CHECKPOINT })).toBe(1)
    const second = await service.create(organizationId, box.id, 'second')
    await receiver.handleJobCompletion(job)
    expect(await boxes.findOneByOrFail({ id: box.id }).then(withCheckpointState)).toMatchObject({
      pending: true,
      activeJobId: second.exportJobId,
    })
    expect(await jobs.countBy({ type: JobType.UPLOAD_CHECKPOINT })).toBe(1)
  })

  it('reconciles durable terminal jobs after callback loss', async () => {
    const box = await source()
    const checkpoint = await service.create(organizationId, box.id)
    await jobs.update(checkpoint.exportJobId!, {
      status: JobStatus.COMPLETED,
      completedAt: new Date(),
      resultMetadata: JSON.stringify(archive(checkpoint)),
    })
    await receiver.reconcile()
    await receiver.reconcile()
    expect(await jobs.countBy({ type: JobType.UPLOAD_CHECKPOINT })).toBe(1)
    expect(await boxes.findOneByOrFail({ id: box.id }).then(withCheckpointState)).toMatchObject({
      pending: false,
      activeJobId: null,
    })
  })

  it('keeps checkpoints independent of a deleted source', async () => {
    const box = await source()
    const checkpoint = await service.create(organizationId, box.id)
    await finish(checkpoint.exportJobId!, archive(checkpoint))
    await boxes.delete(box.id)
    expect(await states.findOneBy({ boxId: box.id })).toBeNull()
    const uploading = await service.get(organizationId, checkpoint.id)
    await finish(uploading.activeJobId!, archive(checkpoint))
    expect(await service.get(organizationId, checkpoint.id)).toMatchObject({ state: 'ready', sourceBoxId: box.id })
  })

  it('enforces the org quota across concurrent captures of different sources', async () => {
    settings.maxPerOrganization = 1
    const sources = await Promise.all([source('one'), source('two')])
    const results = await Promise.allSettled(sources.map((box) => service.create(organizationId, box.id)))
    expect(results.filter((result) => result.status === 'fulfilled')).toHaveLength(1)
    expect(await checkpoints.count()).toBe(1)
    expect(await jobs.count()).toBe(1)
    expect(await boxes.countBy({ pending: true })).toBe(1)
  })

  it('does not leak another organization through create, get or list', async () => {
    const box = await source()
    const checkpoint = await service.create(organizationId, box.id, 'private')
    await expect(service.create(otherOrganizationId, box.id)).rejects.toMatchObject({ status: 404 })
    await expect(service.get(otherOrganizationId, checkpoint.id)).rejects.toMatchObject({ status: 404 })
    expect(await service.list(otherOrganizationId)).toEqual({ checkpoints: [], nextPageToken: undefined })
    expect(await jobs.count()).toBe(1)
  })

  it.each(['volumes', 'secrets'] as const)(
    'refuses %s before creating a job or taking the source busy flag',
    async (field) => {
      const box = await source()
      await boxes.update(box.id, { [field]: [{ id: 'external-reference' }] })
      await expect(service.create(organizationId, box.id)).rejects.toMatchObject({ status: 400 })
      expect(await jobs.count()).toBe(0)
      expect(await checkpoints.count()).toBe(0)
      expect(await boxes.findOneByOrFail({ id: box.id }).then(withCheckpointState)).toMatchObject({
        pending: false,
        activeJobId: null,
      })
    },
  )

  it('rolls a duplicate name back without leaving a job or busy source', async () => {
    const first = await source('first')
    const second = await source('second')
    await service.create(organizationId, first.id, 'duplicate')
    await expect(service.create(organizationId, second.id, 'duplicate')).rejects.toMatchObject({ status: 409 })
    expect(await checkpoints.count()).toBe(1)
    expect(await jobs.count()).toBe(1)
    expect(await boxes.findOneByOrFail({ id: second.id }).then(withCheckpointState)).toMatchObject({
      pending: false,
      activeJobId: null,
    })
  })

  it('records export failure without changing the source lifecycle state', async () => {
    const box = await source()
    const checkpoint = await service.create(organizationId, box.id)
    await finish(checkpoint.exportJobId!, undefined, JobStatus.FAILED)
    expect(await service.get(organizationId, checkpoint.id)).toMatchObject({ state: 'failed', activeJobId: null })
    expect(await boxes.findOneByOrFail({ id: box.id }).then(withCheckpointState)).toMatchObject({
      pending: false,
      state: BoxState.STOPPED,
    })
    expect(await jobs.countBy({ type: JobType.UPLOAD_CHECKPOINT })).toBe(0)
  })

  it('refuses to promote malformed or changed upload metadata', async () => {
    const box = await source()
    const checkpoint = await service.create(organizationId, box.id)
    await finish(checkpoint.exportJobId!, archive(checkpoint))
    const uploading = await service.get(organizationId, checkpoint.id)
    await finish(uploading.activeJobId!, { ...archive(checkpoint), sha256: 'c'.repeat(64) })
    expect(await service.get(organizationId, checkpoint.id)).toMatchObject({ state: 'failed' })
  })

  it('requires configured storage before any source or job mutation', async () => {
    const box = await source()
    settings.archivePrefix = undefined
    await expect(service.create(organizationId, box.id)).rejects.toMatchObject({ status: 503 })
    expect(await jobs.count()).toBe(0)
    expect(await boxes.findOneByOrFail({ id: box.id }).then(withCheckpointState)).toMatchObject({
      pending: false,
      activeJobId: null,
    })
  })

  it('refuses an active migration before taking a source job', async () => {
    const box = await source()
    await dataSource
      .getRepository(BoxMigration)
      .insert({ boxId: box.id, state: BoxMigrationState.PENDING_EXPORT, arcPath: '', updatedAt: box.updatedAt })
    await expect(service.create(organizationId, box.id)).rejects.toMatchObject({
      status: 409,
      response: expect.objectContaining({ code: 'invalid_state' }),
    })
    expect(await jobs.count()).toBe(0)
    expect(await checkpoints.count()).toBe(0)
    expect(await boxes.findOneByOrFail({ id: box.id }).then(withCheckpointState)).toMatchObject({
      pending: false,
      activeJobId: null,
    })
  })

  it('does not claim a draining runner or a source with an unfinished lifecycle job', async () => {
    const box = await source()
    await dataSource.getRepository(Runner).update(runner.id, { draining: true })
    await expect(service.create(organizationId, box.id)).rejects.toMatchObject({ status: 409 })
    await dataSource.getRepository(Runner).update(runner.id, { draining: false })
    await jobs.insert(
      new Job({ type: JobType.START_BOX, runnerId: runner.id, resourceType: ResourceType.BOX, resourceId: box.id }),
    )
    await expect(service.create(organizationId, box.id)).rejects.toMatchObject({
      status: 409,
      response: expect.objectContaining({ code: 'invalid_state' }),
    })
    expect(await checkpoints.count()).toBe(0)
    expect(await jobs.count()).toBe(1)
  })

  it('keeps the source stopped when export releases its busy flag', async () => {
    const box = await source()
    const checkpoint = await service.create(organizationId, box.id)
    await finish(checkpoint.exportJobId!, archive(checkpoint))
    expect(await boxes.findOneByOrFail({ id: box.id }).then(withCheckpointState)).toMatchObject({
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STOPPED,
      pending: false,
      activeJobId: null,
    })
  })

  it('does not advance a capture using another runner or mismatched archive ownership', async () => {
    const box = await source()
    const checkpoint = await service.create(organizationId, box.id)
    await jobs.update(checkpoint.exportJobId!, { runnerId: randomUUID() })
    await finish(checkpoint.exportJobId!, archive(checkpoint))
    expect(await service.get(organizationId, checkpoint.id)).toMatchObject({
      state: 'creating',
      activeJobId: checkpoint.exportJobId,
    })
    expect(await boxes.findOneByOrFail({ id: box.id }).then(withCheckpointState)).toMatchObject({ pending: true })
    await jobs.update(checkpoint.exportJobId!, { runnerId: runner.id })
    await finish(checkpoint.exportJobId!, { ...archive(checkpoint), arcPath: 'gs://other/object' })
    expect(await service.get(organizationId, checkpoint.id)).toMatchObject({ state: 'failed', activeJobId: null })
    expect(await jobs.countBy({ type: JobType.UPLOAD_CHECKPOINT })).toBe(0)
  })

  it.each(['', '-base', 'base/name', 'a'.repeat(129)])(
    'rejects invalid capture name %j before reserving the source',
    async (name) => {
      const box = await source()
      await expect(service.create(organizationId, box.id, name)).rejects.toMatchObject({ status: 400 })
      expect(await checkpoints.count()).toBe(0)
      expect(await jobs.count()).toBe(0)
      expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({ pending: false })
    },
  )

  it('does not accept a completion notification before the persisted job is terminal', async () => {
    const box = await source()
    const checkpoint = await service.create(organizationId, box.id)
    const notification = await jobs.findOneByOrFail({ id: checkpoint.exportJobId! })
    notification.status = JobStatus.COMPLETED
    notification.resultMetadata = JSON.stringify(archive(checkpoint))
    await receiver.handleJobCompletion(notification)
    expect(await service.get(organizationId, checkpoint.id)).toMatchObject({
      state: 'creating',
      activeJobId: checkpoint.exportJobId,
    })
    expect(await jobs.countBy({ type: JobType.UPLOAD_CHECKPOINT })).toBe(0)
    expect(await boxes.findOneByOrFail({ id: box.id }).then(withCheckpointState)).toMatchObject({ pending: true })
  })

  it.each([{ resourceType: ResourceType.CHECKPOINT }, { resourceId: randomUUID() }])(
    'ignores an export receipt with the wrong resource: %j',
    async (resource) => {
      const box = await source()
      const checkpoint = await service.create(organizationId, box.id)
      await jobs.update(checkpoint.exportJobId!, resource)
      await finish(checkpoint.exportJobId!, archive(checkpoint))
      expect(await service.get(organizationId, checkpoint.id)).toMatchObject({
        state: 'creating',
        activeJobId: checkpoint.exportJobId,
      })
      expect(await jobs.countBy({ type: JobType.UPLOAD_CHECKPOINT })).toBe(0)
      expect(await boxes.findOneByOrFail({ id: box.id }).then(withCheckpointState)).toMatchObject({ pending: true })
    },
  )

  it('cancels import completion after a persisted destruction intent', async () => {
    const checkpoint = await readyCheckpoint()
    const target = await recovery.createBox(organization, checkpoint.id, 'destroy-before-completion', undefined)
    const coordination = await states.findOneByOrFail({ boxId: target.id })
    await boxes.update(target.id, { desiredState: BoxDesiredState.DESTROYED })
    await finish(coordination.activeJobId!, { nativeId: 'late-native-result' })
    expect(
      await dataSource.getRepository(CheckpointOperation).findOneByOrFail({ jobId: coordination.activeJobId! }),
    ).toMatchObject({ state: 'cancelled' })
    expect(await boxes.findOneByOrFail({ id: target.id })).toMatchObject({ desiredState: BoxDesiredState.DESTROYED })
  })

  it('continues reconciling other captures when one callback fails', async () => {
    const first = await service.create(organizationId, (await source('first')).id)
    const second = await service.create(organizationId, (await source('second')).id)
    for (const [index, checkpoint] of [first, second].entries()) {
      await jobs.update(checkpoint.exportJobId!, {
        status: JobStatus.COMPLETED,
        completedAt: new Date(1000 + index),
        resultMetadata: JSON.stringify(archive(checkpoint)),
      })
    }
    const completion = jest.spyOn(receiver, 'handleJobCompletion').mockRejectedValueOnce(new Error('Temporary failure'))
    try {
      await receiver.reconcile()
      expect(completion).toHaveBeenCalledTimes(2)
      expect(await service.get(organizationId, first.id)).toMatchObject({ activeJobId: first.exportJobId })
      expect((await service.get(organizationId, second.id)).activeJobId).not.toBe(second.exportJobId)
      expect(await jobs.countBy({ type: JobType.UPLOAD_CHECKPOINT })).toBe(1)
    } finally {
      completion.mockRestore()
    }
  })

  it('reports a missing checkpoint on ordinary deletion', async () => {
    await expect(service.remove(organizationId, randomUUID())).rejects.toMatchObject({ status: 404 })
    expect(archiveStore.remove).not.toHaveBeenCalled()
  })

  it.each([false, true])('handles a checkpoint removed between lookup and locking with force=%s', async (force) => {
    const checkpoint = await readyCheckpoint()
    const get = service.get.bind(service)
    const lookup = jest.spyOn(service, 'get').mockImplementationOnce(async (...args) => {
      const selected = await get(...args)
      await checkpoints.delete(selected.id)
      return selected
    })
    try {
      const removal = service.remove(organizationId, checkpoint.id, force)
      if (force) await expect(removal).resolves.toBeUndefined()
      else await expect(removal).rejects.toMatchObject({ status: 404 })
      expect(await checkpoints.count()).toBe(0)
      expect(archiveStore.remove).not.toHaveBeenCalled()
    } finally {
      lookup.mockRestore()
    }
  })

  it('pages retained records without dropping rows or reading another organization', async () => {
    const box = await source()
    const first = await service.create(organizationId, box.id)
    await checkpoints.insert(
      Array.from({ length: 100 }, (_, index) => ({
        ...first,
        id: randomUUID(),
        name: `page-${index}`,
        activeJobId: null,
        exportJobId: null,
        state: 'failed' as const,
      })),
    )
    const page = await service.list(organizationId)
    expect(page.checkpoints).toHaveLength(100)
    expect(page.nextPageToken).toBeDefined()
    const next = await service.list(organizationId, page.nextPageToken)
    expect(next.checkpoints).toHaveLength(1)
    expect(next.nextPageToken).toBeUndefined()
    expect(new Set([...page.checkpoints, ...next.checkpoints].map((row) => row.id)).size).toBe(101)
    await expect(service.list(organizationId, 'bad-token')).rejects.toMatchObject({ status: 400 })
  })
})
