import assert from 'node:assert/strict'
import { createProxySchema, seedProxyJob, readProxyOwner } from '../tests/proxy-schema'
import { billingAdmission } from './billing-admission'
import { BoxSecretCleanup1796083200000 } from '../../migrations/pre-deploy/1796083200000-box-secret-cleanup-migration'
import { SecretCredentialService } from './secret-credential.service'
import { AddSecretCredential1794873600000 } from '../../migrations/pre-deploy/1794873600000-add-secret-credential-migration'
// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { randomUUID } from 'node:crypto'
import { once } from 'node:events'
import { createServer } from 'node:http'
import { ConfigService } from '@nestjs/config'
import { DataSource, In, Repository } from 'typeorm'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { Box } from '../entities/box.entity'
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
import { JobStateHandlerService } from './job-state-handler.service'
import { CheckpointService } from './checkpoint.service'
import { CheckpointJobReceiver } from './checkpoint-job-receiver.service'
import { BoxMigration } from '../entities/box-migration.entity'
import { BoxMigrationState } from '../enums/box-migration-state.enum'
import { BoxliteCheckpointController } from '../../boxlite-rest/boxlite-checkpoint.controller'
import { CheckpointOperation } from '../entities/checkpoint-operation.entity'
import { CheckpointRecoverService } from './checkpoint-recover.service'
import { BoxRepository } from '../repositories/box.repository'
import { Organization } from '../../organization/entities/organization.entity'
import { EventEmitter2, EventEmitterModule } from '@nestjs/event-emitter'
import { Test } from '@nestjs/testing'
import Redis from 'ioredis'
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
import { BoxStartAction } from '../managers/box-actions/box-start.action'
import { BoxDestroyAction } from '../managers/box-actions/box-destroy.action'
import type { RunnerAdapterFactory } from '../runner-adapter/runnerAdapter'
import { RunnerAdapterV0 } from '../runner-adapter/runnerAdapter.v0'
import { RunnerAdapterV2 } from '../runner-adapter/runnerAdapter.v2'
import { LockCode, RedisLockProvider } from '../common/redis-lock.provider'
import { getStateChangeLockKey } from '../utils/lock-key.util'
import { BoxEvents } from '../constants/box-events.constants'
import { BoxCreatedEvent } from '../events/box-create.event'
import { subscribeBusinessEvents } from '../../common/utils/business-event.util'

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
  let jobService: JobService
  let runner: Runner
  let service: CheckpointService
  let receiver: CheckpointJobReceiver
  let recovery: CheckpointRecoverService
  let repository: BoxRepository
  const events = { emit: jest.fn(), emitAsync: jest.fn().mockResolvedValue([]) }
  const organization = { id: organizationId } as Organization
  const resourceLimits = { resolve: jest.fn() }
  const imageAdmission = { assert: jest.fn() }
  const runnerSelection = { getRandomAvailableRunner: jest.fn() }
  const archiveStore = { remove: jest.fn() }
  let settings: { archivePrefix?: string; maxPerOrganization: number; enabled?: boolean; memoryEnabled?: boolean }
  const cache = {
    invalidate: jest.fn(),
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
    await dataSource.query('CREATE TABLE agent_terminal (box_id varchar PRIMARY KEY)')
    await createProxySchema(dataSource)
    const migrationRunner = dataSource.createQueryRunner()
    try {
      await new AddSecretCredential1794873600000().up(migrationRunner)
      await new BoxSecretCleanup1796083200000().up(migrationRunner)
    } finally {
      await migrationRunner.release()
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
    const config = {
      get: (key: string) => (key === 'checkpoint' ? settings : key === 'boxOtel.endpointUrl' ? endpoint : undefined),
    } as ConfigService
    service = new CheckpointService(dataSource, config, jobService, cache as any, archiveStore as never)
    receiver = new CheckpointJobReceiver(
      dataSource,
      cache as never,
      events as unknown as EventEmitter2,
      uploadNotifications as never,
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
      config as never,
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
    endpoint = undefined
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
    await dataSource.getRepository(Runner).save(runner)
    cache.invalidate.mockClear()
    events.emit.mockClear()
    events.emitAsync.mockReset().mockResolvedValue([])
    resourceLimits.resolve.mockReset().mockResolvedValue({ maxCpuPerBox: 16, maxMemoryPerBox: 128, maxDiskPerBox: 100 })
    imageAdmission.assert.mockReset().mockResolvedValue(undefined)
    runnerSelection.getRandomAvailableRunner.mockReset().mockImplementation(async () => runner)
    archiveStore.remove.mockReset().mockResolvedValue(undefined)
  })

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

  it('never saves the memory of a Box that holds a personal sign-in', async () => {
    settings.memoryEnabled = true
    const box = await fullSource('personal')
    await dataSource.query('INSERT INTO agent_terminal VALUES ($1)', [box.id])
    await expect(service.create(organizationId, box.id, 'memory', 'full')).rejects.toMatchObject({
      status: 400,
      response: { message: expect.stringContaining('personal sign-in'), code: 'unsupported' },
    })
    expect(await checkpoints.count({ where: { name: 'memory' } })).toBe(0)
    await boxes.update(box.id, { state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED })
    await expect(service.create(organizationId, box.id, 'files', 'disk')).resolves.toMatchObject({
      kind: 'disk',
    })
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
    await expect(restore()).rejects.toMatchObject({ status: 503, response: { code: 'upstream_unavailable' } })
    expect(runnerSelection.getRandomAvailableRunner).toHaveBeenCalledWith(
      expect.objectContaining({ requiredCapability: 'memory_checkpoint' }),
    )
    await enableRunnerMemory()
    const target = await restore().then(withCheckpointState)
    const importJob = await jobs.findOneByOrFail({ id: target.activeJobId! })
    expect(importJob.getPayload()).toMatchObject({ kind: 'full', archive: metadata })
  })

  it('records source CPU metadata for full checkpoints and fails closed on mismatched or null runner fingerprints', async () => {
    settings.memoryEnabled = true
    runner.capabilities = ['memory_checkpoint']
    runner.cpuModel = 'Intel(R) Xeon(R) Platinum 8481C'
    runner.cpuFingerprint = 'x86_64:intel:6-143-8:avx512f'
    await dataSource.getRepository(Runner).save(runner)

    const diskBox = await source('disk-cpu-source')
    const diskCp = await service.create(organizationId, diskBox.id, 'disk-cpu', 'disk')
    expect(diskCp.sourceCpuModel).toBeNull()
    expect(diskCp.sourceCpuFingerprint).toBeNull()

    const fullBox = await fullSource('full-cpu-source')
    const fullCp = await service.create(organizationId, fullBox.id, 'full-cpu', 'full')
    expect(fullCp.sourceCpuModel).toBe(runner.cpuModel)
    expect(fullCp.sourceCpuFingerprint).toBe(runner.cpuFingerprint)

    const metadata = { ...archive(fullCp), memorySizeBytes: 0 }
    if (!fullCp.exportJobId) throw new Error('expected exportJobId on full checkpoint')
    await finish(fullCp.exportJobId, metadata)
    const uploading = await service.get(organizationId, fullCp.id)
    expect(uploading.sourceCpuModel).toBe(runner.cpuModel)
    expect(uploading.sourceCpuFingerprint).toBe(runner.cpuFingerprint)
    if (!uploading.activeJobId) throw new Error('expected activeJobId on uploading checkpoint')
    await finish(uploading.activeJobId, metadata)

    const restore = () => recovery.createBox(organization, fullCp.id, 'full-cpu-target', undefined)
    await dataSource.getRepository(Runner).update(runner.id, { cpuFingerprint: 'x86_64:amd:25-1-1' })
    await expect(restore()).rejects.toMatchObject({ status: 503, response: { code: 'upstream_unavailable' } })
    expect(runnerSelection.getRandomAvailableRunner).toHaveBeenCalledWith(
      expect.objectContaining({
        requiredCapability: 'memory_checkpoint',
        requiredCpuFingerprint: 'x86_64:intel:6-143-8:avx512f',
      }),
    )

    await dataSource.getRepository(Runner).update(runner.id, { cpuFingerprint: null })
    await expect(restore()).rejects.toMatchObject({ status: 503, response: { code: 'upstream_unavailable' } })

    await dataSource.getRepository(Runner).update(runner.id, { cpuFingerprint: 'x86_64:intel:6-143-8:avx512f' })
    const restored = await restore()
    expect(restored.runnerId).toBe(runner.id)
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

  it('preserves the registration ID through restore and refuses full capture without scheduling it', async () => {
    const box = await source('proxy-source')
    runner.capabilities = ['memory_checkpoint', 'outbound-proxy-v2']
    runner.lastChecked = new Date()
    await dataSource.getRepository(Runner).save(runner)
    const registration = randomUUID()
    const pin = { organizationId, registrationId: registration, udp: 'proxy' }
    const key = {
      organization: organizationId,
      runner: runner.id,
      attempt: randomUUID(),
      gate: { epoch: 'boot', generation: 'first' },
      udp: pin.udp,
      binding: { registration_id: registration, epoch: 'boot' },
    }
    await dataSource.transaction(async (tx) => {
      await tx.query('INSERT INTO organization VALUES ($1) ON CONFLICT DO NOTHING', [organizationId])
      await seedProxyJob(tx, box.id, registration, key, 'running')
    })
    await boxes.update(box.id, { state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED })
    settings.memoryEnabled = true
    await expect(service.create(organizationId, box.id, undefined, 'full')).rejects.toMatchObject({ status: 409 })
    expect((await jobs.find()).map((job) => job.id)).toEqual([key.attempt])
    await boxes.update(box.id, { state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED })
    await dataSource.query(`UPDATE job SET "resultMetadata"=$1 WHERE "resourceId"=$2 AND type='OUTBOUND_PROXY'`, [
      { phase: 'stopped', key },
      box.id,
    ])
    const captured = await service.create(organizationId, box.id)
    expect(captured.environment.outboundProxy).toEqual(pin)
    assert(captured.exportJobId)
    await finish(captured.exportJobId, archive(captured))
    const uploading = await service.get(organizationId, captured.id)
    assert(uploading.activeJobId)
    await finish(uploading.activeJobId, archive(captured))
    const admitted = await recovery
      .createBox(organization, captured.id, 'proxy-restored', undefined)
      .then(withCheckpointState)
    assert(admitted.activeJobId)
    const op = await dataSource.getRepository(CheckpointOperation).findOneByOrFail({ jobId: admitted.activeJobId })
    await finish(op.jobId, { operationId: op.id, targetSequence: op.sequence, nativeId: 'restored-native' })
    const ref = await readProxyOwner(dataSource, admitted.id)
    expect(ref).toMatchObject({
      runner_id: runner.id,
      registration_id: registration,
      udp: 'proxy',
      intent: {
        phase: 'stopped',
        disk: { nativeId: 'restored-native', restoreKey: admitted.id + '/' + op.sequence + '/' + op.id },
      },
    })
    expect(JSON.stringify((await jobs.find()).filter((job) => String(job.type) !== 'OUTBOUND_PROXY'))).not.toContain(
      registration,
    )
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
        expect(events.emit.mock.calls.filter(([name]) => name === BoxEvents.STATE_UPDATED)).toEqual([
          [
            BoxEvents.STATE_UPDATED,
            expect.objectContaining({
              oldState: BoxState.RESTORING,
              newState: outcome === 'success' ? BoxState.STOPPED : BoxState.ERROR,
              cause: { reason: outcome === 'success' ? 'checkpoint_restored' : 'checkpoint_import_failed' },
            }),
          ],
        ])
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

  let endpoint: string | undefined
  it.each(['https://collector.example/v1', undefined])(
    'builds the new Box environment with endpoint %s',
    async (url) => {
      endpoint = url
      const checkpoint = await readyCheckpoint()
      const target = await recovery.createBox(organization, checkpoint.id, 'telemetry', undefined)
      const job = await jobs.findOneByOrFail({ type: JobType.IMPORT_CHECKPOINT, resourceId: target.id })
      const operation = await dataSource.getRepository(CheckpointOperation).findOneByOrFail({ jobId: job.id })
      expect(job.getPayload().platformEnv).toStrictEqual({
        BOXLITE_BOX_ID: target.id,
        BOXLITE_ORGANIZATION_ID: organizationId,
        BOXLITE_REGION_ID: target.region,
        ...(url ? { BOXLITE_OTEL_ENDPOINT: url } : {}),
      })
      expect(operation.platformEnv).toEqual(job.getPayload().platformEnv)
    },
  )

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

  async function lifecycleModule(locks: RedisLockProvider) {
    const adapter = new RunnerAdapterV2(repository, jobs, jobService)
    await adapter.init(runner)
    const runners = { findOneOrFail: async () => runner, getRunnerApiVersion: async () => runner.apiVersion } as never
    const adapters = { create: async () => adapter } as unknown as RunnerAdapterFactory
    const organizations = { findOne: async () => organization }
    const activity = { getLastActivityAt: jest.fn() }
    const start = new BoxStartAction(
      runners,
      adapters,
      repository,
      organizations as never,
      {} as never,
      locks,
      activity as never,
      {} as never,
      {} as never,
    )
    const manager = new BoxManager(
      repository,
      runners,
      {} as never,
      locks,
      start,
      {} as never,
      new BoxDestroyAction(runners, adapters, repository, locks),
      { reasonFor: async (_box: Box, reason: string) => reason } as never,
      {} as never,
    )
    const moduleRef = await Test.createTestingModule({
      imports: [EventEmitterModule.forRoot()],
      providers: [{ provide: BoxManager, useValue: manager }],
    }).compile()
    return { moduleRef, manager, organizations, adapter, adapters, activity }
  }

  const describeWithRedis = process.env.REDIS_HOST ? describe : describe.skip
  describeWithRedis('checkpoint restore dispatch', () => {
    let redis: Redis
    let locks: RedisLockProvider
    let lifecycle: Awaited<ReturnType<typeof lifecycleModule>>
    let deliveries: Promise<unknown>[]

    beforeEach(async () => {
      redis = new Redis({
        host: process.env.REDIS_HOST,
        port: Number(process.env.REDIS_PORT || 6379),
        username: process.env.REDIS_USERNAME || undefined,
        password: process.env.REDIS_PASSWORD || undefined,
        lazyConnect: true,
        retryStrategy: null,
      })
      locks = new RedisLockProvider(redis)
      lifecycle = await lifecycleModule(locks)
      await lifecycle.moduleRef.init()
      const bus = lifecycle.moduleRef.get(EventEmitter2)
      // Await the real subscribers at each boundary without installing the scheduler.
      deliveries = []
      const forward = (name: string, event: unknown) => {
        const delivered = bus.emitAsync(name, event)
        deliveries.push(delivered)
        return delivered
      }
      events.emit.mockImplementation(forward)
      events.emitAsync.mockImplementation(forward)
    })

    afterEach(async () => {
      events.emit.mockReset()
      events.emitAsync.mockReset().mockResolvedValue([])
      await lifecycle.moduleRef.close()
      redis.disconnect()
    })

    async function pendingImport(checkpoint: Checkpoint) {
      const target = await recovery.createBox(organization, checkpoint.id, 'restore-target', undefined)
      await Promise.all(deliveries)
      const operation = await dataSource.getRepository(CheckpointOperation).findOneByOrFail({ boxId: target.id })
      const complete = () =>
        finish(operation.jobId, {
          operationId: operation.id,
          targetSequence: operation.sequence,
          nativeId: 'restored',
        })
      const lifecycleJobs = () =>
        jobs.findBy({ resourceId: target.id, type: In([JobType.START_BOX, JobType.DESTROY_BOX]) })
      const syncAfterImport = async (path: 'restore' | 'ordinary') => {
        if (path === 'ordinary') events.emit.mockReset()
        await complete()
        if (path === 'ordinary') await lifecycle.manager.syncInstanceState(target.id)
        await Promise.all(deliveries)
      }
      return { target, key: getStateChangeLockKey(target.id), complete, lifecycleJobs, syncAfterImport }
    }

    it.each([JobType.START_BOX, JobType.DESTROY_BOX])(
      'reconciles a committed import without cron and dispatches only %s for the persisted intent',
      async (expectedJob) => {
        const checkpoint = await readyCheckpoint()
        const failed = await recovery.createBox(organization, checkpoint.id, 'failed-target', undefined)
        await Promise.all(deliveries)
        const failedImport = await jobs.findOneByOrFail({ resourceId: failed.id, type: JobType.IMPORT_CHECKPOINT })
        await finish(failedImport.id, undefined, JobStatus.FAILED)
        await Promise.all(deliveries)
        expect(await jobs.countBy({ resourceId: failed.id, type: JobType.START_BOX })).toBe(0)

        const { target, key, complete, lifecycleJobs } = await pendingImport(checkpoint)
        expect(await lifecycleJobs()).toHaveLength(0)
        const holder = await locks.acquireLease(key, 30)
        if (!holder) throw new Error('Could not hold the Box lock')
        try {
          const attempt = jest.spyOn(locks, 'lock')
          const receipt = await complete()
          await receiver.handleJobCompletion(receipt)
          await Promise.all(attempt.mock.results.map((result) => result.value))
          const stopped = await boxes.findOneByOrFail({ id: target.id })
          expect(await withCheckpointState(stopped)).toMatchObject({
            state: BoxState.STOPPED,
            pending: true,
            activeJobId: null,
          })
          await expect(lifecycleService().destroy(target.id, organizationId, Context.user())).rejects.toMatchObject({
            status: 409,
            message: 'Box state change in progress',
          })
          if (expectedJob === JobType.DESTROY_BOX) {
            // Inject a committed intent below the API to check the listener's live read.
            await repository.requestDestroy(stopped)
          }
          await holder.release()
          await Promise.all(deliveries)
          expect((await lifecycleJobs()).map((job) => job.type)).toEqual([expectedJob])
          await expect(attempt.mock.results[0].value).resolves.toBe(false)
          expect(await locks.isLocked(key)).toBe(false)
          expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(
            expectedJob === JobType.START_BOX ? BoxState.STARTING : BoxState.DESTROYING,
          )
        } finally {
          await holder.release()
        }
      },
    )

    it.each([JobType.START_BOX, JobType.DESTROY_BOX])(
      'leaves %s retryable when the ownership lookup fails',
      async (expectedJob) => {
        const { target, key, complete, lifecycleJobs } = await pendingImport(await readyCheckpoint())
        const holder = await locks.acquireLease(key, 30)
        if (!holder) throw new Error('Could not hold the Box lock')
        const lookup = jest.spyOn(locks, 'getCode').mockRejectedValueOnce(new Error('Redis unavailable'))
        try {
          await complete()
          if (expectedJob === JobType.DESTROY_BOX) {
            await repository.requestDestroy(await boxes.findOneByOrFail({ id: target.id }))
          }
        } finally {
          await holder.release()
        }
        await Promise.all(deliveries)
        expect(lookup).toHaveBeenCalledWith(key)
        expect(await lifecycleJobs()).toHaveLength(0)
        expect(await boxes.findOneByOrFail({ id: target.id })).toMatchObject({ state: BoxState.STOPPED, pending: true })
        expect(await locks.isLocked(key)).toBe(false)

        await lifecycle.manager.syncInstanceState(target.id)
        expect((await lifecycleJobs()).map((job) => job.type)).toEqual([expectedJob])
      },
    )

    it('publishes the start before writing STARTING', async () => {
      const { target, syncAfterImport, lifecycleJobs } = await pendingImport(await readyCheckpoint())
      jobNotifications.length = 0
      const insert = jobService.createJob.bind(jobService)
      let visible: { state: BoxState; jobs: number; notifications: number } | undefined
      const create = jest.spyOn(jobService, 'createJob').mockImplementationOnce(async (...args) => {
        const job = await insert(...args)
        visible = {
          state: (await boxes.findOneByOrFail({ id: target.id })).state,
          jobs: (await lifecycleJobs()).length,
          notifications: jobNotifications.length,
        }
        return job
      })
      try {
        await syncAfterImport('restore')
        expect(visible).toEqual({ state: BoxState.STOPPED, jobs: 1, notifications: 1 })
        expect(jobNotifications).toEqual([{ visible: true, boxUnlocked: true }])
        const box = await boxes.findOneByOrFail({ id: target.id })
        expect(box.state).toBe(BoxState.STARTING)
        expect(await dataSource.getRepository(BoxLastActivity).findOneBy({ boxId: box.id })).toMatchObject({
          lastActivityAt: box.updatedAt,
        })
      } finally {
        create.mockRestore()
      }
    })

    it('keeps the original unfinished start when another owner tries to dispatch', async () => {
      const { target, key, complete, lifecycleJobs } = await pendingImport(await readyCheckpoint())
      const notify = jest.spyOn(jobService, 'notifyRunner').mockImplementationOnce(async () => {
        await redis.pexpire(key, 0)
        await lifecycle.manager.syncInstanceState(target.id)
      })
      const insert = jest.spyOn(jobService, 'createJob')
      try {
        await complete()
        await Promise.all(deliveries)
        expect(insert).toHaveBeenCalledTimes(2)
        expect(notify).toHaveBeenCalledTimes(1)
        expect((await lifecycleJobs()).map((job) => job.id)).toEqual([notify.mock.calls[0][1]])
        expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(BoxState.STOPPED)
      } finally {
        insert.mockRestore()
        notify.mockRestore()
      }
    })

    it('retains the published job if writing STARTING fails', async () => {
      const { target, complete, lifecycleJobs } = await pendingImport(await readyCheckpoint())
      jobNotifications.length = 0
      const insert = jest.spyOn(jobService, 'createJob')
      await dataSource.query(`ALTER TABLE box ADD CONSTRAINT reject_starting CHECK (state <> 'starting')`)
      try {
        await complete()
        await Promise.all(deliveries)
        expect(insert).toHaveBeenCalledTimes(1)
        expect((await lifecycleJobs()).map((job) => job.status)).toEqual([JobStatus.PENDING])
        expect(jobNotifications).toEqual([{ visible: true, boxUnlocked: true }])
        expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(BoxState.STOPPED)
        const states = events.emit.mock.calls.filter(
          ([name, event]) => name === BoxEvents.STATE_UPDATED && event.box.id === target.id,
        )
        expect(states.map(([, event]) => event.newState)).toEqual([BoxState.STOPPED])
      } finally {
        insert.mockRestore()
        await dataSource.query('ALTER TABLE box DROP CONSTRAINT reject_starting')
      }
    })

    it('keeps the committed start pollable if the runner notification fails', async () => {
      const { target, complete, lifecycleJobs } = await pendingImport(await readyCheckpoint())
      const notify = jest.spyOn(jobService['redis'], 'lpush').mockRejectedValueOnce(new Error('Redis offline'))
      try {
        await complete()
        await Promise.all(deliveries)
        expect(notify).toHaveBeenCalledTimes(1)
        expect((await lifecycleJobs()).map((job) => job.status)).toEqual([JobStatus.PENDING])
        expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(BoxState.STARTING)
      } finally {
        notify.mockRestore()
      }
    })

    it.each(['restore', 'ordinary'] as const)(
      'skips %s startup if the ownership read before dispatch fails',
      async (path) => {
        const { target, syncAfterImport, lifecycleJobs } = await pendingImport(await readyCheckpoint())
        const lookup = jest.spyOn(locks, 'getCode').mockRejectedValueOnce(new Error('Redis unavailable'))
        await syncAfterImport(path)
        expect(lookup).toHaveBeenCalledTimes(1)
        expect(await lifecycleJobs()).toHaveLength(0)
        expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(BoxState.STOPPED)
      },
    )

    it.each(['lease abort', 'deadline', 'abort after dispatch'])(
      'finishes a stalled ownership lookup on %s',
      async (boundary) => {
        const { target, key, complete, lifecycleJobs } = await pendingImport(await readyCheckpoint())
        const controller = new AbortController()
        const acquire = locks.waitForLease.bind(locks)
        jest.spyOn(locks, 'waitForLease').mockImplementationOnce(async (...args) => {
          const lease = await acquire(...args)
          jest.spyOn(lease, 'signal', 'get').mockReturnValue(controller.signal)
          return lease
        })
        let entered!: () => void
        let resume!: () => void
        const reading = new Promise<void>((resolve) => {
          entered = resolve
        })
        const stalled = new Promise<void>((resolve) => {
          resume = resolve
        })
        const getCode = locks.getCode.bind(locks)
        const lookup = jest.spyOn(locks, 'getCode')
        if (boundary === 'abort after dispatch') lookup.mockImplementationOnce(getCode)
        lookup.mockImplementationOnce(async (key) => {
          const original = await getCode(key)
          entered()
          await stalled
          return original
        })
        await complete()
        await reading
        const done = Promise.all(deliveries)
        let timer: ReturnType<typeof setTimeout> | undefined
        try {
          expect(lifecycle.manager.activeJobs.size).toBe(1)
          if (boundary !== 'deadline') controller.abort()
          const guard = new Promise<void>((resolve) => {
            timer = setTimeout(resolve, boundary === 'deadline' ? 2500 : 500)
          })
          await Promise.race([done, guard])
          expect(lifecycle.manager.activeJobs.size).toBe(0)
          expect(await locks.isLocked(key)).toBe(false)
        } finally {
          clearTimeout(timer)
          resume()
          await done
        }
        expect(await lifecycleJobs()).toHaveLength(boundary === 'abort after dispatch' ? 1 : 0)
        expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(BoxState.STOPPED)
      },
    )

    it.each(['organization lookup', 'job insertion'])('rejects a stale CREATED start at %s', async (pauseAt) => {
      const { target, key, complete, lifecycleJobs } = await pendingImport(await readyCheckpoint())
      const { adapter, organizations, moduleRef } = lifecycle
      const read = repository.findWithCheckpointState.bind(repository)
      // Finish the import while CREATED holds the lock, before it reads STOPPED.
      const lookup = jest.spyOn(repository, 'findWithCheckpointState').mockImplementationOnce(async (...args) => {
        await complete()
        return read(...args)
      })
      const finishOnSuccessor = async () => {
        await redis.pexpire(key, 0)
        await Promise.all(deliveries)
        const [job] = await lifecycleJobs()
        const handler = new JobStateHandlerService(repository, locks, {} as never, {} as never, receiver)
        await handler.handleJobCompletion(await finish(job.id))
      }
      const dispatch = adapter.startBox.bind(adapter)
      const start = jest.spyOn(adapter, 'startBox')
      if (pauseAt === 'organization lookup') {
        jest.spyOn(organizations, 'findOne').mockImplementationOnce(async () => {
          await finishOnSuccessor()
          return organization
        })
      } else {
        start.mockImplementationOnce(async (...args) => {
          await finishOnSuccessor()
          return dispatch(...args)
        })
      }
      try {
        await moduleRef.get(EventEmitter2).emitAsync(BoxEvents.CREATED, new BoxCreatedEvent(target))
      } finally {
        lookup.mockRestore()
      }
      expect((await lifecycleJobs()).map((job) => job.status)).toEqual([JobStatus.COMPLETED])
      expect(start).toHaveBeenCalledTimes(pauseAt === 'organization lookup' ? 1 : 2)
      expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(BoxState.STARTED)
    })

    it.each(['restore', 'ordinary'] as const)(
      'retries %s startup when inbound access changes before job insertion',
      async (path) => {
        const { target, syncAfterImport, lifecycleJobs } = await pendingImport(await readyCheckpoint())
        const start = jest.spyOn(lifecycle.adapter, 'startBox')
        jest.spyOn(lifecycle.organizations, 'findOne').mockImplementationOnce(async () => {
          await lifecycleService().updateInboundEnabled(target.id, !target.inboundEnabled, organizationId)
          return organization
        })
        await syncAfterImport(path)
        expect((await lifecycleJobs()).map((job) => job.type)).toEqual([JobType.START_BOX])
        expect(start.mock.calls.map((call) => call[3])).toMatchObject([
          { inboundEnabled: target.inboundEnabled },
          { inboundEnabled: !target.inboundEnabled },
        ])
        expect(await boxes.findOneByOrFail({ id: target.id })).toMatchObject({
          state: BoxState.STARTING,
          inboundEnabled: !target.inboundEnabled,
        })
      },
    )

    it.each([
      {
        state: BoxState.STOPPED,
        status: 400,
        body: { message: 'runner refused to start' },
        reason: 'runner refused to start',
      },
      { state: BoxState.STARTING, status: 200, body: { state: 'starting' }, reason: 'Timeout while starting box' },
    ])(
      'records a late v0 failure from $state while the worker still owns the Box',
      async ({ state, status, body, reason }) => {
        const target = await source()
        await boxes.update(target.id, { state, desiredState: BoxDesiredState.STARTED, pending: true })
        lifecycle.activity.getLastActivityAt.mockResolvedValue(new Date(0))
        const clock = jest.spyOn(Date, 'now')
        const server = createServer((request, response) => {
          request.resume()
          // Advance the sync clock only after the real v0 request reaches the runner.
          clock.mockReturnValue(Date.now() + 10_500)
          response.writeHead(status, { 'Content-Type': 'application/json' })
          response.end(JSON.stringify(body))
        })
        try {
          server.listen(0, '127.0.0.1')
          await once(server, 'listening')
          const address = server.address()
          if (!address || typeof address === 'string') throw new Error('Expected a TCP runner address')
          runner.apiVersion = '0'
          runner.apiUrl = `http://127.0.0.1:${address.port}`
          const adapter = new RunnerAdapterV0()
          await adapter.init(runner)
          jest.spyOn(lifecycle.adapters, 'create').mockResolvedValue(adapter)
          await lifecycle.manager.syncInstanceState(target.id)
          expect(await boxes.findOneByOrFail({ id: target.id })).toMatchObject({
            state: BoxState.ERROR,
            pending: false,
            errorReason: reason,
          })
        } finally {
          clock.mockRestore()
          server.close()
        }
      },
    )

    it.each(['restore', 'ordinary', 'runner error', 'startup timeout'] as const)(
      'rechecks ownership after waiting for the Box row (%s)',
      async (path) => {
        const { target, key, complete, lifecycleJobs } = await pendingImport(await readyCheckpoint())
        events.emit.mockReset()
        await complete()
        const waitingForRunner = path === 'runner error' || path === 'startup timeout'
        if (waitingForRunner) {
          await boxes.update(target.id, { state: BoxState.STARTING })
          jest.spyOn(lifecycle.adapter, 'boxInfo').mockResolvedValue({
            state: path === 'runner error' ? BoxState.ERROR : BoxState.STARTING,
          })
          lifecycle.activity.getLastActivityAt.mockResolvedValue(new Date(0))
        } else {
          jest.spyOn(lifecycle.organizations, 'findOne').mockRejectedValue(new Error('Organization lookup failed'))
        }
        const sync = () =>
          lifecycle.manager.syncInstanceState(target.id, {
            lockWait: path === 'restore' ? AbortSignal.timeout(30_000) : undefined,
          })
        const owner = new LockCode('successor')
        try {
          const { pending } = await dataSource.transaction(async (blocker) => {
            await blocker.query('SELECT id FROM box WHERE id = $1 FOR UPDATE', [target.id])
            const pending = sync()
            // Transfer only the Redis key once the other PostgreSQL connection is blocked.
            const deadline = Date.now() + 3000
            while (Date.now() < deadline) {
              const [waiter] = await blocker.query(
                'SELECT 1 FROM pg_locks WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid))',
              )
              if (waiter) {
                await redis.pexpire(key, 0)
                await locks.lock(key, 30, owner)
                return { pending }
              }
              await new Promise((resolve) => setTimeout(resolve, 10))
            }
            throw new Error('The error writer did not wait for the Box row')
          })
          await pending
          expect((await locks.getCode(key))?.getCode()).toBe(owner.getCode())
          expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(
            waitingForRunner ? BoxState.STARTING : BoxState.STOPPED,
          )
          expect(await lifecycleJobs()).toHaveLength(0)
          expect(events.emit).not.toHaveBeenCalledWith(
            BoxEvents.STATE_UPDATED,
            expect.objectContaining({ newState: BoxState.ERROR }),
          )
        } finally {
          await locks.releaseLease(key, owner)
        }
        // The same failure must still be recorded by a worker that owns the lock.
        await sync()
        expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(BoxState.ERROR)
      },
    )

    it.each(['restore', 'ordinary'] as const)('leaves a failed %s lookup to the new lock owner', async (path) => {
      const { target, key, syncAfterImport, lifecycleJobs } = await pendingImport(await readyCheckpoint())
      const owner = new LockCode('successor')
      jest.spyOn(lifecycle.organizations, 'findOne').mockImplementationOnce(async () => {
        await redis.pexpire(key, 0)
        await locks.lock(key, 30, owner)
        throw new Error('Organization lookup failed')
      })
      try {
        await syncAfterImport(path)
        expect((await locks.getCode(key))?.getCode()).toBe(owner.getCode())
        expect(await lifecycleJobs()).toHaveLength(0)
        expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(BoxState.STOPPED)
      } finally {
        await locks.releaseLease(key, owner)
      }
    })

    it.each(['organization lookup', 'job insertion'])('skips a stale start paused at %s', async (pauseAt) => {
      const { target, key, complete, lifecycleJobs } = await pendingImport(await readyCheckpoint())
      const { manager, organizations, adapter } = lifecycle
      let entered!: () => void
      let resume!: () => void
      const paused = new Promise<void>((resolve) => {
        entered = resolve
      })
      const blocked = new Promise<void>((resolve) => {
        resume = resolve
      })
      const dispatch = adapter.startBox.bind(adapter)
      const start = jest.spyOn(adapter, 'startBox')
      const acquire = locks.waitForLease.bind(locks)
      const waiting = jest.spyOn(locks, 'waitForLease')
      const renew = jest.spyOn(locks, 'renewLease')
      if (pauseAt === 'organization lookup') {
        waiting.mockImplementationOnce((key, _ttl, signal) => acquire(key, 1, signal))
        renew.mockRejectedValue(new Error('Redis renewal failed'))
        jest.spyOn(organizations, 'findOne').mockImplementationOnce(async () => {
          entered()
          await blocked
          return organization
        })
      } else {
        start.mockImplementationOnce(async (...args) => {
          entered()
          await blocked
          return dispatch(...args)
        })
      }

      await complete()
      try {
        await paused
        const lease = await waiting.mock.results[0].value
        if (pauseAt === 'organization lookup') {
          if (!lease.signal.aborted) await once(lease.signal, 'abort')
          expect(renew).toHaveBeenCalledTimes(2)
        }
        await redis.pexpire(key, 0)
        await manager.syncInstanceState(target.id)
        const [job] = await lifecycleJobs()
        expect(job.type).toBe(JobType.START_BOX)
        const handler = new JobStateHandlerService(repository, locks, {} as never, {} as never, receiver)
        await handler.handleJobCompletion(await finish(job.id))
        expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(BoxState.STARTED)
      } finally {
        resume()
        await Promise.all(deliveries)
      }
      expect((await lifecycleJobs()).map((job) => job.status)).toEqual([JobStatus.COMPLETED])
      expect(start).toHaveBeenCalledTimes(pauseAt === 'organization lookup' ? 1 : 2)
      expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(BoxState.STARTED)
    })

    it.each(['ownership check', 'job insertion'])('skips a stale stored destroy intent at %s', async (pauseAt) => {
      const { target, key, complete, lifecycleJobs } = await pendingImport(await readyCheckpoint())
      const holder = await locks.acquireLease(key, 30)
      if (!holder) throw new Error('Could not hold the Box lock')
      const { adapter } = lifecycle
      try {
        await complete()
        await repository.requestDestroy(await boxes.findOneByOrFail({ id: target.id }))
        const info = adapter.boxInfo.bind(adapter)
        const destroy = adapter.destroyBox.bind(adapter)
        const lookup = jest.spyOn(adapter, 'boxInfo')
        const dispatch = jest.spyOn(adapter, 'destroyBox')
        if (pauseAt === 'ownership check') {
          lookup.mockImplementationOnce(async (id) => {
            const result = await info(id)
            await redis.pexpire(key, 0)
            return result
          })
        } else {
          dispatch.mockImplementationOnce(async (...args) => {
            await boxes.update(target.id, { state: BoxState.DESTROYED, pending: false })
            return destroy(...args)
          })
        }
        await holder.release()
        await Promise.all(deliveries)
        expect(lookup).toHaveBeenCalledTimes(1)
        expect((await lifecycleJobs()).map((job) => job.type)).toEqual([])
        expect(dispatch).toHaveBeenCalledTimes(pauseAt === 'ownership check' ? 0 : 1)
        expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(
          pauseAt === 'ownership check' ? BoxState.STOPPED : BoxState.DESTROYED,
        )
      } finally {
        await holder.release()
      }
    })

    it.each(['aborted renewal', 'expired key'])('skips dispatch with unchanged Box state after %s', async (loss) => {
      const { target, key, complete, lifecycleJobs } = await pendingImport(await readyCheckpoint())
      const acquire = locks.waitForLease.bind(locks)
      const waiting = jest.spyOn(locks, 'waitForLease')
      if (loss === 'aborted renewal') {
        waiting.mockImplementationOnce((key, _ttl, signal) => acquire(key, 1, signal))
        jest.spyOn(locks, 'renewLease').mockRejectedValue(new Error('Redis renewal failed'))
      }
      let observedLoss = false
      jest.spyOn(lifecycle.organizations, 'findOne').mockImplementationOnce(async () => {
        const lease = await waiting.mock.results[0].value
        if (loss === 'aborted renewal') {
          // Keep the key alive so the abort signal alone must stop dispatch.
          await redis.expire(key, 30)
          if (!lease.signal.aborted) await once(lease.signal, 'abort')
          observedLoss = lease.signal.aborted && (await locks.isLocked(key))
        } else {
          observedLoss = (await redis.pexpire(key, 0)) === 1 && !lease.signal.aborted
        }
        return organization
      })
      await complete()
      await Promise.all(deliveries)
      expect(observedLoss).toBe(true)
      expect((await lifecycleJobs()).map((job) => job.type)).toEqual([])
      expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(BoxState.STOPPED)
    })

    it('skips a normal lock reply delayed past the TTL and preserves the successor lock', async () => {
      const { target, key, complete, lifecycleJobs } = await pendingImport(await readyCheckpoint())
      events.emit.mockReset()
      await complete()
      const lock = locks.lock.bind(locks)
      jest.spyOn(locks, 'lock').mockImplementationOnce(async (key, ttl, code) => {
        const acquired = await lock(key, ttl, code)
        expect(acquired).toBe(true)
        await redis.pexpire(key, 0)
        expect(await lock(key, ttl, new LockCode('successor'))).toBe(true)
        jest.useFakeTimers({ doNotFake: ['nextTick', 'setImmediate', 'setTimeout', 'clearTimeout', 'queueMicrotask'] })
        jest.setSystemTime(Date.now() + (ttl + 1) * 1000)
        return acquired
      })
      try {
        await lifecycle.manager.syncInstanceState(target.id)
        expect((await lifecycleJobs()).map((job) => job.type)).toEqual([])
        expect((await boxes.findOneByOrFail({ id: target.id })).state).toBe(BoxState.STOPPED)
        expect((await locks.getCode(key))?.getCode()).toBe('successor')
      } finally {
        jest.useRealTimers()
        await redis.del(key)
      }
    })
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
      status: 503,
      response: { code: 'upstream_unavailable' },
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
    expect(events.emit).toHaveBeenCalledWith(
      BoxEvents.STATE_UPDATED,
      expect.objectContaining({
        oldState: BoxState.RESTORING,
        newState: BoxState.ERROR,
        cause: { actorKind: 'user', reason: 'checkpoint_cancelled' },
      }),
    )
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
      releaseLease: jest.fn(),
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

  it.each([BoxState.ERROR, BoxState.DESTROYED])('retains a %s Box until drain cleanup finishes', async (state) => {
    const box = await source('migration-cleanup')
    const old = new Date(Date.now() - 8 * 24 * 60 * 60 * 1000)
    const migrations = dataSource.getRepository(BoxMigration)
    await migrations.insert({
      boxId: box.id,
      sourceRunnerId: box.runnerId,
      state: BoxMigrationState.PENDING_ROLLBACK,
      updatedAt: box.updatedAt,
    })
    await boxes.update(box.id, { state, desiredState: BoxDesiredState.DESTROYED, runnerId: null, updatedAt: old })
    const service = lifecycleService()
    const clean = () => (state === BoxState.ERROR ? service.cleanupStaleErrorBoxes() : service.cleanupDestroyedBoxes())
    await clean()
    expect(await boxes.existsBy({ id: box.id })).toBe(true)
    expect(await migrations.existsBy({ boxId: box.id })).toBe(true)
    await migrations.update(box.id, { state: BoxMigrationState.COMPLETED })
    await clean()
    expect(await boxes.existsBy({ id: box.id })).toBe(false)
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
