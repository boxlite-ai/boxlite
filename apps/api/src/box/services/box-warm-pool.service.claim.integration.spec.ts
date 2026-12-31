import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID } from 'node:crypto'
import { EventEmitter2, EventEmitterModule } from '@nestjs/event-emitter'
import { Test } from '@nestjs/testing'
import { BoxEvents } from '../constants/box-events.constants'
import { DataSource, Repository } from 'typeorm'
import { Context } from '../../common/context/context'
import { Organization } from '../../organization/entities/organization.entity'
import { CreateBoxDto } from '../dto/create-box.dto'
import { BoxCreationLimitExceededError } from '../errors/box-creation-limit.error'
import * as networkPolicy from '../runner-adapter/network-policy'
import { AddBoxExtendedOutbound1797426000000 } from '../../migrations/pre-deploy/1797426000000-add-box-extended-outbound-migration'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { Job } from '../entities/job.entity'
import { JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { JobService } from './job.service'
import { JobStateHandlerService } from './job-state-handler.service'
import { Box } from '../entities/box.entity'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { Runner } from '../entities/runner.entity'
import { WarmPool } from '../entities/warm-pool.entity'
import { BoxClass } from '../enums/box-class.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { RunnerState } from '../enums/runner-state.enum'
import { BoxRepository } from '../repositories/box.repository'
import { BoxConflictError } from '../errors/box-conflict.error'
import { BoxService } from './box.service'
import { BoxWarmPoolService } from './box-warm-pool.service'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schemaName = `warm_pool_claim_${process.pid}_${randomUUID().replaceAll('-', '')}`

const IMAGE = 'ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0'
const REGION = 'region-1'

/**
 * The pool tuple apart from `gpu` and the region, so a test can build two pool
 * rows that differ in nothing but `gpu` and see which boxes each one may claim.
 */
const SHARED_SPEC = {
  image: IMAGE,
  class: BoxClass.SMALL,
  cpu: 2,
  mem: 4,
  disk: 10,
  osUser: 'boxlite',
  env: {},
}

describeIfDatabase.each([2, 0.5])('BoxWarmPoolService.fetchWarmPoolBox (Postgres, %s CPU)', (cpu) => {
  const spec = { ...SHARED_SPEC, cpu }
  let dataSource: DataSource
  let boxes: Repository<Box>
  let warmPools: Repository<WarmPool>
  let repository: BoxRepository
  let runners: Repository<Runner>
  let service: BoxWarmPoolService
  let ownsSchema = false
  let runnerId: string

  beforeAll(async () => {
    dataSource = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema: schemaName,
      entities: [Box, BoxLastActivity, Runner, WarmPool, Job],
      namingStrategy: new CustomNamingStrategy(),
      entitySkipConstructor: true,
      synchronize: false,
      extra: { options: `-c search_path=${schemaName},public` },
    }).initialize()

    await dataSource.query(`CREATE SCHEMA "${schemaName}"`)
    ownsSchema = true
    await dataSource.synchronize()
    await dataSource.query('CREATE TABLE secret_credential (box_id varchar PRIMARY KEY)')
    await dataSource.query('CREATE TABLE tunnel (box_id varchar, revoked_at timestamptz)')
    await dataSource.transaction(async (manager) => {
      const migration = new AddBoxExtendedOutbound1797426000000()
      await manager.query('ALTER TABLE "box" DROP COLUMN "outboundDenyNet"')
      const runner = manager.queryRunner
      if (!runner) throw new Error('Missing transaction runner')
      await migration.up(runner)
      await migration.down(runner)
      await migration.up(runner)
    })

    boxes = dataSource.getRepository(Box)
    warmPools = dataSource.getRepository(WarmPool)
    runners = dataSource.getRepository(Runner)

    repository = new BoxRepository(
      dataSource,
      { emit: jest.fn() } as never,
      {
        invalidate: jest.fn(),
        invalidateAndWait: jest.fn().mockResolvedValue(undefined),
        invalidateOrgId: jest.fn(),
        invalidateAuthToken: jest.fn(),
      } as never,
    )
    service = new BoxWarmPoolService(
      warmPools,
      repository,
      runners,
      { lock: jest.fn().mockResolvedValue(true), unlock: jest.fn() } as never,
      {
        getOrThrow: jest.fn((key: string) => (key === 'warmPool.candidateLimit' ? 10 : 0)),
      } as never,
      { emit: jest.fn(), emitAsync: jest.fn() } as never,
      { set: jest.fn(), exists: jest.fn() } as never,
    )
  })

  afterAll(async () => {
    if (!dataSource?.isInitialized) {
      return
    }
    try {
      if (ownsSchema) {
        await dataSource.query(`DROP SCHEMA IF EXISTS "${schemaName}" CASCADE`)
      }
    } finally {
      await dataSource.destroy()
    }
  })

  beforeEach(async () => {
    await dataSource.query(`DELETE FROM "${schemaName}"."box"`)
    await dataSource.query(`DELETE FROM "${schemaName}"."warm_pool"`)
    await dataSource.query(`DELETE FROM "${schemaName}"."runner"`)

    const runner = new Runner({ region: REGION, name: 'runner-1', apiKey: 'k', apiVersion: '1' })
    runner.state = RunnerState.READY
    runner.unschedulable = false
    runner.availabilityScore = 100
    runnerId = (await runners.save(runner)).id
  })

  async function insertPool(gpu: number): Promise<void> {
    await warmPools.save(warmPools.create({ ...spec, target: REGION, gpu, gpuType: '', pool: 1 }))
  }

  async function insertWarmBox(gpu: number): Promise<string> {
    const box = new Box(REGION, `warm-gpu-${gpu}`)
    Object.assign(box, {
      ...spec,
      gpu,
      runnerId,
      organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
    })
    return (await boxes.save(box)).id
  }

  it.each([JobType.CREATE_BOX, JobType.START_BOX])(
    'settles %s once and rejects a conflicting reply after a new claim',
    async (type) => {
      const id = await insertWarmBox(0)
      const jobs = dataSource.getRepository(Job)
      const handler = new JobStateHandlerService(
        repository,
        { unlock: jest.fn().mockResolvedValue(true) } as never,
        {} as never,
        {} as never,
        {} as never,
      )
      const callbacks = new JobService(jobs, {} as never, {} as never, handler)
      const payload = JSON.stringify({ outbound: { mode: 'enabled', allow_net: [], deny_net: ['example.com'] } })
      const state = type === JobType.CREATE_BOX ? BoxState.CREATING : BoxState.STARTING
      await boxes.update(id, { organizationId: randomUUID(), pending: true, state, outboundDenyNet: ['example.com'] })
      const makeJob = () =>
        new Job({
          type,
          status: JobStatus.IN_PROGRESS,
          payload,
          resourceType: ResourceType.BOX,
          resourceId: id,
          runnerId,
        })
      const job = makeJob()
      await jobs.insert(job)
      const done = (v: string) =>
        callbacks.updateRunnerJobStatus(
          job.id,
          runnerId,
          JobStatus.COMPLETED,
          undefined,
          JSON.stringify({ daemonVersion: v }),
        )
      // Reject the Box write after the job save. Both joined requests must see the rollback.
      await dataSource.query(`ALTER TABLE "box" ADD CONSTRAINT reject_start CHECK (state <> 'started')`)
      try {
        const replies = await Promise.allSettled([done('first'), done('first')])
        expect((await jobs.findOneByOrFail({ id: job.id })).status).toBe(JobStatus.IN_PROGRESS)
        expect(await boxes.findOneByOrFail({ id })).toMatchObject({ state, pending: true })
        expect(replies).toMatchObject([
          { status: 'rejected', reason: { constraint: 'reject_start' } },
          { status: 'rejected', reason: { constraint: 'reject_start' } },
        ])
      } finally {
        await dataSource.query('ALTER TABLE "box" DROP CONSTRAINT reject_start')
      }
      await done('first')
      expect(await boxes.findOneByOrFail({ id })).toMatchObject({
        state: BoxState.STARTED,
        pending: false,
        daemonVersion: 'first',
      })
      await boxes.update(id, { state, pending: true })
      const next = makeJob()
      await jobs.insert(next)
      await done('first')
      await expect(done('different')).rejects.toThrow()
      expect(await boxes.findOneByOrFail({ id })).toMatchObject({ state, pending: true })
      expect((await jobs.findOneByOrFail({ id: next.id })).status).toBe(JobStatus.IN_PROGRESS)
      expect((await jobs.findOneByOrFail({ id: job.id })).getResultMetadata()).toEqual({ daemonVersion: 'first' })
    },
  )

  it('cannot apply a delayed startup timeout or unlock a successor on the same Runner', async () => {
    const id = await insertWarmBox(0)
    const jobs = dataSource.getRepository(Job)
    const unlock = jest.fn().mockResolvedValue(true)
    const handler = new JobStateHandlerService(
      repository,
      { unlock } as never,
      {} as never,
      { reasonFor: async (_box: Box, reason: string) => reason } as never,
      {} as never,
    )
    const input = {
      type: JobType.START_BOX,
      resourceType: ResourceType.BOX,
      resourceId: id,
      runnerId,
      payload: JSON.stringify({ outbound: { mode: 'enabled', allow_net: [], deny_net: ['example.com'] } }),
    }
    const old = new Job({ ...input, status: JobStatus.FAILED, errorMessage: 'timeout', completedAt: new Date() })
    await jobs.insert(old)
    await boxes.update(id, {
      organizationId: randomUUID(),
      pending: true,
      state: BoxState.STARTING,
      outboundDenyNet: ['example.com'],
    })
    await jobs.insert(new Job({ ...input, status: JobStatus.IN_PROGRESS }))
    await handler.handleJobCompletion(await jobs.findOneByOrFail({ id: old.id }))
    expect(await boxes.findOneByOrFail({ id })).toMatchObject({ state: BoxState.STARTING, pending: true })
    expect(unlock).not.toHaveBeenCalled()
  })

  function fetchFor(gpu: number, networkRateLimit?: { txKbps: number; txBurstBytes: number; txPps?: number }) {
    return service.fetchWarmPoolBox({
      ...spec,
      networkRateLimit,
      target: REGION,
      gpu,
      organizationId: 'org-1',
      state: BoxState.STARTED,
    })
  }

  it('requires matching warm bandwidth, burst, phase and a capable Runner', async () => {
    await insertPool(0)
    const id = await insertWarmBox(0)
    const effective = { txKbps: 20_000, txBurstBytes: 5_242_880 }
    await boxes.update(id, { networkRateLimit: { requested: {}, effective } })
    expect(await fetchFor(0, effective)).toBeNull()
    await runners.update(runnerId, { apiVersion: '2', capabilities: ['network-rate-limit'] })
    expect(await fetchFor(0)).toBeNull()
    expect(await fetchFor(0, { ...effective, txKbps: 10_000 })).toBeNull()
    expect(await fetchFor(0, { ...effective, txBurstBytes: 1 })).toBeNull()
    expect(await fetchFor(0, { ...effective, txPps: 15_000 })).toBeNull()
    expect((await fetchFor(0, effective))?.id).toBe(id)
  })
  it('excludes draining stock from claims, and restores eligibility on cancellation', async () => {
    await insertPool(0)
    const id = await insertWarmBox(0)
    await runners.update(runnerId, { draining: true })
    expect(await fetchFor(0)).toBeNull()
    await runners.update(runnerId, { draining: false })
    expect((await fetchFor(0))?.id).toBe(id)
  })

  it('claims ordinary running stock without requiring an outbound marker', async () => {
    await insertPool(0)
    const id = await insertWarmBox(0)
    const selected = await fetchFor(0)
    if (!selected) throw new Error('Expected ordinary warm stock')
    expect((await boxes.findOneByOrFail({ id })).outboundDenyNet).toBeNull()
    const tenant = randomUUID()
    await repository.update(id, {
      entity: selected,
      whereOrganizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
      whereLifecycle: { state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED, pending: false },
      updateData: { organizationId: tenant },
    })
    expect(await boxes.findOneByOrFail({ id })).toMatchObject({
      organizationId: tenant,
      state: BoxState.STARTED,
      outboundDenyNet: null,
    })
  })

  it('refuses a claim when drain starts after selection', async () => {
    await insertPool(0)
    const id = await insertWarmBox(0)
    const selected = await fetchFor(0)
    if (!selected) throw new Error('Expected warm stock before drain')
    await runners.update(runnerId, { draining: true })
    const repo: BoxRepository = (service as any).boxRepository
    await expect(
      repo.update(id, {
        entity: selected,
        whereOrganizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
        whereLifecycle: { state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED, pending: false },
        updateData: { organizationId: randomUUID() },
      }),
    ).rejects.toThrow(BoxConflictError)
    expect((await boxes.findOneByOrFail({ id })).organizationId).toBe(BOX_WARM_POOL_UNASSIGNED_ORGANIZATION)
  })

  it('rejects a top-up insertion if the selected Runner started draining', async () => {
    const box = new Box(REGION, 'late-stock')
    Object.assign(box, spec, { runnerId, gpu: 0, organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION, pending: true })
    await runners.update(runnerId, { draining: true })
    const repo: BoxRepository = (service as any).boxRepository
    await expect(repo.insert(box)).rejects.toThrow(BoxConflictError)
    expect(await boxes.count()).toBe(0)
    await runners.update(runnerId, { draining: false })
    await repo.insert(box)
    expect((await boxes.findOneByOrFail({ id: box.id })).runnerId).toBe(runnerId)
  })

  it('rejects a pending pool deletion when drain has been cancelled', async () => {
    const id = await insertWarmBox(0)
    await runners.update(runnerId, { draining: true })
    const selected = await boxes.findOneByOrFail({ id })
    await runners.update(runnerId, { draining: false })
    const repo: BoxRepository = (service as any).boxRepository
    await expect(repo.requestDestroy(selected, runnerId)).rejects.toThrow(BoxConflictError)
    expect((await boxes.findOneByOrFail({ id })).pending).toBe(false)
  })

  it('keeps the tenant Box when a claim wins against pending pool cleanup', async () => {
    const id = await insertWarmBox(0)
    const selected = await boxes.findOneByOrFail({ id })
    const tenant = randomUUID()
    await boxes.update(id, { organizationId: tenant })
    await runners.update(runnerId, { draining: true })
    const repo: BoxRepository = (service as any).boxRepository
    await expect(repo.requestDestroy(selected, runnerId)).rejects.toThrow(BoxConflictError)
    expect(await boxes.findOneByOrFail({ id })).toMatchObject({
      organizationId: tenant,
      desiredState: BoxDesiredState.STARTED,
    })
  })

  it('cleans idle stock and retries creating stock without touching tenants or reviving a deletion', async () => {
    await insertPool(0)
    const id = await insertWarmBox(0)
    const tenantId = await insertWarmBox(1)
    await boxes.update(tenantId, { organizationId: randomUUID() })
    await boxes.update(id, { pending: true, state: BoxState.CREATING })
    await runners.update(runnerId, { draining: true })
    const repo: BoxRepository = (service as any).boxRepository
    const destroy = jest.fn(async (key: string, org: string, _ctx: unknown, _lookup: string, source: string) =>
      repo.requestDestroy(await boxes.findOneByOrFail({ id: key, organizationId: org }), source),
    )
    const lifecycle = Object.assign(Object.create(BoxService.prototype), {
      runnerRepository: runners,
      boxRepository: repo,
      destroy,
      logger: { error: jest.fn() },
    })
    await lifecycle.handleUnschedulableRunners()
    expect(destroy).not.toHaveBeenCalled()
    await boxes.update(id, { pending: false, state: BoxState.STARTED })
    await lifecycle.handleUnschedulableRunners()
    expect(destroy.mock.calls.map(([key, org]) => [key, org])).toEqual([[id, BOX_WARM_POOL_UNASSIGNED_ORGANIZATION]])
    const created = await insertWarmBox(2)
    const moduleRef = await Test.createTestingModule({
      imports: [EventEmitterModule.forRoot()],
      providers: [{ provide: BoxService, useValue: lifecycle }],
    }).compile()
    const lookup = jest.spyOn(runners, 'existsBy')
    try {
      await moduleRef.init()
      const events = moduleRef.get(EventEmitter2)
      await events.emitAsync(BoxEvents.STATE_UPDATED, { box: await boxes.findOneByOrFail({ id: created }) })
      expect(lookup).not.toHaveBeenCalled()
      expect(destroy).toHaveBeenCalledTimes(1)
    } finally {
      lookup.mockRestore()
      await moduleRef.close()
    }
    await lifecycle.handleUnschedulableRunners()
    expect((await boxes.findOneByOrFail({ id: created })).desiredState).toBe(BoxDesiredState.DESTROYED)
    const idle = await insertWarmBox(3)
    await lifecycle.reclaimDrainingPool(runnerId)
    expect((await boxes.findOneByOrFail({ id: idle })).desiredState).toBe(BoxDesiredState.DESTROYED)
    expect(destroy).toHaveBeenCalledTimes(3)
    expect(await boxes.findOneByOrFail({ id })).toMatchObject({
      desiredState: BoxDesiredState.DESTROYED,
      pending: true,
    })
    await runners.update(runnerId, { draining: false })
    expect(await fetchFor(0)).toBeNull()
    expect((await boxes.findOneByOrFail({ id: tenantId })).desiredState).toBe(BoxDesiredState.STARTED)
  })

  it('fills only a matching regional deficit, counting in-flight stock on another Runner', async () => {
    await insertPool(0)
    await insertWarmBox(0)
    await runners.update(runnerId, { draining: true })
    const other = await runners.save(new Runner({ region: REGION, name: 'other', apiKey: 'k2', apiVersion: '2' }))
    const box = new Box(REGION, 'replacement')
    Object.assign(box, spec, {
      gpu: 1,
      runnerId: other.id,
      organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
      state: BoxState.CREATING,
      desiredState: BoxDesiredState.STARTED,
      pending: true,
    })
    await boxes.save(box)
    const emit = (service as any).eventEmitter.emitAsync
    emit.mockClear()
    await service.warmPoolCheck()
    expect(emit).toHaveBeenCalledTimes(1)
    await boxes.update(box.id, { gpu: 0 })
    await service.warmPoolCheck()
    expect(emit).toHaveBeenCalledTimes(1)
    await boxes.update(box.id, { region: 'different-region' })
    await service.warmPoolCheck()
    expect(emit).toHaveBeenCalledTimes(2)
  })

  /**
   * Two pool rows may differ in nothing but `gpu` — the index over the tuple is
   * not unique — so a GPU pool and a CPU pool can exist for the same image and
   * class. The pool row is then chosen with `gpu`, but the box that serves the
   * request has to be chosen with it too, or the request is answered by a box
   * from the other pool.
   */
  it('does not hand a GPU warm box to a request that asked for none', async () => {
    await insertPool(0)
    await insertPool(1)
    await insertWarmBox(1)

    await expect(fetchFor(0)).resolves.toBeNull()
  })

  it('does not hand out a pool box that cleanup has already tombstoned', async () => {
    // Unschedulable-runner cleanup tombstones a pool Box in place —
    // pending=true, desiredState=destroyed — and its destroy finishes
    // asynchronously; the pick must skip such a row or the claim resurrects a
    // box that is being torn down.
    await insertPool(0)
    const boxId = await insertWarmBox(0)
    await boxes.update(boxId, {
      pending: true,
      desiredState: BoxDesiredState.DESTROYED,
      name: `DESTROYED_warm-gpu-0_${Date.now()}`,
    })

    await expect(fetchFor(0)).resolves.toBeNull()
  })

  it('leaves a warm Box available when the requesting organization has no quota', async () => {
    await insertPool(0)
    const id = await insertWarmBox(0)
    await runners.update(runnerId, { apiVersion: '2', capabilities: ['extended-outbound'] })
    const runner = await runners.findOneByOrFail({ id: runnerId })
    const owner = { id: randomUUID() } as Organization
    const request = { name: 'tenant', outboundDenyNet: ['example.org:443'] } as CreateBoxDto
    const claims = Object.create(BoxService.prototype) as BoxService
    Object.assign(claims, {
      boxRepository: repository,
      warmPoolService: service,
      boxLookupCacheInvalidationService: { invalidateOrgId: jest.fn() },
      eventEmitter: { emit: jest.fn() },
      toBoxDto: (box: Box) => box,
    })
    const claim = async (maxCreatedBoxes: number) => {
      const candidate = await boxes.findOneByOrFail({ id })
      return claims['assignWarmPoolBox'](candidate, request, owner, Context.user(), { maxCreatedBoxes }, runner)
    }
    const put = jest.spyOn(networkPolicy, 'setRunnerOutbound').mockImplementation(async () => {
      const row = await boxes.findOneByOrFail({ id })
      expect(row).toMatchObject({ organizationId: owner.id, creationAdmission: 'pending', inboundEnabled: false })
      await expect(fetchFor(0)).resolves.toBeNull()
    })
    try {
      await expect(claim(0)).rejects.toBeInstanceOf(BoxCreationLimitExceededError)
      expect(put).not.toHaveBeenCalled()
      await expect(fetchFor(0)).resolves.toMatchObject({ id, pending: false })
      await expect(claim(1)).resolves.toMatchObject({ id, organizationId: owner.id })
      expect(put).toHaveBeenCalledTimes(1)
    } finally {
      put.mockRestore()
    }
  })

  it('allows only one tenant to take pending ownership and fences later claims', async () => {
    const id = await insertWarmBox(0)
    const whereLifecycle = { state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED, pending: false, runnerId }
    const claim = () =>
      repository.update(id, {
        whereOrganizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
        whereLifecycle,
        updateData: {
          organizationId: randomUUID(),
          creationAdmission: BoxCreationAdmission.PENDING,
          creationAdmissionUpdatedAt: new Date(),
        },
      })
    await dataSource.query('INSERT INTO tunnel VALUES ($1, NULL)', [id])
    await expect(claim()).rejects.toThrow()
    await dataSource.query('UPDATE tunnel SET revoked_at = now() WHERE box_id = $1', [id])
    const results = await Promise.allSettled([claim(), claim()])
    expect(results.filter((result) => result.status === 'fulfilled')).toHaveLength(1)
    const pending = await boxes.findOneByOrFail({ id })
    expect(pending.creationAdmission).toBe(BoxCreationAdmission.PENDING)
    await expect(
      repository.updateWhere(id, {
        whereCondition: { creationAdmission: BoxCreationAdmission.PENDING, creationAdmissionUpdatedAt: new Date(0) },
        updateData: { creationAdmission: BoxCreationAdmission.ADMITTED },
      }),
    ).rejects.toThrow()
    expect((await boxes.findOneByOrFail({ id })).creationAdmission).toBe(BoxCreationAdmission.PENDING)
  })

  it('hands over the box whose gpu count the request asked for', async () => {
    await insertPool(0)
    await insertPool(1)
    const cpuBoxId = await insertWarmBox(0)
    await insertWarmBox(1)

    const claimed = await fetchFor(0)

    expect(claimed?.id).toBe(cpuBoxId)
  })
})
