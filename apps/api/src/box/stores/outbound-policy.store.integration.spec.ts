import { createHash, randomUUID } from 'node:crypto'
import { readFileSync } from 'node:fs'
import { DataSource } from 'typeorm'
import { createServer, IncomingHttpHeaders, Server, ServerResponse } from 'node:http'
import { AddressInfo } from 'node:net'
import { resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { Test } from '@nestjs/testing'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import Redis from 'ioredis'
import { Box } from '../entities/box.entity'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { BoxMigration } from '../entities/box-migration.entity'
import { Job } from '../entities/job.entity'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxMigrationState } from '../enums/box-migration-state.enum'
import { JobStatus } from '../enums/job-status.enum'
import { JobType } from '../enums/job-type.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { AddOutboundControl1794888000000 } from '../../migrations/pre-deploy/1794888000000-add-outbound-control-migration'
import { AddCompleteOutboundControl1795096800000 } from '../../migrations/pre-deploy/1795096800000-add-complete-outbound-control-migration'
import { AddPendingCompleteV0CreateIndex1795096801000 } from '../../migrations/pre-deploy/1795096801000-add-pending-complete-v0-create-index-migration'
import { AddCompleteOutboundEnrollmentAndClaims1795096803000 } from '../../migrations/pre-deploy/1795096803000-add-complete-outbound-enrollment-and-claims-migration'
import {
  bindImportedOutboundOwner,
  OutboundCommitUnknown,
  OutboundPolicyStore,
  outboundRecord,
  persistedCompleteOutbound,
  persistedOutbound,
} from './outbound-policy.store'
import { PostgresCommitProxy } from './tests/postgres-commit-proxy'
import { Runner } from '../entities/runner.entity'
import { CompleteOutboundSnapshot, RunnerOutboundControl, OutboundSnapshot } from '../runner-adapter/outbound-control'
import { OutboundPolicyCoordinator } from '../services/outbound-policy.coordinator'
import { CompleteOutboundCoordinator } from '../services/complete-outbound.coordinator'
import { BoxRepository } from '../repositories/box.repository'
import { BoxLookupCacheInvalidationService } from '../services/box-lookup-cache-invalidation.service'
import { BoxMigrationJobReceiver } from '../services/box-migration-job-receiver.service'
import { BoxService } from '../services/box.service'
import { RunnerService } from '../services/runner.service'
import { OutboundPolicy } from '../runner-adapter/network-policy'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { OrganizationResourceActionGuard } from '../../organization/guards/organization-resource-action.guard'
import { BoxliteBoxController } from '../../boxlite-rest/boxlite-box.controller'
import { BoxRequestReplayService } from '../../boxlite-rest/box-request-replay.service'
import { RequestReplayInterceptor } from '../../boxlite-rest/request-replay.interceptor'
import { AllExceptionsFilter } from '../../filters/all-exceptions.filter'
import { boxLookupCacheKeyById } from '../utils/box-lookup-cache.util'
import { BoxStartAction } from '../managers/box-actions/box-start.action'
import { BoxManager } from '../managers/box.manager'
import { RunnerAdapterV0 } from '../runner-adapter/runnerAdapter.v0'
import { RunnerState } from '../enums/runner-state.enum'
import { Context } from '../../common/context/context'
import { hasNoEffect } from '../../common/replay-no-effect'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schema = `outbound_${process.pid}_${randomUUID().replaceAll('-', '')}`
const org = '00000000-0000-4000-8000-0000000000aa'
const runnerId = '00000000-0000-4000-8000-0000000000bb'
const runnerLeaseId = '00000000-0000-4000-8000-0000000000cc'
const candidate = { revision: 'candidate-b', policy: { mode: 'disabled' as const, allow_net: [] } }
const reserved = { version: 1 as const, revision: 'initial', pending: { expected: 'initial', candidate, runnerId } }
const outboundContract = JSON.parse(
  readFileSync(resolve(__dirname, '../../../../../tests/fixtures/outbound/contract-v1.json'), 'utf8'),
) as { policy_cases: { id: string; policy: { mode: string; allow_net?: string[] } }[] }

const complete: CompleteOutboundSnapshot = {
  revision: 'complete-b',
  admission: 'extended_ipv4',
  policy: { mode: 'enabled', allow_net: [], deny_net: [] },
}

const completeIntent = {
  attemptId: 'attempt-1',
  runnerId,
  runnerLeaseId,
  generation: 1,
  candidate: { snapshot: complete, deny_present: true },
}

