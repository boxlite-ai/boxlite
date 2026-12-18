import { billingAdmission } from './billing-admission'
import { BoxSecretCleanup1796083200000 } from '../../migrations/pre-deploy/1796083200000-box-secret-cleanup-migration'
import { SecretCredentialService } from './secret-credential.service'
import { AddSecretCredential1794873600000 } from '../../migrations/pre-deploy/1794873600000-add-secret-credential-migration'
// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { randomUUID } from 'node:crypto'
import { ConfigService } from '@nestjs/config'
import { DataSource, Repository } from 'typeorm'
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
import { CheckpointService } from './checkpoint.service'
import { IndexBoxOrganizationForProxy1795000000000 } from '../../migrations/pre-deploy/1795000000000-index-box-organization-for-proxy-migration'
import { AddOutboundProxyRegistry1795000001000 } from '../../migrations/pre-deploy/1795000001000-add-outbound-proxy-registry-migration'
import { ExtendOutboundProxyRuntimeState1795153000000 } from '../../migrations/pre-deploy/1795153000000-extend-outbound-proxy-runtime-state-migration'
import { AddProxyReferenceIntent1797379200000 } from '../../migrations/pre-deploy/1797379200000-add-proxy-reference-intent-migration'
import { ProxyBootStore } from '../outbound-proxy/proxy-boot.store'
import { ProxyBootService } from '../outbound-proxy/proxy-boot.service'
import { ProxyRouteService } from '../outbound-proxy/proxy-route.service'
import { mkdtempSync, readdirSync, rmSync } from 'node:fs'
import { join } from 'node:path'
import { tmpdir } from 'node:os'
import { withV2Runner } from '../outbound-proxy/tests/v2-runner'
import { ProxyRouteClient } from '../runner-adapter/proxy-route'
import { RunnerAdapterV2 } from '../runner-adapter/runnerAdapter.v2'
import Redis from 'ioredis'
import { ProxyCredentialCipher } from '../outbound-proxy/proxy-credential-cipher'
import { ProxyExchange } from '../outbound-proxy/proxy-exchange'
import { ProxyRegistryStore } from '../outbound-proxy/proxy-registry.store'
import { CheckpointJobReceiver } from './checkpoint-job-receiver.service'
import { BoxMigrationManager } from '../managers/box-migration.manager'
import { BoxMigrationJobReceiver } from './box-migration-job-receiver.service'
import { ProxyMigration, verifyMigration } from '../outbound-proxy/proxy-migration'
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
import { JobStateHandlerService } from './job-state-handler.service'
import { BoxCreationCompensationService } from './box-creation-compensation.service'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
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
  let runner: Runner
  let service: CheckpointService
  let boots: ProxyBootStore
  const exchange = { request: jest.fn() }
  const keys = new ProxyCredentialCipher(JSON.stringify({ test: Buffer.alloc(32, 7).toString('base64') }))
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
    await dataSource.query('CREATE TABLE organization (id uuid PRIMARY KEY)')
    await dataSource.query('INSERT INTO organization VALUES ($1)', [organizationId])
    const migrationRunner = dataSource.createQueryRunner()
    try {
      await new IndexBoxOrganizationForProxy1795000000000().up(migrationRunner)
      await new AddOutboundProxyRegistry1795000001000().up(migrationRunner)
      await new ExtendOutboundProxyRuntimeState1795153000000().up(migrationRunner)
      await new AddProxyReferenceIntent1797379200000().up(migrationRunner)
      await new AddSecretCredential1794873600000().up(migrationRunner)
      await new BoxSecretCleanup1796083200000().up(migrationRunner)
    } finally {
      await migrationRunner.release()
    }
    checkpoints = dataSource.getRepository(Checkpoint)
    boxes = dataSource.getRepository(Box)
    states = dataSource.getRepository(BoxCheckpointState)
    jobs = dataSource.getRepository(Job)
    const jobService = new JobService(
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
    receiver = new CheckpointJobReceiver(
      dataSource,
      cache as never,
      events as unknown as EventEmitter2,
      uploadNotifications as never,
    )
    repository = new BoxRepository(dataSource, events as unknown as EventEmitter2, cache as any)
    const poll = exchange as unknown as ProxyExchange
    boots = new ProxyBootStore(dataSource, keys, repository, poll)
    service = new CheckpointService(dataSource, config, jobService, cache as any, archiveStore as never, poll, receiver)
    recovery = new CheckpointRecoverService(
      service,
      jobService,
      { assertOrganizationIsNotSuspended: jest.fn() } as any,
      resourceLimits as any,
      imageAdmission as any,
      repository,
      runnerSelection as never,
      events as unknown as EventEmitter2,
      boots,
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
    exchange.request.mockReset()
    await dataSource.query('TRUNCATE outbound_proxy_registration CASCADE')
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

  describe('V2 proxy boot ownership', () => {
    const locks = { lock: jest.fn().mockResolvedValue(true), unlock: jest.fn().mockResolvedValue(undefined) }
    let target: Box
    beforeEach(async () => {
      locks.unlock.mockClear()
      const registry = new ProxyRegistryStore(dataSource, keys)
      await registry.create(organizationId, { name: 'reserved', url: 'https://proxy.example.com', credential: null })
      runner.capabilities = ['outbound-proxy-v1']
      runner.lastChecked = new Date()
      await dataSource.getRepository(Runner).save(runner)
      target = Object.assign(new Box('us', 'allocated'), {
        organizationId,
        runnerId: runner.id,
        osUser: 'root',
        state: BoxState.UNKNOWN,
        pending: true,
        image: 'alpine:3.21',
        cpu: 1,
        mem: 1,
        disk: 2,
      })
      await repository.insert(target, undefined, (tx) => boots.reserve(tx, target, runner, 'reserved'))
    })

    it.each([JobStatus.COMPLETED, JobStatus.FAILED])('ignores a late ordinary CREATE_BOX %s', async (status) => {
      const handler = new JobStateHandlerService(
        repository,
        locks as never,
        {} as never,
        {
          reasonFor: async (_: Box, reason: string) => reason,
          isImageRelatedFailure: () => false,
        } as never,
        receiver,
        undefined,
        undefined,
        boots,
      )
      await handler.handleJobCompletion(
        new Job({
          type: JobType.CREATE_BOX,
          status,
          resourceId: target.id,
          resourceType: ResourceType.BOX,
          runnerId: runner.id,
          errorMessage: 'old job',
        }),
      )
      expect(await boxes.findOneByOrFail({ id: target.id })).toMatchObject({ state: BoxState.UNKNOWN, pending: true })
      expect(locks.unlock).not.toHaveBeenCalled()
    })

    it('leaves rejection cleanup to the matching proxy attempt', async () => {
      await boxes.update(target.id, { creationAdmission: BoxCreationAdmission.REJECTED })
      const compensation = new BoxCreationCompensationService(
        repository,
        events as never,
        locks as never,
        {} as never,
        boots,
      )
      await compensation.request(target.id)
      expect(await boxes.findOneByOrFail({ id: target.id })).toMatchObject({
        state: BoxState.UNKNOWN,
        desiredState: BoxDesiredState.STARTED,
        pending: true,
      })
    })

    it('keeps the reserved state after a sync error until exact retirement', async () => {
      const action = { run: jest.fn().mockRejectedValue(new Error('interrupted')) }
      const manager = new BoxManager(
        repository,
        {} as never,
        {} as never,
        locks as never,
        action as never,
        {} as never,
        {} as never,
        { reasonFor: async () => 'sync failed' } as never,
        { get: () => undefined } as never,
        boots,
      )
      await manager.syncInstanceState(target.id)
      expect(action.run).toHaveBeenCalled()
      expect(await boxes.findOneByOrFail({ id: target.id })).toMatchObject({ state: BoxState.UNKNOWN, pending: true })
    })
  })

  async function stoppedProxySource() {
    const box = await source()
    const registry = new ProxyRegistryStore(dataSource, keys)
    await registry.create(organizationId, { name: 'egress', url: 'https://proxy.example.com', credential: null })
    const [{ id }] = await dataSource.query('SELECT id FROM outbound_proxy_registration')
    const attempt = randomUUID()
    const owner = {
      key: { runner_id: runner.id, attempt_id: attempt },
      nativeId: 'native-source',
      epoch: randomUUID(),
      phase: 'stopped',
    }
    await boxes.update(box.id, { outboundEnabled: true, outboundAllowNet: ['allowed.example'] })
    await dataSource.query(
      `INSERT INTO outbound_proxy_reference
       (organization_id, box_id, kind, registration_id, revision, runner_id, runtime_epoch, attempt_id, intent)
       VALUES ($1, $2, 'committed', $3, 1, $4, $5, $6, $7)`,
      [organizationId, box.id, id, runner.id, owner.epoch, attempt, owner],
    )
    return { box, owner, registry, attempt, id }
  }

  async function migrationFixture(box: Box, target: Runner, store = boots) {
    const locks = { lock: jest.fn().mockResolvedValue(true), unlock: jest.fn() }
    const jobService = { createJob: jest.fn() }
    const migrationReceiver = new BoxMigrationJobReceiver(dataSource, locks as never, cache as never, store)
    const manager = new BoxMigrationManager(
      dataSource,
      runnerSelection as never,
      jobService as never,
      locks as never,
      { getOrThrow: () => 'gs://checkpoint-tests/migration/' } as never,
      new ProxyMigration(store, migrationReceiver),
    )
    runnerSelection.getRandomAvailableRunner.mockResolvedValue(target)
    const migrations = dataSource.getRepository(BoxMigration)
    const current = await boxes.findOneByOrFail({ id: box.id })
    await migrations.insert({
      boxId: box.id,
      state: BoxMigrationState.PENDING_EXPORT,
      arcPath: '',
      updatedAt: current.updatedAt,
    })
    const read = async () => migrations.findOneBy({ boxId: box.id })
    const pin = async () =>
      (await dataSource.query('SELECT * FROM outbound_proxy_reference WHERE box_id=$1', [box.id]))[0]
    return { manager, read, pin, jobService, migrationReceiver }
  }

  async function migrationPeers() {
    const target = new Runner({
      region: 'us',
      name: 'second',
      apiKey: 'second-fixture',
      apiVersion: '2',
      cpu: 64,
      memoryGiB: 128,
      diskGiB: 1000,
    })
    for (const peer of [runner, target]) {
      peer.state = RunnerState.READY
      peer.capabilities = ['outbound-proxy-v1']
      peer.lastChecked = new Date()
      peer.draining = peer === runner
      await dataSource.getRepository(Runner).save(peer)
    }
    return target
  }

  async function exportedMigration() {
    const { box, owner, id } = await stoppedProxySource()
    const target = await migrationPeers()
    const fixture = await migrationFixture(box, target)
    exchange.request.mockImplementation(async (peer, boxId, operation, body, nonce) => {
      if (operation === 'probe')
        return {
          runner_id: peer.id,
          version: 1,
          operations: [
            'live-binding-v1',
            'managed-route',
            'migration',
            'start',
            'receipt',
            'retire',
            'release-gate',
            'restart-volumes',
          ],
        }
      const work = { id: randomUUID(), box_id: boxId, runner_id: peer.id, operation, body: JSON.stringify(body), nonce }
      await verifyMigration(boots, work, peer.apiKey, 'grant', body.source?.nativeId)
      if (body.type === JobType.EXPORT_BOX)
        return {
          box_id: boxId,
          native_id: owner.nativeId,
          receipt: {
            ...body.reference,
            sha256: 'a'.repeat(64),
            sizeBytes: 200,
            pinnedImage: 'alpine@sha256:' + 'b'.repeat(64),
          },
        }
      if (body.type === JobType.IMPORT_BOX) return { box_id: boxId, native_id: 'native-target' }
      if (body.type === JobType.ROLLBACK_IMPORT_BOX)
        return {
          box_id: boxId,
          receipt: { key: body.key, outcome: 'retired', allocationClosed: true, noSpawn: true, epoch: null },
        }
      return { box_id: boxId }
    })
    await fixture.manager.submitMigrationJobs()
    expect((await fixture.read())?.state).toBe(BoxMigrationState.PENDING_IMPORT)
    return { ...fixture, box, target, owner, id }
  }

  it('retries a lost import on the same V2 and commits the original Box and pin together', async () => {
    const { box, target, manager, read, pin, jobService, id } = await exportedMigration()
    const respond = exchange.request.getMockImplementation()
    if (!respond) throw new Error('Missing migration responder')
    let dropped = false
    exchange.request.mockImplementation(async (...args) => {
      const result = await respond(...args)
      if (args[3].type === JobType.IMPORT_BOX && !dropped) {
        dropped = true
        throw new Error('lost import acknowledgment')
      }
      return result
    })
    await manager.submitMigrationJobs()
    expect((await read())?.runnerId).toEqual(target.id)
    expect((await pin()).runner_id).toEqual(runner.id)
    await manager.submitMigrationJobs()
    expect(runnerSelection.getRandomAvailableRunner).toHaveBeenCalledWith(
      expect.objectContaining({ requiresProxy: true, excludedRunnerIds: [runner.id] }),
    )
    expect(runnerSelection.getRandomAvailableRunner).toHaveBeenCalledTimes(1)
    const attempts = exchange.request.mock.calls.filter((call) => call[3].type === JobType.IMPORT_BOX)
    expect(attempts).toHaveLength(2)
    expect(JSON.stringify(attempts[0].slice(3))).toEqual(JSON.stringify(attempts[1].slice(3)))
    expect((await read())?.state).toBe(BoxMigrationState.PENDING_DISCARD_EXPORTED)
    expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({
      runnerId: target.id,
      state: BoxState.STOPPED,
      outboundAllowNet: ['allowed.example'],
    })
    expect(await pin()).toMatchObject({
      registration_id: id,
      revision: 1,
      udp: 'blocked',
      runner_id: target.id,
      intent: { nativeId: 'native-target', imported: true },
    })
    expect(jobService.createJob).not.toHaveBeenCalled()
  })

  it.each(['V0', 'old', 'paused', 'stale'])(
    'refuses a migration target with status %s before reservation',
    async (reason) => {
      const { target, manager, pin, jobService, read } = await exportedMigration()
      if (reason === 'V0') target.apiVersion = '0'
      if (reason === 'old') target.capabilities = []
      if (reason === 'paused') target.unschedulable = true
      if (reason === 'stale') target.lastChecked = new Date(0)
      await dataSource.getRepository(Runner).save(target)
      await manager.submitMigrationJobs()
      expect((await pin()).intent.migration.target).toBeUndefined()
      expect((await read())?.runnerId).toBeNull()
      expect(exchange.request).toHaveBeenCalledTimes(1)
      expect(jobService.createJob).not.toHaveBeenCalled()
    },
  )

  it('leaves the stopped source intact when the exporting replica lacks a keyring', async () => {
    const { box } = await stoppedProxySource()
    const target = await migrationPeers()
    const keyless = new ProxyBootStore(dataSource, new ProxyCredentialCipher(undefined), repository, boots.exchange)
    const { manager, pin, jobService } = await migrationFixture(box, target, keyless)
    const before = await pin()
    await manager.submitMigrationJobs()
    expect(exchange.request).not.toHaveBeenCalled()
    expect(jobService.createJob).not.toHaveBeenCalled()
    expect(await pin()).toEqual(before)
  })

  it('separates source retirement from destroying an imported disk before its first boot', async () => {
    const { box, target, manager, read, pin, owner, id } = await exportedMigration()
    await manager.submitMigrationJobs()
    const imported = await pin()
    expect(imported).toMatchObject({ runner_id: target.id, registration_id: id, intent: { imported: true } })
    const sourceProof = {
      key: owner.key,
      nativeId: owner.nativeId,
      outcome: 'retired',
      allocationClosed: true,
      epoch: owner.epoch,
    }
    const targetProof = {
      key: imported.intent.key,
      nativeId: imported.intent.nativeId,
      outcome: 'retired',
      allocationClosed: true,
      noSpawn: true,
    }
    exchange.request.mockResolvedValueOnce({ box_id: box.id, receipt: targetProof })
    await manager.submitRollbackJobs()
    expect((await read())?.state).toBe(BoxMigrationState.PENDING_DISCARD_EXPORTED)
    expect(await pin()).toEqual(imported)
    exchange.request.mockResolvedValueOnce({ box_id: box.id, receipt: sourceProof })
    await manager.submitRollbackJobs()
    expect((await read())?.state).toBe(BoxMigrationState.COMPLETED)

    await boxes.update(box.id, { pending: true, desiredState: BoxDesiredState.DESTROYED })
    const client = new ProxyRouteClient(target, box.id, boots.exchange, true)
    const key = await boots.stopTarget(box.id, target.id, client)
    const destroy = (receipt: unknown) => boots.stopped(box.id, key, client, { box_id: box.id, receipt })
    for (const receipt of [
      sourceProof,
      { ...targetProof, epoch: owner.epoch },
      { ...targetProof, allocationClosed: false },
      { ...targetProof, noSpawn: false },
    ]) {
      await expect(destroy(receipt)).rejects.toMatchObject({ status: 409 })
      expect(await pin()).toMatchObject({ runner_id: target.id, registration_id: id, revision: 1 })
    }
    await expect(destroy(targetProof)).resolves.toMatchObject({ state: BoxState.DESTROYED })
    expect(await pin()).toBeUndefined()
  })

  it('keeps a UDP migration unassigned until the target proves UDP support', async () => {
    const { box, target, manager, read, pin, jobService } = await exportedMigration()
    await dataSource.query("UPDATE outbound_proxy_reference SET udp='proxy' WHERE box_id=$1", [box.id])
    const before = await pin()
    await manager.submitMigrationJobs()
    expect(exchange.request.mock.calls.map((call) => call[2])).toEqual(['migration', 'probe'])
    expect((await read())?.runnerId).toBeNull()
    expect(await pin()).toEqual(before)

    const respond = exchange.request.getMockImplementation()
    if (!respond) throw new Error('Missing migration responder')
    exchange.request.mockImplementationOnce(async (...args) => {
      const probe = await respond(...args)
      return { ...probe, operations: [...probe.operations, 'proxy-udp-v1'] }
    })
    await manager.submitMigrationJobs()
    expect(await pin()).toMatchObject({
      runner_id: target.id,
      udp: 'proxy',
      intent: { imported: true, key: { policy: { policy: { udp: 'proxy' } } } },
    })
    expect(jobService.createJob).not.toHaveBeenCalled()
  })

  it('does not accept an ordinary import callback or a probe missing migration support', async () => {
    const { box, target, manager, read, pin, migrationReceiver, jobService } = await exportedMigration()
    const before = await pin()
    await migrationReceiver.handleJobCompletion(
      Object.assign(Object.create(Job.prototype), {
        type: JobType.IMPORT_BOX,
        status: JobStatus.COMPLETED,
        resourceId: box.id,
        runnerId: target.id,
      }),
    )
    exchange.request.mockResolvedValueOnce({
      runner_id: target.id,
      version: 1,
      operations: ['live-binding-v1', 'managed-route', 'start', 'receipt', 'release-gate', 'retire', 'restart-volumes'],
    })
    await manager.submitMigrationJobs()
    expect(await pin()).toEqual(before)
    expect((await read())?.state).toBe(BoxMigrationState.PENDING_IMPORT)
    expect((await read())?.runnerId).toBeNull()
    expect(jobService.createJob).not.toHaveBeenCalled()
    expect(exchange.request.mock.calls.map((call) => call[2])).toEqual(['migration', 'probe'])
  })

  it('releases the export when the Box is touched and no target is available', async () => {
    const { box, manager, read, pin } = await exportedMigration()
    runnerSelection.getRandomAvailableRunner.mockRejectedValue(new Error('no available target'))
    await boxes.update(box.id, { pending: true, desiredState: BoxDesiredState.STARTED })
    await manager.submitMigrationJobs()
    expect((await read())?.state).toBe(BoxMigrationState.PENDING_ROLLBACK)
    await manager.submitRollbackJobs()
    expect(await read()).toBeNull()
    expect((await pin()).intent.migration).toBeUndefined()
  })

  it('rolls back the imported copy before removing the archive if the target pauses during import', async () => {
    const { target, manager, read, pin, owner, box } = await exportedMigration()
    const respond = exchange.request.getMockImplementation()
    if (!respond) throw new Error('Missing migration responder')
    exchange.request.mockImplementation(async (...args) => {
      const reply = await respond(...args)
      if (args[3].type === JobType.IMPORT_BOX)
        await dataSource.getRepository(Runner).update(target.id, { unschedulable: true })
      return reply
    })
    await manager.submitMigrationJobs()
    expect((await read())?.state).toBe(BoxMigrationState.PENDING_ROLLBACK)
    await manager.submitRollbackJobs()
    expect((await read())?.runnerId).toBeNull()
    await manager.submitRollbackJobs()
    expect(await read()).toBeNull()
    expect(await pin()).toMatchObject({ runner_id: runner.id, intent: owner })
    expect((await pin()).intent.migration).toBeUndefined()
    expect((await boxes.findOneByOrFail({ id: box.id })).runnerId).toBe(runner.id)
    expect(exchange.request.mock.calls.slice(-2).map((call) => call[3].type)).toEqual([
      JobType.ROLLBACK_IMPORT_BOX,
      JobType.ROLLBACK_EXPORT_BOX,
    ])
  })

  it('releases an abandoned capture slot and discards a late reply without uploading', async () => {
    const { box } = await stoppedProxySource()
    runner.lastChecked = new Date()
    runner.capabilities = ['outbound-proxy-v1']
    await dataSource.getRepository(Runner).save(runner)
    const interrupted = jest.spyOn(receiver, 'finishProtectedExport').mockRejectedValueOnce(new Error('lost API'))
    try {
      exchange.request.mockResolvedValueOnce(null)
      await expect(service.create(organizationId, box.id, 'abandoned')).rejects.toThrow('lost API')
    } finally {
      interrupted.mockRestore()
    }
    const saved = await service.get(organizationId, 'abandoned')
    expect((await states.findOneByOrFail({ boxId: box.id })).activeJobId).toBe(saved.exportJobId)
    await checkpoints.update(saved.id, { createdAt: new Date(Date.now() - 120_000) })
    await receiver.reconcile()
    await receiver.finishProtectedExport(saved, { ...archive(saved) })
    expect((await service.get(organizationId, saved.id)).state).toBe('failed')
    expect((await states.findOneByOrFail({ boxId: box.id })).activeJobId).toBeNull()
    expect((await boxes.findOneByOrFail({ id: box.id })).pending).toBe(false)
    expect(await jobs.count()).toBe(0)
  })

  it('rejects an ambiguous snapshot without falling back to a direct import', async () => {
    const checkpoint = await readyCheckpoint()
    await dataSource.query(
      `UPDATE checkpoint SET environment = jsonb_set(environment, '{outboundProxy}', 'null'::jsonb) WHERE id = $1`,
      [checkpoint.id],
    )
    await expect(recovery.createBox(organization, checkpoint.id, 'ambiguous', undefined)).rejects.toMatchObject({
      status: 409,
    })
    expect(await jobs.countBy({ type: JobType.IMPORT_CHECKPOINT })).toBe(0)
    expect(await boxes.countBy({ name: 'ambiguous' })).toBe(0)
  })

  it('captures a stopped V2 allocation and restores its pinned route after rotation and source removal', async () => {
    const { box, owner, registry, attempt, id } = await stoppedProxySource()
    await expect(service.create(organizationId, box.id)).rejects.toMatchObject({ status: 409 })
    expect(await jobs.count()).toBe(0)
    expect(await checkpoints.count()).toBe(0)
    runner.lastChecked = new Date()
    runner.capabilities = ['outbound-proxy-v1']
    await dataSource.getRepository(Runner).save(runner)
    let keylessStatus: number | undefined
    exchange.request.mockImplementationOnce(async (_, boxId, operation, command) => {
      expect(operation).toBe('capture')
      const body = JSON.stringify(command)
      await expect(boots.verifyCapture(boxId, runner.id, runner.apiKey, body, 'other')).rejects.toMatchObject({
        status: 403,
      })
      const keyless = new ProxyBootStore(dataSource, new ProxyCredentialCipher(undefined), repository, boots.exchange)
      keylessStatus = await keyless.verifyCapture(boxId, runner.id, runner.apiKey, body, owner.nativeId).then(
        () => 200,
        (error) => error.status,
      )
      const grant = await boots.verifyCapture(boxId, runner.id, runner.apiKey, body, owner.nativeId)
      const stored = await service.get(organizationId, command.reference.checkpointId)
      return { box_id: boxId, ...grant, receipt: archive(stored) }
    })
    const saved = await service.create(organizationId, box.id)
    expect(keylessStatus).toBe(403)
    expect(saved.environment.outboundProxy).toEqual({ organizationId, registrationId: id, revision: 1, udp: 'blocked' })
    expect((await jobs.find()).map((job) => job.type)).toEqual([JobType.UPLOAD_CHECKPOINT])
    if (!saved.activeJobId) throw new Error('Missing checkpoint upload job')
    await finish(saved.activeJobId, archive(saved))
    await registry.update(organizationId, 'egress', { credential: null })
    await dataSource.query('DELETE FROM outbound_proxy_reference WHERE box_id = $1', [box.id])
    await boxes.delete(box.id)
    await expect(registry.retireRevision(organizationId, 'egress', 1)).rejects.toMatchObject({ status: 409 })
    const restore = () => recovery.createBox(organization, saved.id, 'new-target', undefined)
    const operations = ['prepare', 'start', 'receipt', 'release-gate', 'retire', 'managed-route', 'live-binding-v1']
    const probe = { runner_id: runner.id, version: 1, operations }
    exchange.request.mockResolvedValueOnce(probe)
    await expect(restore()).rejects.toMatchObject({ status: 409 })
    expect(await boxes.count()).toBe(0)
    exchange.request.mockResolvedValueOnce({ ...probe, operations: [...operations, 'disk-restore'] })
    const target = await restore()
    expect(target).not.toHaveProperty('outboundProxy')
    expect(target.outboundAllowNet).toEqual(['allowed.example'])
    const intent = await boots.pending(target.id)
    expect(intent?.key.attempt_id).not.toEqual(attempt)
    expect(intent?.key).toMatchObject({ registration_id: id, registration_revision: '1' })
    expect(intent?.restore).toMatchObject({ targetBoxId: target.id, archive: archive(saved) })
    expect(await jobs.count()).toBe(1)
    await expect(service.remove(organizationId, saved.id)).rejects.toMatchObject({ status: 409 })
  })

  const vm = process.env.BOXLITE_TEST_V2_PROXY_VM === '1' ? it : it.skip
  vm(
    'moves a real stopped V2 disk without changing its Box ID or proxy revision',
    async () => {
      const directory = mkdtempSync(join(tmpdir(), 'proxy-migration-'))
      const redis = new Redis({
        host: '127.0.0.1',
        port: Number(process.env.REDIS_PORT || 6379),
        maxRetriesPerRequest: 1,
      })
      const transport = new ProxyExchange(redis)
      const store = new ProxyBootStore(dataSource, keys, repository, transport)
      const routes = new ProxyRouteService(dataSource, keys, transport)
      const lifecycle = new ProxyBootService(store)
      const registry = new ProxyRegistryStore(dataSource, keys)
      try {
        await registry.create(organizationId, { name: 'edge', url: 'https://proxy.example.com', credential: null })
        const target = await migrationPeers()
        await withV2Runner(
          runner,
          store,
          routes,
          async (probe) => {
            await withV2Runner(
              target,
              store,
              routes,
              async () => {
                runner.draining = false
                runner.lastChecked = new Date()
                await dataSource.getRepository(Runner).save(runner)
                const box = Object.assign(new Box('us', 'moving'), {
                  organizationId,
                  runnerId: runner.id,
                  osUser: 'root',
                  state: BoxState.UNKNOWN,
                  pending: true,
                  image: 'alpine:3.21',
                  cpu: 1,
                  mem: 1,
                  disk: 2,
                  entrypoint: ['sleep'],
                  cmd: ['3600'],
                  outboundEnabled: true,
                  outboundAllowNet: ['allowed.example'],
                })
                const adapter = new RunnerAdapterV2(repository, {} as never, {} as never)
                Object.assign(adapter, { config: { get: () => false } })
                await adapter.init(runner)
                await repository.insert(box, undefined, (tx) => store.reserve(tx, box, runner, 'edge'))
                await lifecycle.dispatchIfReserved(box, runner, () => adapter.createParameters(box, box.image))
                expect(box.state).toBe(BoxState.STARTED)
                const digest = await probe(box.id, 'write')
                await boxes.update(box.id, { pending: true, desiredState: BoxDesiredState.STOPPED })
                await lifecycle.stopIfBound(box, runner)
                expect(box.state).toBe(BoxState.STOPPED)
                const { manager, pin, read, jobService } = await migrationFixture(box, target, store)
                const real = transport.request.bind(transport)
                let imports = 0,
                  discards = 0
                jest.spyOn(transport, 'request').mockImplementation(async (...args) => {
                  const result = await real(...args)
                  if (args[2] === 'migration' && result) {
                    const type = (args[3] as { type: JobType }).type
                    if (type === JobType.IMPORT_BOX) {
                      imports++
                      if (imports === 1)
                        await dataSource.getRepository(Runner).update(target.id, { unschedulable: true })
                      if (imports === 2) throw new Error('lost real import reply')
                    }
                    if (type === JobType.DISCARD_EXPORTED_BOX && ++discards === 1)
                      throw new Error('lost real discard reply')
                  }
                  return result
                })
                const initial = await pin()
                runner.draining = true
                target.lastChecked = new Date()
                await dataSource.getRepository(Runner).save([runner, target])
                await manager.submitMigrationJobs()
                expect((await read())?.state).toBe(BoxMigrationState.PENDING_IMPORT)
                await manager.submitMigrationJobs()
                expect((await read())?.state).toBe(BoxMigrationState.PENDING_ROLLBACK)
                await manager.submitRollbackJobs()
                await manager.submitRollbackJobs()
                expect(await read()).toBeNull()
                expect(await pin()).toEqual(initial)
                expect(readdirSync(directory)).toEqual([])
                await dataSource
                  .getRepository(Runner)
                  .update(target.id, { unschedulable: false, lastChecked: new Date() })
                expect(await repository.markParkedBoxesForExport([runner.id])).toBe(1)
                await manager.submitMigrationJobs()
                expect((await read())?.state).toBe(BoxMigrationState.PENDING_IMPORT)
                await registry.update(organizationId, 'edge', { credential: null })
                await manager.submitMigrationJobs()
                expect((await read())?.state).toBe(BoxMigrationState.PENDING_IMPORT)
                expect((await pin()).runner_id).toBe(runner.id)
                await manager.submitMigrationJobs()
                expect(imports).toBe(3)
                expect((await read())?.state).toBe(BoxMigrationState.PENDING_DISCARD_EXPORTED)
                expect(await pin()).toMatchObject({
                  runner_id: target.id,
                  registration_id: initial.registration_id,
                  revision: 1,
                })
                await manager.submitRollbackJobs()
                expect((await read())?.state).toBe(BoxMigrationState.PENDING_DISCARD_EXPORTED)
                await manager.submitRollbackJobs()
                expect(discards).toBe(2)
                expect((await read())?.state).toBe(BoxMigrationState.COMPLETED)
                expect(readdirSync(directory)).toEqual([])
                expect(jobService.createJob).not.toHaveBeenCalled()
                // Drain the new owner before the first start. No guest has run on
                // that disk yet, so only the verified import can identify it.
                runner.draining = false
                runner.lastChecked = new Date()
                target.draining = true
                await dataSource.getRepository(Runner).save([runner, target])
                runnerSelection.getRandomAvailableRunner.mockResolvedValue(runner)
                expect(await repository.markParkedBoxesForExport([target.id])).toBe(1)
                await manager.submitMigrationJobs()
                expect((await read())?.state).toBe(BoxMigrationState.PENDING_IMPORT)
                await manager.submitMigrationJobs()
                expect((await read())?.state).toBe(BoxMigrationState.PENDING_DISCARD_EXPORTED)
                await manager.submitRollbackJobs()
                expect((await read())?.state).toBe(BoxMigrationState.COMPLETED)
                expect(readdirSync(directory)).toEqual([])
                const moved = await boxes.findOneByOrFail({ id: box.id })
                expect(moved.runnerId).toBe(runner.id)
                await boxes.update(box.id, { pending: true, desiredState: BoxDesiredState.STARTED })
                await lifecycle.restartIfBound(moved, runner)
                expect(moved.state).toBe(BoxState.STARTED)
                expect(await probe(moved.id, 'read')).toBe(digest)
                const next = await pin()
                expect(next.runtime_epoch).not.toBe(initial.runtime_epoch)
                const installed = await new ProxyRouteClient(runner, box.id, transport).send(
                  { operation: 'inspect' },
                  next.runtime_epoch,
                )
                expect(installed.installed?.binding?.registration_id).toBe(initial.registration_id)
                expect(installed.installed?.binding?.registration_revision).toBe('1')
                expect(installed.installed?.snapshot.policy.allow_net).toEqual(['allowed.example'])
                await boxes.update(box.id, { pending: true, desiredState: BoxDesiredState.DESTROYED })
                await lifecycle.stopIfBound(moved, runner)
              },
              directory,
            )
          },
          directory,
        )
      } finally {
        redis.disconnect()
        rmSync(directory, { recursive: true, force: true })
      }
    },
    220000,
  )

  vm(
    'restores a real V2 guest from a protected disk after source removal',
    async () => {
      const redis = new Redis({
        host: '127.0.0.1',
        port: Number(process.env.REDIS_PORT || 6379),
        maxRetriesPerRequest: 1,
      })
      const transport = new ProxyExchange(redis)
      exchange.request.mockImplementation(transport.request.bind(transport))
      const store = new ProxyBootStore(dataSource, keys, repository, transport)
      const routes = new ProxyRouteService(dataSource, keys, transport)
      const registry = new ProxyRegistryStore(dataSource, keys)
      const lifecycle = new ProxyBootService(store)
      try {
        await registry.create(organizationId, { name: 'edge', url: 'https://proxy.example.com', credential: null })
        await withV2Runner(runner, store, routes, async () => {
          runner.capabilities = ['outbound-proxy-v1']
          runner.lastChecked = new Date()
          await dataSource.getRepository(Runner).save(runner)
          const box = Object.assign(new Box('us', 'protected-source'), {
            organizationId,
            runnerId: runner.id,
            osUser: 'root',
            state: BoxState.UNKNOWN,
            pending: true,
            image: 'alpine:3.21',
            cpu: 1,
            mem: 1,
            disk: 2,
            entrypoint: ['sleep'],
            cmd: ['3600'],
            outboundEnabled: true,
            outboundAllowNet: ['allowed.example'],
          })
          const adapter = new RunnerAdapterV2(repository, {} as never, {} as never)
          Object.assign(adapter, { config: { get: () => false } })
          await adapter.init(runner)
          await repository.insert(box, undefined, (tx) => store.reserve(tx, box, runner, 'edge'))
          await lifecycle.dispatchIfReserved(box, runner, () => adapter.createParameters(box, box.image))
          expect(box.state).toBe(BoxState.STARTED)
          const inspect = async (target: Box) => {
            const [pin] = await dataSource.query(
              "SELECT runtime_epoch FROM outbound_proxy_reference WHERE box_id = $1 AND kind = 'committed'",
              [target.id],
            )
            return new ProxyRouteClient(runner, target.id, transport).send({ operation: 'inspect' }, pin.runtime_epoch)
          }
          const initial = await inspect(box)
          await boxes.update(box.id, { pending: true, desiredState: BoxDesiredState.STOPPED })
          await lifecycle.stopIfBound(box, runner)
          const snapshot = await service.create(organizationId, box.id)
          expect(snapshot.archive?.pinnedImage).toContain('@sha256:')
          if (!snapshot.activeJobId) throw new Error('Missing checkpoint upload job')
          await finish(snapshot.activeJobId, snapshot.archive)
          await boxes.update(box.id, { pending: true, desiredState: BoxDesiredState.STARTED })
          await lifecycle.restartIfBound(box, runner)
          expect(box.state).toBe(BoxState.STARTED)
          await registry.update(organizationId, 'edge', { credential: null })
          await boxes.update(box.id, { pending: true, desiredState: BoxDesiredState.DESTROYED })
          await lifecycle.stopIfBound(box, runner)
          expect(box.state).toBe(BoxState.DESTROYED)
          await expect(registry.retireRevision(organizationId, 'edge', 1)).rejects.toMatchObject({ status: 409 })
          const restored = await recovery.createBox(organization, snapshot.id, 'restored-box', undefined)
          const configure = jest.fn()
          const request = transport.request.bind(transport)
          const dropped = jest.spyOn(transport, 'request').mockImplementationOnce(async (...args) => {
            await request(...args)
            throw new Error('lost prepare reply')
          })
          await lifecycle.dispatchIfReserved(restored, runner, configure)
          expect(dropped.mock.calls[0][2]).toBe('prepare')
          expect(dropped.mock.calls[1]).toEqual(dropped.mock.calls[0])
          dropped.mockRestore()
          expect(configure).not.toHaveBeenCalled()
          expect(restored.state).toBe(BoxState.STARTED)
          const current = await inspect(restored)
          expect(current.epoch).not.toBe(initial.epoch)
          expect(current.installed?.snapshot.policy).toEqual(initial.installed?.snapshot.policy)
          expect(current.installed?.binding?.registration_revision).toBe('1')
          expect(current.installed?.binding?.registration_id).toBe(initial.installed?.binding?.registration_id)
          await service.remove(organizationId, snapshot.id)
          await expect(registry.retireRevision(organizationId, 'edge', 1)).rejects.toMatchObject({ status: 409 })
          await boxes.update(restored.id, { pending: true, desiredState: BoxDesiredState.DESTROYED })
          await lifecycle.stopIfBound(restored, runner)
          await registry.retireRevision(organizationId, 'edge', 1)
        })
      } finally {
        redis.disconnect()
      }
    },
    160_000,
  )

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