describeIfDatabase('durable outbound policy store (real PostgreSQL)', () => {
  let primary: DataSource
  let transport: DataSource
  let proxy: PostgresCommitProxy
  let store: OutboundPolicyStore
  let box: Box
  let ownsSchema = false
  let http: Server
  let live: OutboundSnapshot
  let readCompleteRuntime: (response: ServerResponse) => Promise<void>
  let completeCreatePeer: (
    path: string,
    body: any,
    response: ServerResponse,
    headers: IncomingHttpHeaders,
  ) => Promise<void>
  let runner: Runner
  let writes: { expected: string; candidate: OutboundSnapshot }[]
  let beforeCompare: () => void
  let beforeStatus: () => Promise<void>
  let onApply: (next: OutboundSnapshot) => Promise<void>
  let acknowledge: (next: OutboundSnapshot, response: ServerResponse) => void
  let rejectReplacement: boolean
  let runtimePhase: 'confirmed' | 'pending' | 'uncertain'
  let runtimeBoot: string | undefined
  let advertiseRecoveryWithoutBoot: boolean
  let recoveryDispatches: string[]
  let coordinator: OutboundPolicyCoordinator
  let control: (box: Box) => Promise<RunnerOutboundControl>

  function readBox(): Promise<Box> {
    return primary
      .getRepository(Box)
      .createQueryBuilder('box')
      .addSelect('box.outboundControl')
      .where('box.id = :id', { id: box.id })
      .getOneOrFail()
  }

  function readCloudStatus() {
    const service: BoxService = Object.assign(Object.create(BoxService.prototype), {
      boxRepository: new BoxRepository(transport, { emit: jest.fn() } as never, {} as never),
      runnerService: { findOne: async () => runner },
      findOneByIdOrName: async () => box,
    })
    return service.getOutboundStatus(box.id, org)
  }

  beforeAll(async () => {
    if (!['127.0.0.1', 'localhost', '::1'].includes(process.env.DB_HOST))
      throw new Error('Requires loopback PostgreSQL')
    const options = {
      type: 'postgres' as const,
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema,
      entities: [Box, BoxLastActivity, BoxMigration, BoxCheckpointState, Runner, Job],
      synchronize: false,
      entitySkipConstructor: true,
      ssl: false as const,
      extra: { options: `-c search_path=${schema},public`, connectionTimeoutMillis: 3000, query_timeout: 10000 },
    }
    primary = await new DataSource(options).initialize()
    await primary.query(`CREATE SCHEMA "${schema}"`)
    ownsSchema = true
    await primary.synchronize()
    const migration = primary.createQueryRunner()
    try {
      await migration.query('ALTER TABLE "job" DROP "completeOutboundReconciling"')
      await new AddCompleteOutboundEnrollmentAndClaims1795096803000().up(migration)
    } finally {
      await migration.release()
    }
    proxy = new PostgresCommitProxy(options.host, options.port)
    const port = await proxy.start()
    transport = await new DataSource({
      ...options,
      host: '127.0.0.1',
      port,
      extra: { ...options.extra, application_name: schema },
    }).initialize()
    store = new OutboundPolicyStore(transport)
  }, 20000)

  afterAll(async () => {
    if (transport?.isInitialized) await transport.destroy()
    if (proxy) await proxy.stop()
    if (primary?.isInitialized) {
      if (ownsSchema) await primary.query(`DROP SCHEMA "${schema}" CASCADE`)
      await primary.destroy()
    }
  })

  beforeEach(async () => {
    await primary.query('DELETE FROM complete_outbound_runner_enrollment WHERE runner_id = $1', [runnerId])
    proxy.rejectConnections = false
    proxy.rejectAfterCut = false
    box = Object.assign(new Box('local', randomUUID()), {
      organizationId: org,
      osUser: 'boxlite',
      labels: {},
      runnerId,
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      pending: false,
    })
    await primary.getRepository(Box).insert(box)
    live = { revision: 'initial', policy: { mode: 'enabled', allow_net: [] } }
    writes = []
    runtimeBoot = undefined
    advertiseRecoveryWithoutBoot = false
    recoveryDispatches = []
    beforeCompare = () => undefined
    beforeStatus = async () => undefined
    onApply = async () => undefined
    runtimePhase = 'confirmed'
    rejectReplacement = false
    readCompleteRuntime = async (response) => {
      response.writeHead(404).end()
    }
    completeCreatePeer = async (_path, _body, response) => {
      response.writeHead(404).end()
    }
    acknowledge = (next, response) => {
      response.setHeader('ETag', `"${next.revision}"`)
      response.end(JSON.stringify(next.policy))
    }
    http = createServer((request, response) => {
      void (async () => {
        expect(request.headers.authorization).toBe('Bearer synthetic-secret')
        if (request.method === 'GET' && request.url.endsWith('/complete/status')) {
          await readCompleteRuntime(response)
          return
        }
        if (request.method === 'GET' && request.url.endsWith('/status')) {
          await beforeStatus()
          response.end(
            JSON.stringify({
              persisted: live,
              observed: { ...live, application_state: runtimePhase },
              application_state: runtimePhase,
              ...(runtimePhase === 'pending' ? { pending_revision: live.revision } : {}),
              capabilities:
                runtimeBoot || advertiseRecoveryWithoutBoot ? ['revision-v1', 'revision-recovery-v1'] : ['revision-v1'],
              ...(runtimeBoot ? { boot_id: runtimeBoot } : {}),
            }),
          )
          return
        }
        const chunks: Buffer[] = []
        for await (const chunk of request) chunks.push(Buffer.from(chunk))
        if (request.url.includes('/complete/')) {
          await completeCreatePeer(request.url, JSON.parse(Buffer.concat(chunks).toString()), response, request.headers)
          return
        }
        const next: OutboundSnapshot = {
          revision: request.headers['x-boxlite-outbound-revision'] as string,
          policy: JSON.parse(Buffer.concat(chunks).toString()),
        }
        const expected = request.headers['if-match'] as string
        if (request.url.endsWith('/recovery')) {
          const boot = request.headers['x-boxlite-outbound-boot'] as string
          recoveryDispatches.push(boot)
          if (boot !== runtimeBoot) {
            response.writeHead(412)
            response.end()
            return
          }
        }
        writes.push({ expected, candidate: next })
        if (rejectReplacement) {
          response.writeHead(400)
          response.end(JSON.stringify({ error: { code: 'invalid_argument' } }))
          return
        }
        beforeCompare()
        if (expected !== `"${live.revision}"`) {
          response.writeHead(412)
          response.end()
          return
        }
        await onApply(next)
        live = next
        acknowledge(next, response)
      })().catch(() => {
        response.statusCode = 500
        response.end(JSON.stringify({ error: 'Fixture application failed' }))
      })
    })
    await new Promise<void>((resolve) => http.listen(0, '127.0.0.1', resolve))
    runner = Object.assign(
      new Runner({
        region: 'local',
        name: 'fixture-v0',
        apiUrl: `http://127.0.0.1:${(http.address() as AddressInfo).port}`,
        apiKey: 'synthetic-secret',
        apiVersion: '0',
      }),
      {
        id: runnerId,
        state: RunnerState.READY,
      },
    )
    await primary.getRepository(Runner).save(runner)
    control = async (locked) => new RunnerOutboundControl(runner, locked.id)
    coordinator = new OutboundPolicyCoordinator(store, control)
  })

  afterEach(async () => {
    proxy.rejectConnections = false
    proxy.rejectAfterCut = false
    proxy.closeStalls()
    http.closeAllConnections()
    await new Promise<void>((resolve) => http.close(() => resolve()))
    jest.restoreAllMocks()
  })

  async function enrollV0(release: string) {
    const hash = createHash('sha256').update(runner.apiKey).digest('hex')
    await primary.query(
      `INSERT INTO complete_outbound_runner_enrollment
      (runner_id, lease_id, token_sha256, runner_key_sha256, verified_floor, expires_at)
      VALUES ($1, $2, $3, $3, $4, clock_timestamp() + interval '1 hour')
      ON CONFLICT (runner_id) DO UPDATE SET lease_id = EXCLUDED.lease_id,
        verified_floor = EXCLUDED.verified_floor, expires_at = EXCLUDED.expires_at`,
      [runner.id, runnerLeaseId, hash, release],
    )
  }

  it('expands and reverts the actual schema without rewriting existing policy', async () => {
    const runner = primary.createQueryRunner()
    const migration = new AddOutboundControl1794888000000()
    try {
      await migration.down(runner)
      await migration.up(runner)
      expect(persistedOutbound(await readBox())).toEqual({
        revision: 'initial',
        policy: { mode: 'enabled', allow_net: [] },
      })
    } finally {
      await runner.release()
    }
  })

  it('expands complete storage and refuses downgrade with a protected empty policy', async () => {
    const runner = primary.createQueryRunner()
    const migration = new AddCompleteOutboundControl1795096800000()
    try {
      await runner.startTransaction()
      await migration.down(runner)
      await migration.up(runner)
      await runner.commitTransaction()
      const restarted = new OutboundPolicyStore(primary)
      expect(persistedCompleteOutbound(await restarted.read(box.id, org))).toEqual({
        revision: 'initial',
        admission: 'legacy',
        policy: { mode: 'enabled', allow_net: [], deny_net: [] },
      })
      await primary.getRepository(Box).update(box.id, { completeOutboundControl: { version: 2, committed: complete } })

      await runner.startTransaction()
      await expect(migration.down(runner)).rejects.toThrow('Complete outbound policy or pending work blocks downgrade')
      await runner.rollbackTransaction()
      expect(persistedCompleteOutbound(await restarted.read(box.id, org))).toEqual(complete)
    } finally {
      if (runner.isTransactionActive) await runner.rollbackTransaction()
      await runner.release()
    }
  })

  it('builds and retires the live V0 pagination index outside the migration transaction', async () => {
    const runner = primary.createQueryRunner()
    const index = new AddPendingCompleteV0CreateIndex1795096801000()
    try {
      await index.up(runner)
      await index.up(runner)
      const [present] = await runner.query(
        "SELECT to_regclass('idx_box_pending_complete_v0_create') IS NOT NULL AS found",
      )
      expect(present.found).toBe(true)
      await index.down(runner)
      const [removed] = await runner.query("SELECT to_regclass('idx_box_pending_complete_v0_create') IS NULL AS gone")
      expect(removed.gone).toBe(true)
    } finally {
      await runner.release()
    }
  })

  it('returns only the committed complete snapshot during promotion and blocks the legacy update', async () => {
    const predecessor: CompleteOutboundSnapshot = {
      revision: 'legacy-a',
      admission: 'legacy',
      policy: { mode: 'enabled', allow_net: ['example.com'], deny_net: [] },
    }
    await primary.getRepository(Box).update(box.id, {
      completeOutboundControl: {
        version: 2,
        committed: predecessor,
        pending: { ...completeIntent, kind: 'replace', incarnation: box.id, previousProtected: false },
      },
    })
    const persistedBox = await store.read(box.id, org)
    expect(persistedCompleteOutbound(persistedBox)).toEqual(predecessor)
    await expect(store.read(box.id, randomUUID())).rejects.toThrow('Box not found')
    expect(() => persistedOutbound(persistedBox)).toThrow('Box requires complete outbound control')
    await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toMatchObject({
      status: 409,
      response: expect.objectContaining({ code: 'complete_policy_required' }),
    })
    expect(writes).toHaveLength(0)
    expect(persistedCompleteOutbound(await store.read(box.id, org))).toEqual(predecessor)
  })

  it('refuses legacy writes to a committed complete policy before reading Runner status', async () => {
    await primary.getRepository(Box).update(box.id, { completeOutboundControl: { version: 2, committed: complete } })
    const statusReads = jest.fn(async () => undefined)
    beforeStatus = statusReads

    await expect(coordinator.replace(box.id, org, { mode: 'enabled', allow_net: [] })).rejects.toMatchObject({
      status: 409,
      response: expect.objectContaining({ code: 'complete_policy_required' }),
    })
    expect(statusReads).not.toHaveBeenCalled()
    expect(writes).toHaveLength(0)
    expect(persistedCompleteOutbound(await store.read(box.id, org))).toEqual(complete)
  })

  it('marks a busy complete replacement as safe to replay', async () => {
    const previous = persistedCompleteOutbound(await store.read(box.id, org))!
    const pending = { ...completeIntent, kind: 'replace', incarnation: box.id, previousProtected: false } as const
    const record = { version: 2, committed: previous, pending } as const
    await primary.getRepository(Box).update(box.id, {
      completeOutboundControl: record,
      completeOutboundGeneration: pending.generation,
    })

    const coordinator = new CompleteOutboundCoordinator(store)
    const error = await coordinator.replace(box.id, org, complete.policy).catch((cause) => cause)
    expect(error).toMatchObject({ status: 409, message: 'An outbound operation is still pending' })
    expect(hasNoEffect(error)).toBe(true)
    expect(error).toMatchObject({ response: { code: 'outbound_replace_busy' } })
    expect((await store.read(box.id, org)).completeOutboundControl).toEqual(record)
  })

  it('does not read a pending first create as an installed complete policy', async () => {
    await primary.getRepository(Box).update(box.id, {
      completeOutboundControl: {
        version: 2,
        committed: null,
        pending: { ...completeIntent, kind: 'create', transport: 'v0', incarnation: box.id },
      },
    })
    const pending = await store.read(box.id, org)
    expect(persistedCompleteOutbound(pending)).toBeNull()
    expect(() => persistedOutbound(pending)).toThrow('Box requires complete outbound control')
    const repository = new BoxRepository(primary, { emit: jest.fn() } as never, {} as never)
    const observe = jest.fn()
    await expect(repository.readOutbound(box.id, org)).resolves.toBeNull()
    await expect(repository.outboundStatus(box.id, org, observe)).resolves.toEqual({
      persisted: null,
      runtime_persisted: null,
      observed: null,
      application_state: 'pending',
      pending_revision: complete.revision,
    })
    expect(observe).not.toHaveBeenCalled()
  })

  async function reserveV0Create(createdAt = new Date(Date.now() - 60_000)) {
    await enrollV0('test-release')
    const pending = { ...completeIntent, kind: 'create', transport: 'v0', incarnation: box.id } as const
    const reservation = { version: 2, committed: null, pending } as const
    await primary.getRepository(Box).update(box.id, {
      state: BoxState.UNKNOWN,
      pending: true,
      createdAt,
      image: 'base',
      outboundAllowNet: ['legacy-shadow.example'],
      volumes: [{ volumeId: 'volume-a', mountPath: '/workspace' }],
      completeOutboundControl: reservation,
    })
    return reservation
  }

  async function v0Manager() {
    const emit = jest.fn()
    const repository = new BoxRepository(
      primary,
      { emit } as never,
      {
        invalidate: jest.fn(),
        invalidateOrgId: jest.fn(),
      } as never,
    )
    const runnerService = { findOne: async () => runner }
    const adapter = new RunnerAdapterV0()
    await adapter.init(runner)
    const action = new BoxStartAction(
      runnerService as never,
      { create: async () => adapter } as never,
      repository,
      { findOne: async () => ({}), readNestedVirtualizationPolicy: async () => false } as never,
      { getOrThrow: () => 1 } as never,
      {} as never,
      {} as never,
      { refFor: async (_runner: string, image: string) => image } as never,
      { resolve: jest.fn() } as never,
    )
    const manager = new BoxManager(
      repository,
      runnerService as never,
      {} as never,
      { lock: async () => true, unlock: async () => undefined } as never,
      action,
      {} as never,
      {} as never,
      {} as never,
      { get: () => undefined } as never,
    )
    return { manager, emit, repository }
  }

  it('admits from BoxService only after an exact preparation and holds the Runner lease through insert', async () => {
    const { manager, repository } = await v0Manager()
    const events: Promise<void>[] = []
    const trace: string[] = []
    const service = Object.assign(Object.create(BoxService.prototype), {
      boxRepository: repository,
      organizationService: {
        isNestedVirtualizationEnabled: async () => false,
        assertOrganizationIsNotSuspended: () => undefined,
      },
      getValidatedOrDefaultRegion: async () => ({ id: 'local' }),
      runnerService: { getRandomAvailableRunner: async () => runner },
      organizationBoxLimits: { resolve: async () => ({}) },
      imageAdmissionService: {
        assert: async () => undefined,
        spendColdPullBudget: async () => trace.push('budget'),
      },
      imageResolverService: { resolve: async () => ({ ref: 'base', isOrgOwned: false }) },
      secretServerClient: { enabled: false, storeBoxSecrets: jest.fn().mockResolvedValue([]) },
      eventEmitter: {
        emitAsync: (_event: string, payload: { box: Box }) => {
          const work = manager.syncInstanceState(payload.box.id, undefined, 'dispatch')
          events.push(work)
          return work
        },
      },
      toBoxDto: async (row: Box) => ({ id: row.id, state: row.state }),
    }) as BoxService
    const create = () =>
      service.create({ name: 'admitted-v0', image: 'base' }, { id: org } as never, Context.user(), {
        completeOutbound: { mode: 'enabled', allow_net: [], deny_net: [] },
        onPersist: async () => {
          await expect(
            primary.query(
              'SELECT runner_id FROM complete_outbound_runner_enrollment WHERE runner_id = $1 FOR UPDATE NOWAIT',
              [runner.id],
            ),
          ).rejects.toMatchObject({ code: '55P03' })
          trace.push('reserved')
        },
      })
    try {
      await expect(create()).rejects.toMatchObject({
        status: 503,
      })
      expect(trace).toEqual([])
      await enrollV0('test-release')
      completeCreatePeer = async (path, _body, response) => {
        trace.push(path.split('/').at(-1))
        response.writeHead(501).end(JSON.stringify({ error: { code: 'unsupported' } }))
      }
      await expect(create()).rejects.toMatchObject({ status: 501 })
      expect(trace).toEqual(['prepare-create'])
      expect(await primary.getRepository(Box).findOneBy({ organizationId: org, name: 'admitted-v0' })).toBeNull()
      expect(events).toHaveLength(0)

      let rotating: Promise<unknown> | undefined
      let enrollmentLocked: boolean | undefined
      const reserve = repository.insertCompleteCreate.bind(repository)
      jest.spyOn(repository, 'insertCompleteCreate').mockImplementationOnce(async (...args) => {
        expect(rotating).toBeDefined()
        await rotating
        return reserve(...args)
      })
      completeCreatePeer = async (_path, _body, response, headers) => {
        trace.push('prepared-while-rotating')
        enrollmentLocked = await primary
          .query('SELECT runner_id FROM complete_outbound_runner_enrollment WHERE runner_id = $1 FOR UPDATE NOWAIT', [
            runner.id,
          ])
          .then(
            () => false,
            (error) => {
              if (error.code !== '55P03') throw error
              return true
            },
          )
        rotating = primary.query('UPDATE complete_outbound_runner_enrollment SET lease_id = $1 WHERE runner_id = $2', [
          randomUUID(),
          runner.id,
        ])
        response.end(
          JSON.stringify({
            snapshot: { ...complete, revision: headers['x-boxlite-outbound-revision'] },
            deny_present: true,
          }),
        )
      }
      await expect(create()).rejects.toMatchObject({
        status: 503,
      })
      expect(enrollmentLocked).toBe(true)
      expect(trace).toEqual(['prepare-create', 'prepared-while-rotating'])
      expect(await primary.getRepository(Box).findOneBy({ organizationId: org, name: 'admitted-v0' })).toBeNull()
      await enrollV0('test-release')

      completeCreatePeer = async (path, body, response, headers) => {
        trace.push(path.split('/').at(-1))
        if (path.endsWith('/prepare-create')) {
          expect(body).toEqual({ mode: 'enabled', allow_net: [], deny_net: [] })
          response.end(
            JSON.stringify({
              snapshot: { ...complete, revision: headers['x-boxlite-outbound-revision'] },
              deny_present: true,
            }),
          )
          return
        }
        const committed = await store.read(body.box.id, org)
        expect(committed.completeOutboundControl?.pending?.candidate).toEqual(body.attempt.prepared)
        response.end(
          JSON.stringify({ attempt: body.attempt, outcome: 'installed', snapshot: body.attempt.prepared.snapshot }),
        )
      }
      const created = await create()
      await Promise.all(events)
      expect(trace).toEqual([
        'prepare-create',
        'prepared-while-rotating',
        'prepare-create',
        'budget',
        'reserved',
        'create',
      ])
      expect(await store.read(created.id, org)).toMatchObject({ state: BoxState.STARTED, pending: false })
    } finally {
      await Promise.allSettled(events)
      await primary.getRepository(Box).delete({ organizationId: org, name: 'admitted-v0' })
    }
  })

  it('dispatches a committed V0 create through the complete route and publishes its exact installation once', async () => {
    const reservation = await reserveV0Create(new Date())
    const { manager, emit } = await v0Manager()
    const routes: string[] = []
    completeCreatePeer = async (path, body, response) => {
      routes.push(path)
      expect((await store.read(box.id, org)).completeOutboundControl).toEqual(reservation)
      expect(body.box).toMatchObject({ id: box.id, volumes: [{ volumeId: 'volume-a', mountPath: '/workspace' }] })
      expect(body.box).not.toHaveProperty('outboundEnabled')
      expect(body.box).not.toHaveProperty('outboundAllowNet')
      response.end(JSON.stringify({ attempt: body.attempt, outcome: 'installed', snapshot: complete }))
    }
    await manager.reconcileV0Creates()
    expect(routes).toEqual([])
    await manager.syncInstanceState(box.id, undefined, 'dispatch')
    await manager.syncInstanceState(box.id, undefined, 'dispatch')
    expect(routes).toEqual([`/v1/boxes/${box.id}/network/outbound/complete/create`])
    expect(await store.read(box.id, org)).toMatchObject({
      state: BoxState.STARTED,
      pending: false,
      completeOutboundControl: { version: 2, committed: complete },
    })
    expect(emit.mock.calls.filter(([type]) => type === 'box.state.updated')).toHaveLength(1)
  })

  it('keeps a V0 reservation pending when the enrolled Runner identity has changed', async () => {
    const reservation = await reserveV0Create()
    const { manager } = await v0Manager()
    const peer = jest.fn()
    completeCreatePeer = peer
    try {
      await primary.getRepository(Runner).update(runner.id, { apiKey: 'unenrolled-credential' })
      await manager.syncInstanceState(box.id, undefined, 'dispatch')
      await manager.reconcileV0Creates()
      expect(peer).not.toHaveBeenCalled()
      expect(await store.read(box.id, org)).toMatchObject({ pending: true, completeOutboundControl: reservation })
    } finally {
      await primary.getRepository(Box).delete(box.id)
    }
  })

  it('uses cancellation to recover an aged V0 intent and ignores a receipt from a superseded runner', async () => {
    const reservation = await reserveV0Create()
    const { manager } = await v0Manager()
    const routes: string[] = []
    const changeRunner = async () => primary.getRepository(Box).update(box.id, { runnerId: randomUUID() })
    completeCreatePeer = async (path, attempt, response) => {
      routes.push(path)
      await changeRunner()
      response.end(JSON.stringify({ attempt, outcome: 'no_effect', failure: 'unsupported' }))
    }
    await manager.reconcileV0Creates()
    expect(await store.read(box.id, org)).toMatchObject({ pending: true, completeOutboundControl: reservation })
    await primary.getRepository(Box).update(box.id, { runnerId })
    completeCreatePeer = async (path, attempt, response) => {
      routes.push(path)
      response.end(JSON.stringify({ attempt, outcome: 'no_effect', failure: 'unsupported' }))
    }
    await manager.reconcileV0Creates()
    expect(routes).toEqual(Array(2).fill(`/v1/boxes/${box.id}/network/outbound/complete/cancel-create`))
    expect(await store.read(box.id, org)).toMatchObject({
      state: BoxState.ERROR,
      pending: false,
      runnerId: null,
      errorReason: 'outbound_create_unsupported',
      completeOutboundControl: null,
    })
  })

  it.each(['lost reply', 'execution refusal'] as const)(
    'settles %s through the bound Runner receipt without retrying creation',
    async (scenario) => {
      const reservation = await reserveV0Create()
      const { manager } = await v0Manager()
      const routes: string[] = []
      completeCreatePeer = async (path, body, response) => {
        routes.push(path.split('/').at(-1))
        if (path.endsWith('/create')) {
          if (scenario === 'lost reply') {
            response.destroy()
          } else {
            response.writeHead(501).end(JSON.stringify({ error: { code: 'unsupported' } }))
          }
          return
        }
        const evidence =
          scenario === 'lost reply'
            ? { outcome: 'installed', snapshot: reservation.pending.candidate.snapshot }
            : { outcome: 'no_effect', failure: 'unsupported' }
        response.end(JSON.stringify({ attempt: body, ...evidence }))
      }
      await manager.syncInstanceState(box.id, undefined, 'dispatch')
      if (scenario === 'lost reply') {
        expect(await store.read(box.id, org)).toMatchObject({ pending: true, completeOutboundControl: reservation })
        await manager.reconcileV0Creates()
        expect(await store.read(box.id, org)).toMatchObject({
          state: BoxState.STARTED,
          pending: false,
          completeOutboundControl: { version: 2, committed: complete },
        })
      } else {
        expect(await store.read(box.id, org)).toMatchObject({
          state: BoxState.ERROR,
          pending: false,
          completeOutboundControl: null,
          errorReason: 'outbound_create_unsupported',
        })
      }
      await manager.reconcileV0Creates()
      expect(routes).toEqual(['create', 'cancel-create'])
    },
  )

  it('confirms only exact Cloud, durable Runtime, and live Runtime agreement', async () => {
    const repository = new BoxRepository(primary, { emit: jest.fn() } as never, {} as never)
    const readStatus = () =>
      repository.outboundStatus(box.id, org, async (row) => (await control(row)).completeStatus())
    await primary.getRepository(Box).update(box.id, { completeOutboundControl: { version: 2, committed: complete } })
    const respondWith = (response: ServerResponse, installed: CompleteOutboundSnapshot) =>
      response.end(
        JSON.stringify({
          persisted: installed,
          observed: { snapshot: installed, application_state: 'confirmed' },
          application_state: 'confirmed',
        }),
      )

    await expect(readStatus()).resolves.toMatchObject({
      persisted: { ...complete, policy_type: 'complete' },
      runtime_persisted: null,
      observed: null,
      application_state: 'uncertain',
    })
    const different = { ...complete, policy: { ...complete.policy, deny_net: ['example.com'] } }
    readCompleteRuntime = async (response) => {
      respondWith(response, different)
    }
    await expect(readStatus()).resolves.toMatchObject({
      persisted: { ...complete, policy_type: 'complete' },
      runtime_persisted: different,
      application_state: 'uncertain',
    })
    readCompleteRuntime = async (response) => {
      respondWith(response, complete)
    }
    await expect(readStatus()).resolves.toMatchObject({
      persisted: { ...complete, policy_type: 'complete' },
      runtime_persisted: complete,
      observed: { snapshot: complete },
      application_state: 'confirmed',
    })
  })

  it('discards a late Runner confirmation when a Cloud replacement starts during the read', async () => {
    const repository = new BoxRepository(primary, { emit: jest.fn() } as never, {} as never)
    const predecessor = { ...complete, revision: 'complete-a' }
    await primary.getRepository(Box).update(box.id, { completeOutboundControl: { version: 2, committed: predecessor } })
    readCompleteRuntime = async (response) => {
      await primary.getRepository(Box).update(box.id, {
        completeOutboundControl: {
          version: 2,
          committed: predecessor,
          pending: { ...completeIntent, kind: 'replace', incarnation: box.id, previousProtected: true },
        },
      })
      response.end(
        JSON.stringify({
          persisted: predecessor,
          observed: { snapshot: predecessor, application_state: 'confirmed' },
          application_state: 'confirmed',
        }),
      )
    }
    await expect(
      repository.outboundStatus(box.id, org, async (row) => (await control(row)).completeStatus()),
    ).resolves.toEqual({
      persisted: { ...predecessor, policy_type: 'complete' },
      runtime_persisted: null,
      observed: null,
      application_state: 'pending',
      pending_revision: complete.revision,
    })
  })

  it('reads a disabled legacy policy with saved allow rules', async () => {
    await primary.getRepository(Box).update(box.id, {
      outboundEnabled: false,
      outboundAllowNet: ['example.com'],
    })

    expect(persistedOutbound(await readBox())).toEqual({
      revision: 'initial',
      policy: { mode: 'disabled', allow_net: [] },
    })
  })

  it('commits full pending intent before returning and hides it from ordinary loads', async () => {
    await store.locked(box.id, org, ({ write }) => write(reserved))
    expect(outboundRecord(await readBox())).toEqual(reserved)
    expect((await primary.getRepository(Box).findOneByOrFail({ id: box.id })).outboundControl).toBeUndefined()
    // An old lifecycle handle must not erase control metadata it did not load.
    const stale = await primary.getRepository(Box).findOneByOrFail({ id: box.id })
    stale.errorReason = 'lifecycle update'
    await primary.getRepository(Box).save(stale)
    expect(outboundRecord(await readBox())).toEqual(reserved)
  })

  it('publishes policy and revision together and rolls a failed callback back', async () => {
    await store.locked(box.id, org, async ({ write }) => {
      await write(reserved)
      await write({ version: 1, revision: candidate.revision }, candidate)
    })
    expect(persistedOutbound(await readBox())).toEqual(candidate)
    await expect(
      store.locked(box.id, org, async ({ write }) => {
        await write({ ...reserved, revision: candidate.revision })
        throw new Error('coordinator stopped before commit')
      }),
    ).rejects.toThrow('coordinator stopped')
    expect(outboundRecord(await readBox())).toEqual({ version: 1, revision: candidate.revision })
  })

  it('isolates organizations and rejects corrupt control instead of resetting to initial', async () => {
    await expect(coordinator.replace(box.id, randomUUID(), candidate.policy)).rejects.toThrow('Box not found')
    await expect(store.locked(box.id, randomUUID(), jest.fn())).rejects.toThrow('Box not found')
    await primary.getRepository(Box).update(box.id, { outboundControl: { version: 9 } as any })
    await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow('metadata is invalid')
  })

  it.each(['before', 'after'] as const)(
    'distinguishes durable outcome after a real %s-COMMIT socket cut',
    async (fault) => {
      const cuts = proxy.cuts
      proxy.arm(fault)
      await expect(store.locked(box.id, org, ({ write }) => write(reserved))).rejects.toBeInstanceOf(
        OutboundCommitUnknown,
      )
      expect(proxy.cuts).toBe(cuts + 1)
      // A new transaction after release observes server truth, independent of the lost reply.
      const record = await store.locked(box.id, org, async ({ box: recovered }) => outboundRecord(recovered))
      expect(record).toEqual(fault === 'before' ? { version: 1, revision: 'initial' } : reserved)
    },
  )

  it('returns 503 when PostgreSQL reports an idle timeout to an outstanding query', async () => {
    const stalls = proxy.stalls
    const failure = await store
      .locked(box.id, org, async ({ manager, write }) => {
        await write(reserved)
        await manager.query("SET LOCAL idle_in_transaction_session_timeout = '250ms'")
        // Leave PostgreSQL idle while the driver waits for a reply, forwarding the server error.
        proxy.stallNext('SELECT 1')
        await manager.query('SELECT 1')
      })
      .catch((error: unknown) => error)

    expect(proxy.stalls).toBe(stalls + 1)
    expect(failure).toMatchObject({ status: 503, cause: { driverError: { code: '25P03' } } })
    const recovered = await store.locked(box.id, org, async ({ box }) => outboundRecord(box))
    expect(recovered).toEqual({ version: 1, revision: 'initial' })
  })

  it('releases the Box row through PostgreSQL idle timeout while the completed UPDATE reply is withheld', async () => {
    const replyHeld = proxy.holdNextUpdateReply()
    const candidateWrite = store.locked(box.id, org, ({ write }) => write(reserved)).catch((error) => error)
    try {
      await replyHeld

      const recovered = await primary.transaction(async (manager) => {
        await manager.query("SET LOCAL lock_timeout = '7s'")
        const reloaded = await manager
          .createQueryBuilder(Box, 'box')
          .addSelect('box.outboundControl')
          .where('box.id = :id', { id: box.id })
          .setLock('pessimistic_write')
          .getOneOrFail()
        return outboundRecord(reloaded)
      })
      expect(recovered).toEqual({ version: 1, revision: 'initial' })
      expect(await candidateWrite).toMatchObject({ status: 503 })
      expect(writes).toHaveLength(0)
    } finally {
      proxy.closeStalls()
      await candidateWrite
    }
  }, 15000)

  it('preserves the reservation without dispatch if the owning PostgreSQL session ends during Runner readback', async () => {
    runtimeBoot = 'dispatch-boot'
    let reads = 0
    let reservedBeforeDisconnect: ReturnType<typeof outboundRecord> | undefined
    beforeStatus = async () => {
      if (++reads !== 2) return
      reservedBeforeDisconnect = outboundRecord(await readBox())
      const sessions: { pid: number }[] = await primary.query(
        "SELECT pid FROM pg_stat_activity WHERE application_name = $1 AND state = 'idle in transaction'",
        [schema],
      )
      expect(sessions).toHaveLength(1)
      const [terminated] = await primary.query('SELECT pg_terminate_backend($1, 1000) AS stopped', [sessions[0].pid])
      expect(terminated.stopped).toBe(true)
    }

    await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow()
    expect(reservedBeforeDisconnect?.pending).toBeDefined()
    expect(writes).toHaveLength(0)
    const stillReserved = await new OutboundPolicyStore(primary).locked(box.id, org, async ({ box: locked }) =>
      outboundRecord(locked),
    )
    expect(stillReserved).toEqual(reservedBeforeDisconnect)
  })

  it('reserves the full candidate durably before its real HTTP dispatch', async () => {
    onApply = async (next) => {
      const durable = outboundRecord(await readBox())
      expect(durable).toEqual({
        version: 1,
        revision: 'initial',
        pending: { expected: 'initial', candidate: next, runnerId },
      })
    }
    const result = await coordinator.replace(box.id, org, candidate.policy)
    expect(writes).toHaveLength(1)
    expect(persistedOutbound(result)).toEqual(live)
    expect(outboundRecord(await readBox()).pending).toBeUndefined()
    expect(await readCloudStatus()).toMatchObject({
      application_state: 'confirmed',
      persisted: { revision: live.revision, policy_type: 'legacy', policy: { ...live.policy, deny_net: [] } },
      runtime_persisted: { revision: live.revision, policy: { ...live.policy, deny_net: [] } },
    })
  })

  it.each(['before', 'after'] as const)('settles an owned replacement after a lost %s-COMMIT reply', async (fault) => {
    const coordinator = new CompleteOutboundCoordinator(store)
    const repository = new BoxRepository(primary, { emit: jest.fn() } as never, {} as never)
    const requests: string[] = []
    const predecessor = persistedCompleteOutbound(await store.read(box.id, org))!
    let installed = predecessor
    let failFinalization = fault === 'after'
    async function expectBusy() {
      const error = await coordinator.replace(box.id, org, complete.policy).catch((cause) => cause)
      expect(error).toMatchObject({ status: 409, response: { code: 'outbound_replace_busy' } })
      expect(hasNoEffect(error)).toBe(true)
    }
    try {
      await enrollV0('fixture')
      completeCreatePeer = async (path, command, response) => {
        expect(path).toBe(`/v1/boxes/${box.id}/network/outbound/complete/replace-control`)
        requests.push(command.operation)
        const current = await new OutboundPolicyStore(primary).read(box.id, org)
        const pending = current.completeOutboundControl?.pending
        switch (command.operation) {
          case 'prepare':
            expect(command.previous).toEqual(predecessor)
            expect(current.completeOutboundControl).toBeNull()
            response.end(
              JSON.stringify({
                outcome: 'prepared',
                candidate: { snapshot: { ...complete, revision: command.revision }, deny_present: true },
              }),
            )
            break
          case 'apply':
            expect(pending).toMatchObject({
              kind: 'replace',
              incarnation: command.attempt.incarnation,
              attemptId: command.attempt.attempt_id,
              generation: command.attempt.generation,
              candidate: command.attempt.candidate,
            })
            await expect(repository.readOutbound(box.id, org)).resolves.toEqual({
              ...predecessor,
              policy_type: 'legacy',
            })
            await expect(readCloudStatus()).resolves.toMatchObject({
              persisted: { ...predecessor, policy_type: 'legacy' },
              application_state: 'pending',
              pending_revision: command.attempt.candidate.snapshot.revision,
            })
            await expectBusy()
            installed = command.attempt.candidate.snapshot
            proxy.arm(fault)
            response.end(JSON.stringify({ outcome: 'applied', snapshot: installed }))
            break
          case 'cancel':
            response.end(JSON.stringify({ outcome: 'applied', snapshot: installed }))
            break
          case 'restore':
            expect(pending).toMatchObject({ restorationRevision: command.revision })
            expect(command.revision).not.toBe(predecessor.revision)
            installed = { ...predecessor, revision: command.revision }
            response.end(JSON.stringify({ outcome: 'restored', snapshot: installed }))
            break
          case 'finalize':
            expect(current.completeOutboundControl?.finalization?.attempt).toEqual(command.attempt)
            expect(persistedCompleteOutbound(current)).toEqual(installed)
            await expect(repository.readOutbound(box.id, org)).resolves.toEqual({
              ...installed,
              policy_type: fault === 'before' ? 'legacy' : 'complete',
            })
            if (failFinalization) {
              failFinalization = false
              response.writeHead(503).end()
              break
            }
            response.end(JSON.stringify({ outcome: 'finalized', snapshot: installed }))
            break
          default:
            response.writeHead(500).end()
        }
      }
      const result = coordinator.replace(box.id, org, complete.policy)
      if (fault === 'before') {
        await expect(result).rejects.toMatchObject({ status: 503 })
        expect(requests).toEqual(['prepare', 'apply', 'cancel', 'restore', 'finalize'])
      } else {
        await expect(result).resolves.toMatchObject({ admission: 'extended_ipv4', policy: complete.policy })
        expect(requests).toEqual(['prepare', 'apply', 'finalize'])
        await expectBusy()
        await expect(repository.readOutbound(box.id, org)).resolves.toEqual({
          ...installed,
          policy_type: 'complete',
        })
        await coordinator.recover(box.id, org)
        expect(requests).toEqual(['prepare', 'apply', 'finalize', 'finalize'])
      }
      const resolved = await store.read(box.id, org)
      expect(persistedCompleteOutbound(resolved)).toEqual(installed)
      expect(resolved.completeOutboundGeneration).toBe(1)
      expect(resolved.completeOutboundControl?.pending).toBeUndefined()
      expect(resolved.completeOutboundControl?.finalization).toBeUndefined()
      if (fault === 'before') expect(resolved.completeOutboundControl).toBeNull()
    } finally {
      await primary.query('DELETE FROM complete_outbound_runner_enrollment WHERE runner_id = $1', [runner.id])
    }
  })

  it.each([
    { fault: 'before', available: true },
    { fault: 'after', available: true },
    { fault: 'after', available: false },
  ] as const)(
    'handles a lost $fault-COMMIT reply with primary availability $available',
    async ({ fault, available }) => {
      const coordinator = new CompleteOutboundCoordinator(store)
      const requests: string[] = []
      const predecessor = persistedCompleteOutbound(await store.read(box.id, org))!
      let installed = predecessor
      try {
        await enrollV0('fixture')
        completeCreatePeer = async (path, command, response) => {
          expect(path).toBe(`/v1/boxes/${box.id}/network/outbound/complete/replace-control`)
          requests.push(command.operation)
          const current = await new OutboundPolicyStore(primary).read(box.id, org)
          const pending = current.completeOutboundControl?.pending
          switch (command.operation) {
            case 'prepare':
              expect(command.previous).toEqual(predecessor)
              expect(current.completeOutboundControl).toBeNull()
              response.end(
                JSON.stringify({
                  outcome: 'prepared',
                  candidate: { snapshot: { ...complete, revision: command.revision }, deny_present: true },
                }),
              )
              break
            case 'apply':
              expect(pending).toMatchObject({
                kind: 'replace',
                incarnation: command.attempt.incarnation,
                attemptId: command.attempt.attempt_id,
                generation: command.attempt.generation,
                candidate: command.attempt.candidate,
              })
              installed = command.attempt.candidate.snapshot
              proxy.rejectAfterCut = !available
              proxy.arm(fault)
              response.end(JSON.stringify({ outcome: 'applied', snapshot: installed }))
              break
            case 'cancel':
              response.end(JSON.stringify({ outcome: 'applied', snapshot: installed }))
              break
            case 'restore':
              expect(pending).toMatchObject({ restorationRevision: command.revision })
              expect(command.revision).not.toBe(predecessor.revision)
              installed = { ...predecessor, revision: command.revision }
              response.end(JSON.stringify({ outcome: 'restored', snapshot: installed }))
              break
            case 'finalize':
              expect(current.completeOutboundControl?.finalization?.attempt).toEqual(command.attempt)
              expect(persistedCompleteOutbound(current)).toEqual(installed)
              response.end(JSON.stringify({ outcome: 'finalized', snapshot: installed }))
              break
            default:
              response.writeHead(500).end()
          }
        }
        const result = coordinator.replace(box.id, org, complete.policy)
        if (!available) {
          await expect(result).rejects.toMatchObject({ status: 503 })
          expect(requests).toEqual(['prepare', 'apply'])
          const durable = await new OutboundPolicyStore(primary).read(box.id, org)
          expect(persistedCompleteOutbound(durable)).toEqual(installed)
          expect(durable.completeOutboundControl?.pending).toBeUndefined()
          expect(durable.completeOutboundControl?.finalization).toBeDefined()
          return
        }
        if (fault === 'before') {
          await expect(result).rejects.toMatchObject({ status: 503 })
          expect(requests).toEqual(['prepare', 'apply', 'cancel', 'restore', 'finalize'])
        } else {
          await expect(result).resolves.toMatchObject({ admission: 'extended_ipv4', policy: complete.policy })
          expect(requests).toEqual(['prepare', 'apply', 'finalize'])
        }
        const resolved = await store.read(box.id, org)
        expect(persistedCompleteOutbound(resolved)).toEqual(installed)
        expect(resolved.completeOutboundGeneration).toBe(1)
        expect(resolved.completeOutboundControl?.pending).toBeUndefined()
        expect(resolved.completeOutboundControl?.finalization).toBeUndefined()
        if (fault === 'before') expect(resolved.completeOutboundControl).toBeNull()
      } finally {
        await primary.query('DELETE FROM complete_outbound_runner_enrollment WHERE runner_id = $1', [runner.id])
      }
    },
  )

  it.each(['before', 'after'] as const)(
    'preserves a successor that takes ownership %s primary readback',
    async (timing) => {
      const ownedCoordinator = new CompleteOutboundCoordinator(store)
      const primaryStore = new OutboundPolicyStore(primary)
      const predecessor = persistedCompleteOutbound(await primaryStore.read(box.id, org))!
      const requests: string[] = []
      const successorId = randomUUID()
      const successorSnapshot = { ...complete, revision: randomUUID() }
      const read = store.read.bind(store)
      const takeOverAtReadback: typeof read = async (id, organizationId) => {
        const observed = timing === 'after' ? await read(id, organizationId) : undefined
        await primaryStore.lockedComplete(id, organizationId, false, async ({ box: current, write }) => {
          const previousOwner = current.completeOutboundControl?.pending
          if (previousOwner?.kind !== 'replace') throw new Error('Expected the interrupted attempt')
          if (observed) expect(observed.completeOutboundControl?.pending).toEqual(previousOwner)
          const successor = {
            ...previousOwner,
            attemptId: successorId,
            generation: previousOwner.generation + 1,
            candidate: { snapshot: successorSnapshot, deny_present: true },
          }
          await write({ version: 2, committed: predecessor, pending: successor }, successor.generation)
        })
        return observed ?? read(id, organizationId)
      }
      try {
        await enrollV0('fixture')
        completeCreatePeer = async (path, command, response) => {
          expect(path).toBe(`/v1/boxes/${box.id}/network/outbound/complete/replace-control`)
          requests.push(command.operation)
          if (command.operation === 'prepare') {
            expect(command.previous).toEqual(predecessor)
            response.end(
              JSON.stringify({
                outcome: 'prepared',
                candidate: { snapshot: { ...complete, revision: command.revision }, deny_present: true },
              }),
            )
          } else if (command.operation === 'apply') {
            jest.spyOn(store, 'read').mockImplementationOnce(takeOverAtReadback)
            response.destroy()
          } else {
            response.writeHead(500).end()
          }
        }

        await expect(ownedCoordinator.replace(box.id, org, complete.policy)).rejects.toMatchObject({ status: 503 })
        expect(requests).toEqual(['prepare', 'apply'])
        const durable = await primaryStore.read(box.id, org)
        expect(durable.completeOutboundGeneration).toBe(2)
        expect(durable.completeOutboundControl).toMatchObject({
          committed: predecessor,
          pending: { attemptId: successorId, candidate: { snapshot: successorSnapshot } },
        })
        expect(durable.completeOutboundControl?.pending).not.toHaveProperty('restorationRevision')
        await expect(ownedCoordinator.replace(box.id, org, complete.policy)).rejects.toMatchObject({ status: 409 })
        expect(requests).toEqual(['prepare', 'apply'])
      } finally {
        await primary.query('DELETE FROM complete_outbound_runner_enrollment WHERE runner_id = $1', [runner.id])
      }
    },
  )

  it.each(['cancelled', 'lost', 'wrong admission', 'restored', 'restore lost'] as const)(
    'preserves the durable state for an owned apply with a %s outcome',
    async (outcome) => {
      const ownedCoordinator = new CompleteOutboundCoordinator(store)
      const old = persistedCompleteOutbound(await store.read(box.id, org))!
      const requests: string[] = []
      const shouldRestore = outcome === 'restored' || outcome === 'restore lost'
      let proposed: CompleteOutboundSnapshot | undefined
      let restored: CompleteOutboundSnapshot | undefined
      try {
        await enrollV0('fixture')
        completeCreatePeer = async (_path, command, response) => {
          requests.push(command.operation)
          if (command.operation === 'prepare') {
            proposed = { ...complete, revision: command.revision }
            response.end(JSON.stringify({ outcome: 'prepared', candidate: { snapshot: proposed, deny_present: true } }))
          } else if (command.operation === 'apply' && (outcome === 'lost' || shouldRestore)) {
            response.destroy()
          } else if (outcome === 'cancelled' && ['apply', 'cancel'].includes(command.operation)) {
            response.end(JSON.stringify({ outcome: 'cancelled' }))
          } else if (outcome === 'wrong admission' && ['apply', 'reconcile'].includes(command.operation)) {
            response.end(JSON.stringify({ outcome: 'applied', snapshot: { ...proposed, admission: 'legacy' } }))
          } else if (shouldRestore && command.operation === 'reconcile') {
            response.end(JSON.stringify({ outcome: 'applied', snapshot: proposed }))
          } else if (shouldRestore && command.operation === 'restore') {
            expect(command.revision).not.toBe(proposed?.revision)
            expect(command.revision).not.toBe(old.revision)
            const current = await new OutboundPolicyStore(primary).read(box.id, org)
            expect(current.completeOutboundControl?.pending).toMatchObject({
              restorationRevision: command.revision,
            })
            restored = { ...old, revision: command.revision }
            if (outcome === 'restore lost') response.destroy()
            else response.end(JSON.stringify({ outcome: 'restored', snapshot: restored }))
          } else if (outcome === 'restored' && command.operation === 'finalize') {
            response.end(JSON.stringify({ outcome: 'finalized', snapshot: restored }))
          } else if (['cancel', 'reconcile'].includes(command.operation)) {
            response.end(JSON.stringify({ outcome: 'pending' }))
          } else {
            response.writeHead(500).end()
          }
        }

        await expect(ownedCoordinator.replace(box.id, org, complete.policy)).rejects.toMatchObject({
          status: outcome === 'cancelled' ? 409 : 503,
        })
        const durable = await store.read(box.id, org)
        expect(persistedCompleteOutbound(durable)).toEqual(outcome === 'restored' ? restored : old)
        if (outcome === 'cancelled') {
          expect(requests).toEqual(['prepare', 'apply', 'cancel'])
          expect(durable.completeOutboundControl).toBeNull()
        } else if (outcome === 'restored') {
          expect(requests).toEqual(['prepare', 'apply', 'cancel', 'reconcile', 'restore', 'finalize'])
          expect(durable.completeOutboundControl?.pending).toBeUndefined()
        } else if (outcome === 'restore lost') {
          expect(requests).toEqual(['prepare', 'apply', 'cancel', 'reconcile', 'restore'])
          expect(durable.completeOutboundControl?.pending).toMatchObject({
            candidate: { snapshot: proposed },
            restorationRevision: restored?.revision,
          })
        } else {
          expect(requests).toEqual(['prepare', 'apply', 'cancel', 'reconcile'])
          expect(durable.completeOutboundControl?.pending).toMatchObject({ candidate: { snapshot: proposed } })
        }
      } finally {
        await primary.query('DELETE FROM complete_outbound_runner_enrollment WHERE runner_id = $1', [runner.id])
      }
    },
  )

  it('keeps the hosted deny on omission and publishes an explicit empty deny after apply', async () => {
    const ownedCoordinator = new CompleteOutboundCoordinator(store)
    const predecessor = {
      ...complete,
      revision: 'active-deny',
      policy: { ...complete.policy, deny_net: ['192.0.2.0/24:443'] },
    }
    const requests: string[] = []
    try {
      await enrollV0('fixture')
      await primary.getRepository(Box).update(box.id, {
        completeOutboundControl: { version: 2, committed: predecessor },
      })
      completeCreatePeer = async (_path, command, response) => {
        requests.push(command.operation)
        switch (command.operation) {
          case 'prepare':
            expect(command.previous).toEqual(predecessor)
            if (!Object.hasOwn(command.policy, 'deny_net')) {
              response.writeHead(400).end(JSON.stringify({ error: { code: 'invalid_argument' } }))
              break
            }
            expect(command.policy.deny_net).toEqual([])
            response.end(
              JSON.stringify({
                outcome: 'prepared',
                candidate: { snapshot: { ...complete, revision: command.revision }, deny_present: true },
              }),
            )
            break
          case 'apply':
            expect(command.attempt.candidate.deny_present).toBe(true)
            response.end(JSON.stringify({ outcome: 'applied', snapshot: command.attempt.candidate.snapshot }))
            break
          case 'finalize':
            response.end(JSON.stringify({ outcome: 'finalized', snapshot: command.attempt.candidate.snapshot }))
            break
          default:
            response.writeHead(500).end()
        }
      }
      await expect(ownedCoordinator.replace(box.id, org, { mode: 'enabled', allow_net: [] })).rejects.toMatchObject({
        status: 400,
        response: expect.objectContaining({ code: 'invalid_argument' }),
      })
      expect(requests).toEqual(['prepare'])
      expect(persistedCompleteOutbound(await store.read(box.id, org))).toEqual(predecessor)
      const cleared = await ownedCoordinator.replace(box.id, org, complete.policy)
      expect(requests).toEqual(['prepare', 'prepare', 'apply', 'finalize'])
      expect(cleared.revision).not.toBe(predecessor.revision)
      expect(cleared.admission).toBe('extended_ipv4')
      expect(cleared.policy.deny_net).toEqual([])
      const durable = await store.read(box.id, org)
      expect(persistedCompleteOutbound(durable)).toEqual(cleared)
      expect(durable.completeOutboundControl?.pending).toBeUndefined()
    } finally {
      await primary.query('DELETE FROM complete_outbound_runner_enrollment WHERE runner_id = $1', [runner.id])
    }
  })

  it.each(['reserve', 'publish'] as const)(
    'cancels an executing outbound UPDATE when it tries to %s',
    async (phase) => {
      if (phase === 'publish') await store.locked(box.id, org, ({ write }) => write(reserved))
      await primary.query(`CREATE FUNCTION "${schema}".stall_outbound_update() RETURNS trigger AS $$
      BEGIN PERFORM pg_sleep(7); RETURN NEW; END;
      $$ LANGUAGE plpgsql`)
      await primary.query(`CREATE TRIGGER stall_outbound_update BEFORE UPDATE OF "outboundControl"
      ON "${schema}"."box" FOR EACH ROW EXECUTE FUNCTION "${schema}".stall_outbound_update()`)
      try {
        await expect(
          store.locked(box.id, org, ({ write }) =>
            phase === 'reserve' ? write(reserved) : write({ version: 1, revision: candidate.revision }, candidate),
          ),
        ).rejects.toMatchObject({ driverError: { code: '57014' } })
        const verified = await new OutboundPolicyStore(primary).locked(box.id, org, async ({ box: locked }) =>
          outboundRecord(locked),
        )
        expect(verified).toEqual(phase === 'reserve' ? { version: 1, revision: 'initial' } : reserved)
      } finally {
        await primary.query(`DROP TRIGGER stall_outbound_update ON "${schema}"."box"`)
        await primary.query(`DROP FUNCTION "${schema}".stall_outbound_update()`)
      }
    },
    15000,
  )

  it('publishes the monotonic timestamp from the committed guarded replacement', async () => {
    const floor = new Date(Date.now() + 60_000)
    await primary.getRepository(Box).update(box.id, { updatedAt: floor })
    const cache = { invalidateAndWait: jest.fn().mockResolvedValue(undefined), invalidateOrgId: jest.fn() }
    const repository = new BoxRepository(primary, { emit: jest.fn() } as never, cache as never)
    const result = await repository.replaceOutbound(box.id, org, candidate.policy, control)
    expect(writes).toHaveLength(1)
    expect(persistedOutbound(result)).toEqual(live)
    const committed = await readBox()
    expect(persistedOutbound(committed)).toEqual(live)
    expect(committed.updatedAt.getTime()).toBeGreaterThan(floor.getTime())
    expect(result.updatedAt).toEqual(committed.updatedAt)
    expect(cache.invalidateAndWait).toHaveBeenCalledWith(expect.objectContaining({ updatedAt: committed.updatedAt }))
  })

  it('waits for lookup invalidation after committing an outbound replacement', async () => {
    let startInvalidation!: () => void
    let finishInvalidation!: () => void
    const invalidationStarted = new Promise<void>((resolve) => {
      startInvalidation = resolve
    })
    const invalidationFinished = new Promise<void>((resolve) => {
      finishInvalidation = resolve
    })
    const cache = {
      invalidateAndWait: jest.fn(async () => {
        startInvalidation()
        await invalidationFinished
      }),
    }
    const repository = new BoxRepository(primary, { emit: jest.fn() } as never, cache as never)
    let responded = false
    const replacement = repository.replaceOutbound(box.id, org, candidate.policy, control).then((result) => {
      responded = true
      return result
    })

    try {
      await Promise.race([invalidationStarted, replacement])
      expect(persistedOutbound(await readBox()).policy).toEqual(candidate.policy)
      expect(responded).toBe(false)
    } finally {
      finishInvalidation()
      await replacement
    }
  })

  it('invalidates cached lookups for a reconciliation even when the next write fails', async () => {
    const cache = { invalidateAndWait: jest.fn().mockResolvedValue(undefined), invalidateOrgId: jest.fn() }
    const repository = new BoxRepository(transport, { emit: jest.fn() } as never, cache as never)
    await store.locked(box.id, org, ({ write }) => write(reserved))
    live = candidate
    onApply = async () => {
      throw new Error('Fixture refused successor')
    }

    await expect(repository.replaceOutbound(box.id, org, { mode: 'enabled', allow_net: [] }, control)).rejects.toThrow()

    expect(persistedOutbound(await readBox())).toEqual(candidate)
    expect(cache.invalidateAndWait).toHaveBeenCalledWith(expect.objectContaining({ id: box.id, organizationId: org }))
  })

  it.each(['before', 'after'] as const)('invalidates lookup again after resolving a %s-COMMIT cut', async (cut) => {
    const cache = { invalidateAndWait: jest.fn().mockResolvedValue(undefined), invalidateOrgId: jest.fn() }
    const repository = new BoxRepository(transport, { emit: jest.fn() } as never, cache as never)
    onApply = async () => proxy.arm(cut)

    const update = repository.replaceOutbound(box.id, org, candidate.policy, control)
    if (cut === 'before') await expect(update).rejects.toBeInstanceOf(OutboundCommitUnknown)
    else await expect(update).resolves.toMatchObject({ outboundEnabled: false })

    expect(writes).toHaveLength(1)
    expect(persistedOutbound(await readBox()).revision).toBe(cut === 'before' ? 'initial' : live.revision)
    expect(cache.invalidateAndWait).toHaveBeenCalledTimes(1)
  })

  it('evicts again after a resolved readback even when its COMMIT stalls', async () => {
    const cache = { invalidateAndWait: jest.fn().mockResolvedValue(undefined), invalidateOrgId: jest.fn() }
    const repository = new BoxRepository(transport, { emit: jest.fn() } as never, cache as never)
    const recovery = transport.createQueryRunner('master')
    const commit = recovery.commitTransaction.bind(recovery)
    const release = recovery.release.bind(recovery)
    const stalls = proxy.stalls
    let markReleased: () => void
    const released = new Promise<void>((resolve) => {
      markReleased = resolve
    })
    jest.spyOn(recovery, 'commitTransaction').mockImplementationOnce(async () => {
      proxy.stallNext('COMMIT')
      await commit()
    })
    jest.spyOn(recovery, 'release').mockImplementationOnce(async () => {
      await release()
      markReleased()
    })
    onApply = async () => {
      proxy.arm('after')
      jest.spyOn(transport, 'createQueryRunner').mockReturnValueOnce(recovery)
    }

    const result = repository.replaceOutbound(box.id, org, candidate.policy, control).catch((error) => error)
    const timer = new AbortController()
    try {
      const outcome = await Promise.race([result, delay(8000, null, { signal: timer.signal })])
      proxy.closeStalls()
      await released
      await result

      expect(proxy.stalls).toBe(stalls + 1)
      expect(writes).toHaveLength(1)
      expect(persistedOutbound(await readBox())).toEqual(live)
      expect(cache.invalidateAndWait).toHaveBeenCalledWith(
        expect.objectContaining({ updatedAt: (await readBox()).updatedAt }),
      )
      expect(cache.invalidateAndWait).toHaveBeenCalledTimes(1)
      expect(outcome).toMatchObject({ status: 503 })
    } finally {
      timer.abort()
    }
  }, 15000)

  it('leaves the row unlocked during initial status and rejects an intervening stop', async () => {
    let release: () => void
    let entered: () => void
    const holdStatus = new Promise<void>((resolve) => {
      release = resolve
    })
    const statusRequested = new Promise<void>((resolve) => {
      entered = resolve
    })
    beforeStatus = async () => {
      entered()
      await holdStatus
    }
    const result = coordinator.replace(box.id, org, candidate.policy).catch((error) => error)
    try {
      await statusRequested
      await primary.transaction(async (manager) => {
        await manager.query("SET LOCAL lock_timeout = '500ms'")
        await manager.update(Box, box.id, { desiredState: BoxDesiredState.STOPPED })
      })
    } finally {
      release()
      await result
    }
    expect(await result).toMatchObject({ status: 409 })
    expect(writes).toHaveLength(0)
    expect(outboundRecord(await readBox()).pending).toBeUndefined()
  })

  it('retries a changed reservation observation only once', async () => {
    let observations = 0
    beforeStatus = async () => {
      observations++
      await primary.transaction(async (manager) => {
        await manager.query("SET LOCAL lock_timeout = '500ms'")
        await manager.update(Box, box.id, {
          outboundControl: { version: 1, revision: 'initial', handoffRunnerId: randomUUID() },
        })
      })
    }

    await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toMatchObject({ status: 409 })
    expect(observations).toBe(2)
    expect(writes).toHaveLength(0)
    expect(outboundRecord(await readBox()).pending).toBeUndefined()
  })

  it('retains the reservation when the guarded status read stalls', async () => {
    await store.locked(box.id, org, ({ write }) => write(reserved))
    live = candidate
    let observations = 0
    let release: () => void
    const blocked = new Promise<void>((resolve) => {
      release = resolve
    })
    beforeStatus = async () => {
      if (++observations === 2) await blocked
    }

    const result = coordinator.replace(box.id, org, candidate.policy).catch((error) => error)
    const timer = new AbortController()
    try {
      expect(await Promise.race([result, delay(3000, null, { signal: timer.signal })])).toMatchObject({ status: 503 })
      expect(writes).toHaveLength(0)
      expect(outboundRecord(await readBox())).toEqual(reserved)
    } finally {
      timer.abort()
      release()
      await result
    }
  })

  it('uses a guarded status that arrives after the old quarter-second deadline', async () => {
    await store.locked(box.id, org, ({ write }) => write(reserved))
    live = candidate
    let observations = 0
    beforeStatus = async () => {
      if (++observations === 2) await delay(400)
    }
    const requested = { mode: 'enabled' as const, allow_net: ['next.example'] }
    const result = await coordinator.replace(box.id, org, requested)

    expect(persistedOutbound(result).policy).toEqual(requested)
    expect(writes).toHaveLength(1)
    expect(writes[0].expected).toBe(`"${candidate.revision}"`)
  })

  it('looks up the Runner through the Box transaction with a one-connection pool', async () => {
    const assignedRunner = new Runner({
      region: 'local',
      name: randomUUID(),
      apiKey: runner.apiKey,
      apiUrl: runner.apiUrl!,
      apiVersion: '0',
    })
    await primary.getRepository(Runner).insert(assignedRunner)
    await primary.getRepository(Box).update(box.id, { runnerId: assignedRunner.id })

    const { options } = transport
    if (options.type !== 'postgres') throw new Error('Expected the PostgreSQL test transport')
    const singleConnection = await new DataSource({ ...options, poolSize: 1 }).initialize()
    try {
      const cache = { invalidateAndWait: jest.fn().mockResolvedValue(undefined), invalidateOrgId: jest.fn() }
      const repository = new BoxRepository(singleConnection, { emit: jest.fn() } as never, cache as never)
      const runnerService = Object.create(RunnerService.prototype) as RunnerService
      Object.assign(runnerService, { runnerRepository: singleConnection.getRepository(Runner) })
      const service = Object.create(BoxService.prototype) as BoxService
      Object.assign(service, { boxRepository: repository, runnerService })
      jest.spyOn(service, 'findOneByIdOrName').mockResolvedValue(box)

      const result = await service.setOutboundNetwork(box.id, candidate.policy, org)

      expect(writes).toHaveLength(1)
      expect(persistedOutbound(result)).toEqual(live)
    } finally {
      await singleConnection.destroy()
    }
  })

  it('releases the only PostgreSQL connection after a complete outbound COMMIT stalls', async () => {
    const { options } = transport
    if (options.type !== 'postgres') throw new Error('Expected the PostgreSQL test transport')
    const singleConnection = await new DataSource({ ...options, poolSize: 1 }).initialize()
    const store = new OutboundPolicyStore(singleConnection)
    const [{ pid }] = await singleConnection.query('SELECT pg_backend_pid() AS pid')
    const stalls = proxy.stalls
    const timer = new AbortController()
    const replacement = store
      .lockedComplete(box.id, org, false, async ({ write }) => {
        await write({ version: 2, committed: complete })
        proxy.stallNext('COMMIT')
      })
      .catch((error: unknown) => error)
    try {
      const result = await Promise.race([replacement, delay(7500, null, { signal: timer.signal })])
      expect(proxy.stalls).toBe(stalls + 1)
      expect(result).toBeInstanceOf(OutboundCommitUnknown)
      expect((result as Error).cause).toMatchObject({ status: 503 })
      const [fresh] = await singleConnection.query('SELECT pg_backend_pid() AS pid')
      expect(fresh.pid).not.toBe(pid)
      const persisted = await store.read(box.id, org)
      expect(persisted.completeOutboundControl).toBeNull()
    } finally {
      timer.abort()
      proxy.closeStalls()
      await replacement
      await singleConnection.destroy()
    }
  }, 15000)

  it('reads the committed Cloud snapshot and reports uncertain without a Runner', async () => {
    const repository = new BoxRepository(primary, { emit: jest.fn() } as never, {} as never)
    await expect(repository.readOutbound(box.id, org)).resolves.toMatchObject({
      revision: 'initial',
      policy_type: 'legacy',
    })
    const result = await repository.replaceOutbound(box.id, org, candidate.policy, control)
    expect(persistedOutbound(result)).toEqual(live)
    expect((await readCloudStatus()).application_state).toBe('confirmed')
    await primary.getRepository(Box).update(box.id, { state: BoxState.STOPPED, runnerId: null })
    await expect(readCloudStatus()).resolves.toMatchObject({
      persisted: { policy_type: 'legacy', revision: live.revision },
      runtime_persisted: null,
      observed: null,
      application_state: 'uncertain',
    })
    await expect(repository.readOutbound(box.id, randomUUID())).rejects.toThrow('Box not found')
  })

  it('preserves confirmed policy and revision through real lifecycle updates using a stale entity', async () => {
    const cache = { invalidateAndWait: jest.fn().mockResolvedValue(undefined), invalidateOrgId: jest.fn() }
    const repository = new BoxRepository(primary, { emit: jest.fn() } as never, cache as never)
    const stale = await repository.findOneBy({ id: box.id })
    expect(stale.outboundControl).toBeUndefined()
    await coordinator.replace(box.id, org, candidate.policy)
    const confirmed = structuredClone(live)
    await repository.update(box.id, { entity: stale, updateData: { errorReason: 'lifecycle observation' } })
    await repository.updateWhere(box.id, {
      updateData: { errorReason: 'locked lifecycle observation' },
      whereCondition: { organizationId: org },
    })
    const durable = await readBox()
    expect(durable.errorReason).toBe('locked lifecycle observation')
    expect(persistedOutbound(durable)).toEqual(confirmed)
    expect(outboundRecord(durable)).toEqual({ version: 1, revision: confirmed.revision })
    expect((await readCloudStatus()).application_state).toBe('confirmed')
    expect(writes).toHaveLength(1)
  })

  it.each([
    ['stopped', { state: BoxState.STOPPED }],
    ['stopping', { desiredState: BoxDesiredState.STOPPED }],
    ['unassigned', { runnerId: null }],
    ['transitioning', { pending: true }],
  ])('refuses a %s Box before contacting Runner', async (_name, patch) => {
    await primary.getRepository(Box).update(box.id, patch)
    await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow('running box')
    expect(writes).toHaveLength(0)
    expect(outboundRecord(await readBox()).pending).toBeUndefined()
  })

  it.each(['before', 'after'] as const)(
    'recovers a %s-COMMIT reservation cut without unchecked dispatch',
    async (fault) => {
      proxy.arm(fault)
      if (fault === 'before') {
        await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow(
          'reservation was not confirmed',
        )
        expect(writes).toHaveLength(0)
        expect(outboundRecord(await readBox()).pending).toBeUndefined()
      } else {
        const result = await coordinator.replace(box.id, org, candidate.policy)
        expect(writes).toHaveLength(1)
        expect(persistedOutbound(result)).toEqual(live)
      }
    },
  )

  it.each(['before', 'after'] as const)(
    'reconnects before deciding compensation after a %s-COMMIT finalization cut',
    async (fault) => {
      runtimeBoot = 'publication-boot'
      onApply = async () => {
        if (writes.length === 1) proxy.arm(fault)
      }
      if (fault === 'after') {
        const result = await coordinator.replace(box.id, org, candidate.policy)
        expect(persistedOutbound(result)).toEqual(live)
        expect(writes).toHaveLength(1)
      } else {
        await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toBeInstanceOf(OutboundCommitUnknown)
        expect(writes).toHaveLength(2)
        const [applied, restored] = writes
        expect(restored.expected).toBe(`"${applied.candidate.revision}"`)
        expect(restored.candidate.revision).not.toBe('initial')
        expect(restored.candidate.revision).not.toBe(applied.candidate.revision)
        expect(restored.candidate.policy).toEqual({ mode: 'enabled', allow_net: [] })
        expect(persistedOutbound(await readBox())).toEqual(restored.candidate)
      }
    },
  )

  it('preserves pending after coordinator loss, then fences a delayed old request', async () => {
    await store.locked(box.id, org, ({ write }) => write(reserved))
    expect(outboundRecord(await readBox())).toEqual(reserved)
    expect(await readCloudStatus()).toMatchObject({
      application_state: 'pending',
      pending_revision: candidate.revision,
    })
    expect(outboundRecord(await store.read(box.id, org))).toEqual(reserved)
    expect(writes).toHaveLength(0)
    await coordinator.replace(box.id, org, { mode: 'enabled', allow_net: ['example.com'] })
    const winner = structuredClone(live)
    const runner = {
      apiUrl: `http://127.0.0.1:${(http.address() as AddressInfo).port}`,
      apiKey: 'synthetic-secret',
    } as Runner
    expect(await new RunnerOutboundControl(runner, box.id).replace('initial', candidate)).toBe('precondition_failed')
    expect(live).toEqual(winner)
  })

  it('reconciles an ACK-before-persistence crash before dispatching a successor', async () => {
    await store.locked(box.id, org, ({ write }) => write(reserved))
    live = candidate
    expect((await readCloudStatus()).application_state).toBe('pending')
    onApply = async () => {
      expect(persistedOutbound(await readBox())).toEqual(candidate)
    }

    const result = await coordinator.replace(box.id, org, { mode: 'enabled', allow_net: [] })

    expect(writes).toHaveLength(1)
    expect(writes[0].expected).toBe(`"${candidate.revision}"`)
    expect(persistedOutbound(result)).toEqual(live)
    expect(outboundRecord(await readBox()).pending).toBeUndefined()
  })

  it('recovers an earlier confirmed candidate after a successor fails before applying', async () => {
    await store.locked(box.id, org, ({ write }) => write(reserved))
    onApply = async () => {
      throw new Error('Fixture refused successor')
    }
    await expect(coordinator.replace(box.id, org, { mode: 'enabled', allow_net: ['example.com'] })).rejects.toThrow()

    live = candidate
    onApply = async () => {
      expect(persistedOutbound(await readBox())).toEqual(candidate)
    }
    const result = await coordinator.replace(box.id, org, { mode: 'enabled', allow_net: [] })

    expect(writes).toHaveLength(2)
    expect(writes[1].expected).toBe(`"${candidate.revision}"`)
    expect(persistedOutbound(result)).toEqual(live)
    expect(outboundRecord(await readBox()).pending).toBeUndefined()
  })

  it('retires a CAS refusal without discarding the earlier candidate that won', async () => {
    await store.locked(box.id, org, ({ write }) => write(reserved))
    beforeCompare = () => {
      live = candidate
    }

    await expect(
      coordinator.replace(box.id, org, { mode: 'enabled', allow_net: ['example.com'] }),
    ).rejects.toMatchObject({ status: 409 })

    expect(writes).toHaveLength(1)
    expect(writes[0].expected).toBe('"initial"')
    expect(outboundRecord(await readBox())).toEqual(reserved)
  })

  it('allows a complete replacement on the current Runner after a move with old intent', async () => {
    await store.locked(box.id, org, ({ write }) => write(reserved))
    const targetRunner = randomUUID()
    await primary.transaction((manager) => bindImportedOutboundOwner(manager, box.id, targetRunner))
    const moved = await readBox()
    expect(outboundRecord(moved)).toMatchObject({ pending: reserved.pending, handoffRunnerId: targetRunner })

    const result = await coordinator.replace(box.id, org, { mode: 'enabled', allow_net: ['example.com'] })

    expect(result.runnerId).toBe(targetRunner)
    expect(persistedOutbound(result)).toEqual(live)
    expect(outboundRecord(await readBox())).toEqual({ version: 1, revision: live.revision })
    expect(writes).toHaveLength(1)
  })

  it('records the target binding when a legacy Box has no outbound control record', async () => {
    await primary.getRepository(Box).update(box.id, { outboundControl: null })
    const targetRunner = randomUUID()

    await primary.transaction((manager) => bindImportedOutboundOwner(manager, box.id, targetRunner))

    const moved = await readBox()
    expect(moved.runnerId).toBe(targetRunner)
    expect(outboundRecord(moved)).toEqual({ version: 1, revision: 'initial', handoffRunnerId: targetRunner })
  })

  it('retains a full source reservation history until the target confirms its replacement', async () => {
    const earlier = Array.from({ length: 15 }, (_, index) => ({
      ...reserved.pending,
      candidate: { ...candidate, revision: `source-${index}` },
    }))
    await store.locked(box.id, org, ({ write }) => write({ ...reserved, earlier }))
    const targetRunner = randomUUID()
    await primary.transaction((manager) => bindImportedOutboundOwner(manager, box.id, targetRunner))
    runtimeBoot = 'target-boot'
    const beforeTargetConfirmation: ReturnType<typeof outboundRecord>[] = []
    onApply = async () => {
      beforeTargetConfirmation.push(outboundRecord(await readBox()))
    }

    const result = await coordinator.replace(box.id, org, { mode: 'enabled', allow_net: ['example.com'] })

    expect(beforeTargetConfirmation[0]).toMatchObject({
      handoffRunnerId: targetRunner,
      earlier: [...earlier, reserved.pending],
      pending: { runnerId: targetRunner, bootId: runtimeBoot },
    })
    expect(recoveryDispatches).toEqual(['target-boot', 'target-boot'])
    expect(writes[0].candidate.policy).toEqual({ mode: 'enabled', allow_net: [] })
    expect(writes[1].expected).toBe(`"${writes[0].candidate.revision}"`)
    expect(persistedOutbound(result)).toEqual(live)
    expect(outboundRecord(await readBox())).toEqual({ version: 1, revision: live.revision })
  })

  it('reconciles a restoration overflow on a confirmed handoff target with fenced source attempts', async () => {
    const earlier = Array.from({ length: 16 }, (_, index) => ({
      ...reserved.pending,
      bootId: 'source-boot',
      candidate: { ...candidate, revision: `source-${index}` },
    }))
    const restoration = {
      ...reserved.pending,
      bootId: 'source-boot',
      expected: earlier[15].candidate.revision,
      candidate: { revision: 'restore-source', policy: live.policy },
    }
    await store.locked(box.id, org, ({ write }) => write({ ...reserved, version: 2, earlier, pending: restoration }))
    const target = randomUUID()
    await primary.transaction((manager) => bindImportedOutboundOwner(manager, box.id, target))
    runtimeBoot = 'target-boot'
    const requested = { mode: 'enabled' as const, allow_net: ['requested.example'] }
    const before = outboundRecord(await readBox())
    runtimePhase = 'uncertain'
    await expect(coordinator.replace(box.id, org, requested)).rejects.toMatchObject({ status: 409 })
    expect(outboundRecord(await readBox())).toEqual(before)
    expect(writes).toHaveLength(0)

    runtimePhase = 'confirmed'
    const reachable = {
      ...before,
      earlier: [{ ...earlier[0], runnerId: target, bootId: runtimeBoot }, ...earlier.slice(1)],
    }
    await store.locked(box.id, org, ({ write }) => write(reachable))
    await expect(coordinator.replace(box.id, org, requested)).rejects.toMatchObject({ status: 409 })
    expect(outboundRecord(await readBox())).toEqual(reachable)
    expect(writes).toHaveLength(0)
    await store.locked(box.id, org, ({ write }) => write(before))

    const reservations: ReturnType<typeof outboundRecord>[] = []
    onApply = async () => {
      reservations.push(outboundRecord(await readBox()))
    }
    await coordinator.replace(box.id, org, requested)

    expect(writes).toHaveLength(2)
    expect(writes[0]).toMatchObject({
      expected: '"initial"',
      candidate: { policy: restoration.candidate.policy },
    })
    expect(reservations[0]).toMatchObject({
      version: 1,
      earlier,
      pending: { runnerId: target, bootId: runtimeBoot, candidate: writes[0].candidate },
    })
    expect(writes[1]).toMatchObject({ expected: `"${writes[0].candidate.revision}"`, candidate: { policy: requested } })
    expect(outboundRecord(await readBox())).toEqual({ version: 1, revision: live.revision })
    expect(persistedOutbound(await readBox()).policy).toEqual(requested)
  })

  it.each(['undelivered', 'already confirmed'] as const)(
    'settles a same-boot overflow that is %s without writing the normalized policy again',
    async (state) => {
      runtimeBoot = 'restoration-boot'
      const earlier = Array.from({ length: 16 }, (_, index) => ({
        ...reserved.pending,
        bootId: runtimeBoot,
        candidate: { ...candidate, revision: `source-${index}` },
      }))
      const predecessor = earlier[15].candidate
      const restoration = {
        ...reserved.pending,
        expected: predecessor.revision,
        bootId: runtimeBoot,
        candidate: {
          revision: 'saved-restoration',
          policy: { mode: 'enabled' as const, allow_net: ['192.0.2.0/0024'] },
        },
      }
      await store.locked(box.id, org, ({ write }) => write({ ...reserved, version: 2, earlier, pending: restoration }))
      live = state === 'undelivered' ? predecessor : restoration.candidate
      const requested = { mode: 'enabled' as const, allow_net: ['192.0.2.0/24'] }

      const result = await coordinator.replace(box.id, org, requested)

      expect(persistedOutbound(result)).toEqual(restoration.candidate)
      expect(outboundRecord(await readBox())).toEqual({ version: 1, revision: restoration.candidate.revision })
      expect(writes).toEqual(
        state === 'undelivered' ? [{ expected: `"${predecessor.revision}"`, candidate: restoration.candidate }] : [],
      )
    },
  )

  it('preserves the fenced handoff if an imported policy cannot fit in a Runner write', async () => {
    const targetRunner = randomUUID()
    const policy = { mode: 'enabled' as const, allow_net: [`192.0.2.0/${'0'.repeat(64 * 1024)}24`] }
    const previous = { revision: 'source-before-import', policy }
    await store.locked(box.id, org, ({ write }) => write({ version: 1, revision: previous.revision }, previous))
    await primary.transaction((manager) => bindImportedOutboundOwner(manager, box.id, targetRunner))
    runtimeBoot = 'target-boot'
    live = { revision: 'initial', policy }
    const before = outboundRecord(await readBox())
    await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toMatchObject({ status: 409 })
    const durable = await readBox()
    expect(durable.runnerId).toBe(targetRunner)
    expect(outboundRecord(durable)).toEqual(before)
    expect(writes).toHaveLength(0)
  })

  it.each([
    ['a prior Runner after a second move', 'initial', true],
    ['the old boot before dispatch', 'initial', false],
    ['the old boot after compensation', 'restored-after-compensation', false],
  ] as const)('reuses the handoff overflow slot from %s', async (_scenario, revision, priorRunner) => {
    const targetRunner = randomUUID()
    const earlier = Array.from({ length: 16 }, (_, index) => ({
      ...reserved.pending,
      candidate: { ...candidate, revision: `source-${index}` },
    }))
    const importedPolicy = { mode: 'enabled' as const, allow_net: ['imported.example'] }
    const overflow = {
      expected: 'initial',
      candidate: { revision: 'adoption-before-reboot', policy: importedPolicy },
      runnerId: priorRunner ? randomUUID() : targetRunner,
      bootId: 'target-before-reboot',
    }
    await primary.transaction((manager) => bindImportedOutboundOwner(manager, box.id, targetRunner))
    await store.locked(box.id, org, ({ box: moved, write }) =>
      write({ ...outboundRecord(moved), earlier, pending: overflow }),
    )
    runtimeBoot = 'target-after-reboot'
    live = { revision, policy: importedPolicy }

    const outbound = await control(await readBox())
    await expect(outbound.recover(overflow.bootId, overflow.expected, overflow.candidate)).resolves.toBe(
      'precondition_failed',
    )
    expect(writes).toHaveLength(0)
    recoveryDispatches.length = 0

    const retained = outboundRecord(await readBox())
    runtimePhase = 'uncertain'
    const requested = { mode: 'enabled' as const, allow_net: ['requested.example'] }
    const status = await coordinator.replace(box.id, org, requested).then(
      () => 200,
      (error) => error.status,
    )
    expect(status).toBe(409)
    expect(outboundRecord(await readBox())).toEqual(retained)
    expect(writes).toHaveLength(0)
    runtimePhase = 'confirmed'

    const reservations: ReturnType<typeof outboundRecord>[] = []
    onApply = async () => {
      reservations.push(outboundRecord(await readBox()))
    }
    const result = await coordinator.replace(box.id, org, requested)

    expect(writes).toHaveLength(2)
    expect(writes[0]).toMatchObject({ expected: `"${revision}"`, candidate: { policy: importedPolicy } })
    expect(writes[0].candidate.revision).not.toBe(overflow.candidate.revision)
    expect(reservations[0]).toMatchObject({
      earlier,
      pending: { runnerId: targetRunner, bootId: runtimeBoot, candidate: writes[0].candidate },
    })
    expect(writes[1]).toMatchObject({
      expected: `"${writes[0].candidate.revision}"`,
      candidate: { policy: requested },
    })
    expect(recoveryDispatches).toEqual([runtimeBoot, runtimeBoot])
    expect(persistedOutbound(result)).toEqual(live)
    expect(persistedOutbound(await readBox()).policy).toEqual(requested)
  })

  it.each([
    ['old boot', 'first-a-boot', true],
    ['current boot', 'returned-a-boot', false],
    ['unknown boot', undefined, false],
  ] as const)('checks %s before reusing the overflow slot on a return move', async (_label, firstBoot, canRecover) => {
    const otherRunner = randomUUID()
    const oldOwner = Array.from({ length: 16 }, (_, index) => ({
      ...reserved.pending,
      ...(index === 0 ? { bootId: firstBoot } : { bootId: 'first-a-boot' }),
      candidate: { ...candidate, revision: `prior-a-${index}` },
    }))
    const importedPolicy = { mode: 'enabled' as const, allow_net: ['imported.example'] }
    const overflow = {
      expected: 'initial',
      candidate: { revision: 'import-on-b', policy: importedPolicy },
      runnerId: otherRunner,
      bootId: 'b-boot',
    }
    await store.locked(box.id, org, ({ write }) =>
      write({ ...reserved, earlier: oldOwner.slice(0, -1), pending: oldOwner[15] }),
    )
    await completeMove(runnerId, otherRunner)
    await store.locked(box.id, org, ({ box: moved, write }) =>
      write({ ...outboundRecord(moved), earlier: oldOwner, pending: overflow }),
    )
    await completeMove(otherRunner, runnerId)
    await primary.getRepository(Box).update(box.id, { state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED })
    runtimeBoot = 'returned-a-boot'
    live = { revision: 'initial', policy: importedPolicy }
    const requested = { mode: 'enabled' as const, allow_net: ['requested.example'] }

    const before = outboundRecord(await readBox())
    if (!canRecover) {
      await expect(coordinator.replace(box.id, org, requested)).rejects.toMatchObject({ status: 409 })
      expect(outboundRecord(await readBox())).toEqual(before)
      expect(writes).toHaveLength(0)
      return
    }

    const outbound = await control(await readBox())
    const stale = oldOwner[1]
    await expect(outbound.recover('first-a-boot', stale.expected, stale.candidate)).resolves.toBe('precondition_failed')
    expect(writes).toHaveLength(0)
    let adoption: ReturnType<typeof outboundRecord> | undefined
    onApply = async () => {
      if (writes.length === 1) adoption = outboundRecord(await readBox())
    }

    const result = await coordinator.replace(box.id, org, requested)

    expect(writes).toHaveLength(2)
    expect(writes[0]).toMatchObject({ expected: '"initial"', candidate: { policy: importedPolicy } })
    expect(adoption).toMatchObject({
      earlier: oldOwner,
      pending: { runnerId, bootId: runtimeBoot, candidate: writes[0].candidate },
    })
    expect(writes[1].expected).toBe(`"${writes[0].candidate.revision}"`)
    expect(persistedOutbound(result).policy).toEqual(requested)
    expect(persistedOutbound(await readBox()).policy).toEqual(requested)
    expect(outboundRecord(await readBox()).pending).toBeUndefined()
  })

  async function completeMove(source: string, target: string): Promise<void> {
    await primary
      .getRepository(Runner)
      .upsert({ id: source, name: source, region: 'local', apiKey: 'synthetic-secret', draining: true }, ['id'])
    await primary.getRepository(Box).update(box.id, { state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED })
    const migrations = primary.getRepository(BoxMigration)
    await migrations.upsert(
      { boxId: box.id, state: BoxMigrationState.PENDING_EXPORT, updatedAt: (await readBox()).updatedAt },
      ['boxId'],
    )
    const receiver = new BoxMigrationJobReceiver(
      primary,
      { unlock: jest.fn() } as never,
      { invalidateAndWait: jest.fn().mockResolvedValue(undefined) } as never,
    )
    const arcPath = `exports/${box.id}`
    const completed = (type: JobType, runnerId: string): Job =>
      new Job({
        type,
        runnerId,
        resourceType: ResourceType.BOX,
        resourceId: box.id,
        payload: JSON.stringify({ arcPath }),
        status: JobStatus.COMPLETED,
      })
    await receiver.handleJobCompletion(completed(JobType.EXPORT_BOX, source))
    expect(await migrations.findOneByOrFail({ boxId: box.id })).toMatchObject({
      state: BoxMigrationState.PENDING_IMPORT,
      arcPath,
    })
    await receiver.handleJobCompletion(completed(JobType.IMPORT_BOX, target))
    expect(await readBox()).toMatchObject({ runnerId: target })
    expect(await migrations.findOneByOrFail({ boxId: box.id })).toMatchObject({
      state: BoxMigrationState.PENDING_DISCARD_EXPORTED,
      runnerId: source,
    })
    await receiver.handleJobCompletion(completed(JobType.DISCARD_EXPORTED_BOX, source))
    expect(await migrations.findOneByOrFail({ boxId: box.id })).toMatchObject({ state: BoxMigrationState.COMPLETED })
  }

  const itWithRedis = process.env.REDIS_HOST ? it : it.skip
  itWithRedis('reads the reconciled policy after invalidating a primed Redis lookup', async () => {
    const redisOptions = {
      host: process.env.REDIS_HOST,
      port: Number(process.env.REDIS_PORT || 6379),
      username: process.env.REDIS_USERNAME || undefined,
      password: process.env.REDIS_PASSWORD || undefined,
    }
    const cached = await new DataSource({
      ...transport.options,
      cache: { type: 'ioredis', options: { ...redisOptions, keyPrefix: 'typeorm:' } },
    }).initialize()
    const redis = new Redis(redisOptions)
    const key = boxLookupCacheKeyById({ id: box.id, organizationId: org })
    try {
      const repository = new BoxRepository(
        cached,
        { emit: jest.fn() } as never,
        new BoxLookupCacheInvalidationService(cached, redis),
      )
      const lookup = () =>
        repository.findOne({
          where: { id: box.id, organizationId: org },
          cache: { id: key, milliseconds: 10_000 },
        })

      expect((await lookup())?.outboundEnabled).toBe(true)
      await store.locked(box.id, org, ({ write }) => write(reserved))
      live = candidate
      onApply = async () => {
        throw new Error('Fixture refused successor')
      }
      await expect(
        repository.replaceOutbound(box.id, org, { mode: 'enabled', allow_net: [] }, control),
      ).rejects.toThrow()
      const deadline = Date.now() + 1000
      let current = await lookup()
      while (current?.outboundEnabled && Date.now() < deadline) {
        await delay(10)
        current = await lookup()
      }
      expect(current?.outboundEnabled).toBe(false)
    } finally {
      redis.disconnect()
      await cached.queryResultCache?.remove([key])
      await cached.destroy()
    }
  })

  async function createHostedOutboundApp(redis?: Redis, userId = randomUUID()) {
    const repository = new BoxRepository(
      transport,
      { emit: jest.fn() } as never,
      { invalidateAndWait: jest.fn().mockResolvedValue(undefined) } as never,
    )
    const service = Object.create(BoxService.prototype) as BoxService
    Object.assign(service, {
      boxRepository: repository,
      runnerService: { findOne: async () => runner },
      onApplicationBootstrap: () => undefined,
    })
    const moduleRef = await Test.createTestingModule({
      controllers: [BoxliteBoxController],
      providers: [
        { provide: BoxService, useValue: service },
        ...(redis ? [BoxRequestReplayService, { provide: getRedisConnectionToken(), useValue: redis }] : []),
      ],
    })
      .useMocker(() => ({}))
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate: (context) => {
          context.switchToHttp().getRequest().user = { organizationId: org, userId }
          return true
        },
      })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .overrideGuard(OrganizationResourceActionGuard)
      .useValue({ canActivate: () => true })
      .compile()
    const app = moduleRef.createNestApplication()
    app.setGlobalPrefix('api')
    app.useGlobalFilters(new AllExceptionsFilter({} as never))
    if (redis) app.useGlobalInterceptors(new RequestReplayInterceptor(moduleRef.get(BoxRequestReplayService)))
    return app
  }

  const numericHostCases = outboundContract.policy_cases.filter(({ id }) => id.startsWith('numeric-host-'))

  it.each(numericHostCases)('rejects $id before reserving an outbound update', async ({ policy }) => {
    const before = outboundRecord(await readBox())
    const app = await createHostedOutboundApp()
    rejectReplacement = true
    const statusReads = jest.fn(async () => undefined)
    beforeStatus = statusReads
    try {
      await app.listen(0, '127.0.0.1')
      const response = await fetch(`${await app.getUrl()}/api/v1/boxes/${box.id}/network/outbound`, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(policy),
      })
      expect(response.status).toBe(400)
      await response.text()
      expect(outboundRecord(await readBox())).toEqual(before)
      expect(statusReads).not.toHaveBeenCalled()
      expect(writes).toHaveLength(0)
    } finally {
      await app.close()
    }
  })

  it.each([{ allow_net: ['*.192.0.2.1:443'] }, { allow_net: [], deny_net: ['1234.0.2.1/32:443'] }])(
    'rejects malformed numeric rules before preparing a complete outbound update (%j)',
    async (rules) => {
      await enrollV0('fixture')
      const prepare = jest.fn(async (_path, _command, response: ServerResponse) => {
        response.writeHead(400).end(JSON.stringify({ message: 'Fixture refused the invalid rule' }))
      })
      completeCreatePeer = prepare
      const app = await createHostedOutboundApp()
      try {
        await app.listen(0, '127.0.0.1')
        const response = await fetch(`${await app.getUrl()}/api/v1/boxes/${box.id}/network/outbound`, {
          method: 'PUT',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ policy_version: 2, mode: 'enabled', ...rules }),
        })
        await response.text()
        expect(prepare).not.toHaveBeenCalled()
        expect(response.status).toBe(400)
        expect((await store.read(box.id, org)).completeOutboundControl).toBeNull()
      } finally {
        await app.close()
      }
    },
  )

  it('confirms hostname, wildcard, IPv4, and CIDR rules through the hosted outbound PUT', async () => {
    const example = outboundContract.policy_cases.find(({ id }) => id === 'hostname-and-ipv4')
    if (!example) throw new Error('Missing hostname-and-ipv4 fixture')
    expect(example.policy.allow_net).toHaveLength(4)
    const app = await createHostedOutboundApp()
    try {
      await app.listen(0, '127.0.0.1')
      const response = await fetch(`${await app.getUrl()}/api/v1/boxes/${box.id}/network/outbound`, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(example.policy),
      })
      expect(response.status).toBe(200)
      expect(await response.json()).toEqual(example.policy)
      expect(writes).toHaveLength(1)
      expect(writes[0].candidate.policy).toEqual(example.policy)
      expect(persistedOutbound(await readBox())).toEqual(writes[0].candidate)
    } finally {
      await app.close()
    }
  })

  it.each(numericHostCases)(
    'retains the saved $id attempt until a valid successor is confirmed',
    async ({ policy }) => {
      if (!policy.allow_net) throw new Error('Missing numeric rules in fixture')
      runtimeBoot = 'boot-a'
      const pending = {
        ...reserved.pending,
        bootId: runtimeBoot,
        candidate: {
          revision: 'historical-attempt',
          policy: { mode: 'enabled' as const, allow_net: policy.allow_net },
        },
      }
      await store.locked(box.id, org, ({ write }) => write({ ...reserved, pending }))
      const predecessor = live
      const valid: OutboundPolicy = { mode: 'enabled', allow_net: ['valid.example.com'] }
      const duringDispatch = jest.fn(async () => {
        expect(outboundRecord(await readBox()).earlier).toEqual([pending])
      })
      onApply = duringDispatch

      await coordinator.replace(box.id, org, valid)

      expect(duringDispatch).toHaveBeenCalledTimes(1)
      expect(writes).toHaveLength(1)
      expect(writes[0]).toMatchObject({ expected: `"${predecessor.revision}"`, candidate: { policy: valid } })
      const result = await readBox()
      expect(persistedOutbound(result)).toEqual(writes[0].candidate)
      expect(outboundRecord(result)).toEqual({ version: 1, revision: writes[0].candidate.revision })
    },
  )

  itWithRedis('fences a lost hosted reply and applies a fresh key through the durable coordinator', async () => {
    const redis = new Redis({
      host: process.env.REDIS_HOST,
      port: Number(process.env.REDIS_PORT || 6379),
      username: process.env.REDIS_USERNAME || undefined,
      password: process.env.REDIS_PASSWORD || undefined,
      lazyConnect: true,
    })
    const userId = randomUUID()
    const firstKey = randomUUID()
    const freshKey = randomUUID()
    const firstPolicy = candidate.policy
    const newerPolicy: OutboundPolicy = { mode: 'enabled', allow_net: ['newer.example'] }
    const app = await createHostedOutboundApp(redis, userId)
    let disconnectHostedReply: () => void
    app.use((req, res, next) => {
      if (req.headers['idempotency-key'] === firstKey) disconnectHostedReply = () => res.destroy()
      next()
    })
    try {
      await app.listen(0, '127.0.0.1')
      const url = `${await app.getUrl()}/api/v1/boxes/${box.id}/network/outbound`
      const send = (key: string, policy: OutboundPolicy) =>
        fetch(url, {
          method: 'PUT',
          headers: { 'Content-Type': 'application/json', 'Idempotency-Key': key },
          body: JSON.stringify(policy),
        })
      const acknowledgeApplied = acknowledge
      runtimePhase = 'pending'
      acknowledge = (_next, response) => {
        disconnectHostedReply()
        response.destroy()
      }
      await expect(send(firstKey, firstPolicy)).rejects.toThrow()
      expect(writes).toHaveLength(1)
      const first = writes[0].candidate
      expect(live).toEqual(first)
      expect(outboundRecord(await readBox()).pending?.candidate).toEqual(first)
      expect(persistedOutbound(await readBox()).revision).toBe('initial')

      const deadline = Date.now() + 3000
      let replay = await send(firstKey, firstPolicy)
      while (replay.status === 409 && Date.now() < deadline) {
        await replay.text()
        await delay(10)
        replay = await send(firstKey, firstPolicy)
      }
      expect(replay.status).toBe(422)
      expect(await replay.json()).toMatchObject({ code: 'idempotency_outcome_unknown' })
      expect(writes).toHaveLength(1)

      runtimePhase = 'confirmed'
      acknowledge = acknowledgeApplied
      const replacement = await send(freshKey, newerPolicy)
      expect(replacement.status).toBe(200)
      expect(replacement.headers.get('etag') ?? '').not.toMatch(/^"/)
      expect(await replacement.json()).toEqual(newerPolicy)
      expect(writes).toHaveLength(2)
      expect(writes[1]).toMatchObject({ expected: `"${first.revision}"`, candidate: { policy: newerPolicy } })
      expect(persistedOutbound(await readBox())).toEqual(writes[1].candidate)
      expect(outboundRecord(await readBox()).pending).toBeUndefined()
    } finally {
      await app.close()
      if (redis.status === 'ready') {
        const keys = await redis.keys(`replay:${org}:${userId}:*`)
        if (keys.length) await redis.del(...keys)
      }
      redis.disconnect()
    }
  })

  it('keeps a confirmed old-boot policy as the predecessor when its successor fails', async () => {
    const pending = { ...reserved.pending, bootId: 'old-boot' }
    await store.locked(box.id, org, ({ write }) => write({ ...reserved, pending }))
    live = pending.candidate
    runtimeBoot = 'new-boot'
    onApply = async () => {
      throw new Error('Fixture refused successor')
    }

    const requested = { mode: 'enabled' as const, allow_net: ['requested.example'] }
    await expect(coordinator.replace(box.id, org, requested)).rejects.toThrow()
    const retained = await readBox()
    expect(persistedOutbound(retained)).toEqual(pending.candidate)
    expect(outboundRecord(retained)).toMatchObject({
      pending: { bootId: runtimeBoot, expected: pending.candidate.revision, candidate: { policy: requested } },
    })
  })

  it('uses whole-policy replacement for separate clients editing the same saved policy', async () => {
    await coordinator.replace(box.id, org, { mode: 'enabled', allow_net: ['a.example'] })
    const [firstRead, secondRead] = await Promise.all([readBox(), readBox()])
    const first = {
      mode: 'enabled' as const,
      allow_net: [...persistedOutbound(firstRead).policy.allow_net, 'b.example'],
    }
    const second = {
      mode: 'enabled' as const,
      allow_net: [...persistedOutbound(secondRead).policy.allow_net, 'c.example'],
    }

    expect(persistedOutbound(await coordinator.replace(box.id, org, first)).policy).toEqual(first)
    expect(persistedOutbound(await coordinator.replace(box.id, org, second)).policy).toEqual(second)
    expect(persistedOutbound(await readBox()).policy).toEqual({
      mode: 'enabled',
      allow_net: ['a.example', 'c.example'],
    })
  })

  it('reconciles a known imported policy before applying a different replacement', async () => {
    const previous = { ...live, revision: 'source-confirmed' }
    await store.locked(box.id, org, ({ write }) => write({ version: 1, revision: previous.revision }, previous))
    await primary.transaction((manager) => bindImportedOutboundOwner(manager, box.id, randomUUID()))
    runtimeBoot = 'target-boot'

    const result = await coordinator.replace(box.id, org, candidate.policy)

    expect(recoveryDispatches).toEqual(['target-boot', 'target-boot'])
    expect(writes).toHaveLength(2)
    expect(writes[0].candidate.policy).toEqual(previous.policy)
    expect(writes[1].expected).toBe(`"${writes[0].candidate.revision}"`)
    expect(persistedOutbound(result).policy).toEqual(candidate.policy)
    expect(outboundRecord(await readBox())).toEqual({ version: 1, revision: live.revision })
  })

  it('frees capacity without treating an older policy as the new requested policy', async () => {
    runtimeBoot = 'current-boot'
    const earlier = Array.from({ length: 15 }, (_, index) => ({
      ...reserved.pending,
      bootId: runtimeBoot,
      candidate: { ...candidate, revision: `older-${index}` },
    }))
    const pending = { ...reserved.pending, bootId: runtimeBoot }
    await store.locked(box.id, org, ({ write }) => write({ ...reserved, earlier, pending }))
    live = candidate

    const policy = { mode: 'enabled' as const, allow_net: ['example.com'] }
    const result = await coordinator.replace(box.id, org, policy)

    expect(recoveryDispatches).toEqual(['current-boot'])
    expect(writes).toHaveLength(1)
    expect(writes[0]).toMatchObject({ expected: `"${candidate.revision}"`, candidate: { policy } })
    expect(persistedOutbound(result).policy).toEqual(policy)
  })

  it.each(['not applied', 'awaiting persistence'] as const)(
    'does not dispatch a permissive candidate at capacity when it is %s',
    async (phase) => {
      runtimeBoot = 'current-boot'
      const limited = { revision: 'initial', policy: { mode: 'enabled' as const, allow_net: ['limited.example'] } }
      const pending = {
        ...reserved.pending,
        bootId: runtimeBoot,
        candidate: { revision: 'old-enable', policy: { mode: 'enabled' as const, allow_net: [] } },
      }
      const earlier = Array.from({ length: 15 }, (_, index) => ({
        ...reserved.pending,
        bootId: runtimeBoot,
        candidate: { ...candidate, revision: `old-${index}` },
      }))
      await store.locked(box.id, org, ({ write }) => write({ version: 1, revision: 'initial' }, limited))
      await store.locked(box.id, org, ({ write }) => write({ ...reserved, earlier, pending }))
      live = phase === 'not applied' ? limited : pending.candidate
      runtimePhase = phase === 'not applied' ? 'confirmed' : 'pending'
      const before = outboundRecord(await readBox())

      const failure = await coordinator.replace(box.id, org, candidate.policy).catch((error) => error)
      expect(writes).toHaveLength(0)
      expect(failure).toMatchObject({ status: 409 })
      expect(outboundRecord(await readBox())).toEqual(before)
      expect(persistedOutbound(await readBox())).toEqual(limited)
    },
  )

  it('keeps saved policy readable and serializes complete replacements under the Box lock', async () => {
    let release: () => void
    let entered: () => void
    const blocked = new Promise<void>((resolve) => {
      release = resolve
    })
    const dispatched = new Promise<void>((resolve) => {
      entered = resolve
    })
    onApply = async () => {
      entered()
      await blocked
    }
    const first = coordinator.replace(box.id, org, candidate.policy)
    await dispatched
    const secondPolicy = { mode: 'enabled' as const, allow_net: ['example.com'] }
    const second = coordinator.replace(box.id, org, secondPolicy)
    try {
      expect(persistedOutbound(await readBox()).revision).toBe('initial')
      expect((await readCloudStatus()).application_state).toBe('pending')
      const deadline = Date.now() + 2000
      let waiting = false
      while (Date.now() < deadline) {
        const [row] = await primary.query(
          "SELECT count(*)::int AS waiting FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND application_name = $1",
          [schema],
        )
        if (row.waiting > 0) {
          waiting = true
          break
        }
        await new Promise((resolve) => setTimeout(resolve, 10))
      }
      expect(waiting).toBe(true)
    } finally {
      release()
    }
    await first
    expect(persistedOutbound(await second).policy).toEqual(secondPolicy)
    expect(writes).toHaveLength(2)
    expect(writes[1].expected).toBe(`"${writes[0].candidate.revision}"`)
  })

  it('confirms a lost HTTP acknowledgement only through completed Runtime readback', async () => {
    acknowledge = (_next, response) => response.destroy()
    const result = await coordinator.replace(box.id, org, candidate.policy)
    expect(writes).toHaveLength(1)
    expect(persistedOutbound(result)).toEqual(live)
    expect(outboundRecord(await readBox()).pending).toBeUndefined()
    expect((await readCloudStatus()).application_state).toBe('confirmed')
  })

  it.each(['pending', 'uncertain'] as const)(
    'retains durable pending when a matching Runtime revision is still %s after lost ACK',
    async (phase) => {
      runtimePhase = phase
      acknowledge = (_next, response) => response.destroy()
      await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow()
      expect(writes).toHaveLength(1)
      const durable = await readBox()
      expect(persistedOutbound(durable).revision).toBe('initial')
      expect(outboundRecord(durable).pending?.candidate).toEqual(live)
      expect((await readCloudStatus()).application_state).toBe('pending')
      const previous = live
      runtimePhase = 'confirmed'
      acknowledge = (next, response) => {
        response.setHeader('ETag', `"${next.revision}"`)
        response.end(JSON.stringify(next.policy))
      }
      await coordinator.replace(box.id, org, candidate.policy)
      expect(writes).toHaveLength(2)
      expect(writes[1].expected).toBe(`"${previous.revision}"`)
      expect(persistedOutbound(await readBox())).toEqual(live)
    },
  )

  it('does not clear dispatch intent merely because refusal readback still has the old revision', async () => {
    onApply = async () => {
      throw new Error('controlled peer refused before publication')
    }
    await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow()
    const durable = await readBox()
    expect(writes).toHaveLength(1)
    expect(persistedOutbound(durable)).toEqual(live)
    expect(outboundRecord(durable).pending?.candidate).toEqual(writes[0].candidate)
    expect((await readCloudStatus()).application_state).toBe('pending')
  })

  async function refuseDisabledPublication(operation: () => Promise<void>): Promise<void> {
    // A real PostgreSQL trigger rejects the policy/revision UPDATE after the HTTP ACK.
    await primary.query(`CREATE FUNCTION "${schema}".reject_disabled_publication() RETURNS trigger AS $$
      BEGIN
        IF NEW."outboundControl"->>'revision' IS DISTINCT FROM OLD."outboundControl"->>'revision'
           AND NOT NEW."outboundEnabled" THEN
          RAISE EXCEPTION 'fixture refused disabled publication';
        END IF;
        RETURN NEW;
      END;
      $$ LANGUAGE plpgsql`)
    await primary.query(`CREATE TRIGGER reject_disabled_publication BEFORE UPDATE OF "outboundControl"
      ON "${schema}".box FOR EACH ROW EXECUTE FUNCTION "${schema}".reject_disabled_publication()`)
    try {
      await operation()
    } finally {
      await primary.query(`DROP TRIGGER reject_disabled_publication ON "${schema}".box`)
      await primary.query(`DROP FUNCTION "${schema}".reject_disabled_publication()`)
    }
  }

  it('keeps the verified target policy when import adoption cannot be published', async () => {
    const source = { revision: 'source-confirmed', policy: { mode: 'enabled' as const, allow_net: [] } }
    await store.locked(box.id, org, ({ write }) => write({ version: 1, revision: source.revision }, source))
    const target = randomUUID()
    await primary.transaction((manager) => bindImportedOutboundOwner(manager, box.id, target))
    await store.locked(box.id, org, ({ box: moved, write }) =>
      write({ ...outboundRecord(moved), pending: { ...reserved.pending, expected: source.revision } }),
    )
    runtimeBoot = 'target-boot'
    live = { revision: 'initial', policy: candidate.policy }

    await refuseDisabledPublication(async () => {
      await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow(
        'fixture refused disabled publication',
      )
    })
    expect(writes).toHaveLength(1)
    expect(live.policy).toEqual(candidate.policy)
    const unsettled = await readBox()
    expect(persistedOutbound(unsettled)).toEqual(source)
    expect(outboundRecord(unsettled)).toMatchObject({
      handoffRunnerId: target,
      pending: { candidate: live, bootId: runtimeBoot },
    })

    const adopted = live
    const requested = { mode: 'enabled' as const, allow_net: ['requested.example'] }
    await coordinator.replace(box.id, org, requested)
    expect(writes).toHaveLength(2)
    expect(writes[1]).toMatchObject({ expected: `"${adopted.revision}"`, candidate: { policy: requested } })
    expect(persistedOutbound(await readBox())).toEqual(live)
  })

  it('compensates a failed direct handoff write with the confirmed target policy', async () => {
    await primary.transaction((manager) => bindImportedOutboundOwner(manager, box.id, randomUUID()))
    runtimeBoot = 'target-boot'
    const target = { revision: 'target-confirmed', policy: { mode: 'enabled' as const, allow_net: ['target.example'] } }
    live = target

    await refuseDisabledPublication(async () => {
      await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow(
        'fixture refused disabled publication',
      )
    })
    expect(writes).toHaveLength(2)
    expect(writes[0]).toMatchObject({ expected: `"${target.revision}"`, candidate: { policy: candidate.policy } })
    expect(writes[1]).toMatchObject({
      expected: `"${writes[0].candidate.revision}"`,
      candidate: { policy: target.policy },
    })
    expect(persistedOutbound(await readBox())).toEqual(live)
  })

  it('recognizes a committed import adoption after losing the COMMIT reply', async () => {
    await store.locked(box.id, org, ({ write }) => write(reserved))
    await primary.transaction((manager) => bindImportedOutboundOwner(manager, box.id, randomUUID()))
    runtimeBoot = 'target-boot'
    live = { revision: 'initial', policy: candidate.policy }
    const before = proxy.cuts
    onApply = async () => proxy.arm('after')

    const result = await coordinator.replace(box.id, org, candidate.policy)

    expect(proxy.cuts).toBe(before + 1)
    expect(writes).toHaveLength(1)
    expect(persistedOutbound(result)).toEqual(live)
    expect(persistedOutbound(await readBox())).toEqual(live)
    expect(outboundRecord(await readBox()).pending).toBeUndefined()
  })

  it('reserves a fresh restoration before dispatch after an actual PostgreSQL publication failure', async () => {
    runtimeBoot = 'publication-boot'
    onApply = async (next) => {
      const record = outboundRecord(await readBox())
      expect(record.pending?.candidate).toEqual(next)
      expect(record.pending?.runnerId).toBe(runnerId)
    }
    await refuseDisabledPublication(async () => {
      await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow(
        'fixture refused disabled publication',
      )
    })
    expect(writes).toHaveLength(2)
    const [applied, restored] = writes
    expect(restored.expected).toBe(`"${applied.candidate.revision}"`)
    expect(restored.candidate.revision).not.toBe('initial')
    expect(restored.candidate.revision).not.toBe(applied.candidate.revision)
    expect(restored.candidate.policy).toEqual({ mode: 'enabled', allow_net: [] })
    expect(recoveryDispatches).toEqual([runtimeBoot, runtimeBoot])
    expect(persistedOutbound(await readBox())).toEqual(restored.candidate)
    expect((await readCloudStatus()).application_state).toBe('confirmed')
  })

  it.each(['COMMIT', 'ROLLBACK'] as const)(
    'returns uncertainty when the original %s stalls',
    async (command) => {
      const verify = async () => {
        const stalls = proxy.stalls
        onApply = async () => proxy.stallNext(command)
        const response = coordinator.replace(box.id, org, candidate.policy).catch((error) => error)
        const timer = new AbortController()
        try {
          const outcome = await Promise.race([response, delay(8000, null, { signal: timer.signal })])
          if (command === 'COMMIT') expect(outcome).toBeInstanceOf(OutboundCommitUnknown)
          else expect(outcome).toMatchObject({ status: 503 })
          expect(proxy.stalls).toBe(stalls + 1)
          expect(writes).toHaveLength(1)
          expect(outboundRecord(await readBox()).pending?.candidate).toEqual(live)
          expect(persistedOutbound(await readBox()).revision).toBe('initial')
        } finally {
          timer.abort()
          proxy.closeStalls()
          await response
        }
      }

      if (command === 'ROLLBACK') await refuseDisabledPublication(verify)
      else await verify()
    },
    15000,
  )

  it('releases a late database connection without executing recovery SQL', async () => {
    const late = transport.createQueryRunner('master')
    const connect = late.connect.bind(late)
    const release = late.release.bind(late)
    const query = jest.spyOn(late, 'query')
    let allowConnection: () => void
    let markReleased: () => void
    const blocked = new Promise<void>((resolve) => {
      allowConnection = resolve
    })
    const released = new Promise<void>((resolve) => {
      markReleased = resolve
    })
    jest.spyOn(late, 'connect').mockImplementationOnce(async () => {
      await blocked
      return connect()
    })
    jest.spyOn(late, 'release').mockImplementationOnce(async () => {
      await release()
      markReleased()
    })
    onApply = async () => {
      proxy.arm('before')
      jest.spyOn(transport, 'createQueryRunner').mockReturnValueOnce(late)
    }

    const outcome = coordinator.replace(box.id, org, candidate.policy).catch((error) => error)
    const timer = new AbortController()
    try {
      expect(await Promise.race([outcome, delay(8000, null, { signal: timer.signal })])).toMatchObject({ status: 503 })
    } finally {
      timer.abort()
      allowConnection()
      await outcome
      await released
    }
    expect(query).not.toHaveBeenCalled()
    expect(writes).toHaveLength(1)
    expect(outboundRecord(await readBox()).pending?.candidate).toEqual(live)
  }, 15000)

  it('restores a confirmed non-initial predecessor on a revision-only Runner', async () => {
    const predecessor = { revision: 'installed-a', policy: { mode: 'enabled' as const, allow_net: ['example.com'] } }
    await store.locked(box.id, org, ({ write }) => write({ version: 1, revision: predecessor.revision }, predecessor))
    live = predecessor
    await refuseDisabledPublication(async () => {
      await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow(
        'fixture refused disabled publication',
      )
    })

    expect(writes).toHaveLength(2)
    const [applied, restored] = writes
    expect(restored.expected).toBe(`"${applied.candidate.revision}"`)
    expect(restored.candidate.revision).not.toBe(predecessor.revision)
    expect(restored.candidate.policy).toEqual(predecessor.policy)
    expect(recoveryDispatches).toEqual([])
    const durable = await readBox()
    expect(persistedOutbound(durable)).toEqual(restored.candidate)
    expect(outboundRecord(durable).pending).toBeUndefined()
  })

  it('accepts recovery-capable status without a boot and refuses the write before dispatch', async () => {
    advertiseRecoveryWithoutBoot = true
    const outbound = await control(box)
    const status = await outbound.status()
    expect(status.recovery).toBe(true)
    expect(status.boot_id).toBeUndefined()

    await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow(
      'Runner has no current outbound boot identity',
    )
    expect(writes).toEqual([])
    expect(recoveryDispatches).toEqual([])
    expect(outboundRecord(await readBox()).pending).toBeUndefined()
  })

  it('retains the candidate when the assigned Runner cannot confirm it before restoration', async () => {
    runtimeBoot = 'unconfirmed-candidate-boot'
    onApply = async () => {
      runtimePhase = 'uncertain'
    }
    await refuseDisabledPublication(async () => {
      await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow('application is uncertain')
    })

    expect(writes).toHaveLength(1)
    const durable = await readBox()
    expect(persistedOutbound(durable).revision).toBe('initial')
    expect(outboundRecord(durable).pending?.candidate).toEqual(writes[0].candidate)
  })

  it.each(['confirmed', 'uncertain'] as const)(
    'preserves acknowledged intent when restoration is refused and readback is %s',
    async (phase) => {
      runtimeBoot = 'refused-restoration-boot'
      beforeCompare = () => {
        if (writes.length === 2) {
          live = { ...live, revision: 'raced-restoration' }
          runtimePhase = phase
        }
      }
      await refuseDisabledPublication(async () => {
        await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow(
          phase === 'confirmed' ? 'precondition failed' : 'application is uncertain',
        )
      })

      expect(writes).toHaveLength(2)
      const durable = await readBox()
      const record = outboundRecord(durable)
      expect(persistedOutbound(durable).revision).toBe('initial')
      if (phase === 'confirmed') {
        expect(record.pending?.candidate).toEqual(writes[0].candidate)
      } else {
        expect(record.pending?.candidate).toEqual(writes[1].candidate)
        expect(record.earlier?.map((attempt) => attempt.candidate)).toContainEqual(writes[0].candidate)
      }
    },
  )

  it.each(['before', 'after'] as const)(
    'resolves restoration publication after a %s-COMMIT cut without another restoration dispatch',
    async (fault) => {
      runtimeBoot = 'restoration-publication-boot'
      onApply = async () => {
        if (writes.length === 2) proxy.arm(fault)
      }
      await refuseDisabledPublication(async () => {
        await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow(
          fault === 'after' ? 'fixture refused disabled publication' : 'application is uncertain',
        )
      })

      expect(writes).toHaveLength(2)
      const restored = writes[1].candidate
      const durable = await readBox()
      if (fault === 'before') {
        expect(persistedOutbound(durable).revision).toBe('initial')
        expect(outboundRecord(durable).pending?.candidate).toEqual(restored)
        expect(outboundRecord(durable).earlier?.map((attempt) => attempt.candidate)).toContainEqual(writes[0].candidate)
        const restarted = new OutboundPolicyCoordinator(store, control)
        const requested = { mode: 'enabled' as const, allow_net: ['next.example'] }
        onApply = async () => {
          expect(persistedOutbound(await readBox())).toEqual(restored)
        }
        expect(persistedOutbound(await restarted.replace(box.id, org, requested)).policy).toEqual(requested)
        expect(writes).toHaveLength(3)
        expect(writes[2]).toMatchObject({ expected: `"${restored.revision}"`, candidate: { policy: requested } })
        expect(writes.filter(({ candidate }) => candidate.revision === restored.revision)).toHaveLength(1)
      } else {
        expect(persistedOutbound(durable)).toEqual(restored)
        expect(outboundRecord(durable).pending).toBeUndefined()
        expect(writes).toHaveLength(2)
      }
    },
  )

  it('retains the fresh restoration intent when its HTTP application fails', async () => {
    runtimeBoot = 'publication-boot'
    onApply = async () => {
      if (writes.length === 2) throw new Error('controlled peer refused restoration')
    }
    await refuseDisabledPublication(async () => {
      await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow()
    })
    expect(writes).toHaveLength(2)
    const durable = await readBox()
    expect(persistedOutbound(durable).revision).toBe('initial')
    expect(live).toEqual(writes[0].candidate)
    expect(outboundRecord(durable).pending).toEqual({
      expected: live.revision,
      candidate: writes[1].candidate,
      runnerId,
      bootId: runtimeBoot,
    })
    expect(writes[1].candidate.revision).not.toBe(live.revision)
    expect((await readCloudStatus()).application_state).toBe('pending')
  })

  it('cannot compensate a newer owner after the failed transaction releases its lock', async () => {
    onApply = async () => {
      if (writes.length === 1) proxy.arm('before')
    }
    const locked = store.locked.bind(store)
    let transactions = 0
    const newer: OutboundSnapshot = { revision: 'newer-owner', policy: { mode: 'enabled', allow_net: ['example.com'] } }
    jest.spyOn(store, 'locked').mockImplementation(async (id, organizationId, operation) => {
      if (++transactions === 3) {
        await new OutboundPolicyStore(primary).locked(id, organizationId, ({ write }) =>
          write({ version: 1, revision: newer.revision }, newer),
        )
        live = newer
      }
      return locked(id, organizationId, operation)
    })
    await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow('lost ownership')
    expect(writes).toHaveLength(1)
    expect(persistedOutbound(await readBox())).toEqual(newer)
  })

  it('does not restore blindly when the database is unavailable after application', async () => {
    onApply = async () => {
      proxy.rejectAfterCut = true
      proxy.arm('before')
    }
    await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow()
    expect(writes).toHaveLength(1)
    const durable = await readBox()
    expect(outboundRecord(durable).pending?.candidate).toEqual(live)
    expect(persistedOutbound(durable).revision).toBe('initial')
  }, 15000)
})
