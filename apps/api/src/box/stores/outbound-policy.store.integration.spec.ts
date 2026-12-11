import { randomUUID } from 'node:crypto'
import { readFileSync } from 'node:fs'
import { DataSource } from 'typeorm'
import { createServer, Server, ServerResponse } from 'node:http'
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
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxMigrationState } from '../enums/box-migration-state.enum'
import { JobStatus } from '../enums/job-status.enum'
import { JobType } from '../enums/job-type.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { AddOutboundControl1794888000000 } from '../../migrations/pre-deploy/1794888000000-add-outbound-control-migration'
import {
  bindImportedOutboundOwner,
  OutboundCommitUnknown,
  OutboundPolicyStore,
  outboundRecord,
  persistedOutbound,
} from './outbound-policy.store'
import { PostgresCommitProxy } from './tests/postgres-commit-proxy'
import { Runner } from '../entities/runner.entity'
import { RunnerOutboundControl, OutboundSnapshot } from '../runner-adapter/outbound-control'
import { OutboundPolicyCoordinator } from '../services/outbound-policy.coordinator'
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

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schema = `outbound_${process.pid}_${randomUUID().replaceAll('-', '')}`
const org = '00000000-0000-4000-8000-0000000000aa'
const runnerId = '00000000-0000-4000-8000-0000000000bb'
const candidate = { revision: 'candidate-b', policy: { mode: 'disabled' as const, allow_net: [] } }
const reserved = { version: 1 as const, revision: 'initial', pending: { expected: 'initial', candidate, runnerId } }
const outboundContract = JSON.parse(
  readFileSync(resolve(__dirname, '../../../../../tests/fixtures/outbound/contract-v1.json'), 'utf8'),
) as { policy_cases: { id: string; policy: { mode: string; allow_net?: string[] } }[] }

describeIfDatabase('durable outbound policy store (real PostgreSQL)', () => {
  let primary: DataSource
  let transport: DataSource
  let proxy: PostgresCommitProxy
  let store: OutboundPolicyStore
  let box: Box
  let ownsSchema = false
  let http: Server
  let live: OutboundSnapshot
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
  let runner: Runner

  function readBox(): Promise<Box> {
    return primary
      .getRepository(Box)
      .createQueryBuilder('box')
      .addSelect('box.outboundControl')
      .where('box.id = :id', { id: box.id })
      .getOneOrFail()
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
      entities: [Box, BoxLastActivity, BoxMigration, Runner],
      synchronize: false,
      entitySkipConstructor: true,
      ssl: false as const,
      extra: { options: `-c search_path=${schema},public`, connectionTimeoutMillis: 3000, query_timeout: 10000 },
    }
    primary = await new DataSource(options).initialize()
    await primary.query(`CREATE SCHEMA "${schema}"`)
    ownsSchema = true
    await primary.synchronize()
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
    acknowledge = (next, response) => {
      response.setHeader('ETag', `"${next.revision}"`)
      response.end(JSON.stringify(next.policy))
    }
    http = createServer((request, response) => {
      void (async () => {
        expect(request.headers.authorization).toBe('Bearer synthetic-secret')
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
    runner = {
      apiUrl: `http://127.0.0.1:${(http.address() as AddressInfo).port}`,
      apiKey: 'synthetic-secret',
    } as Runner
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
    Object.assign(service, { boxRepository: repository, runnerService: { findOne: async () => runner } })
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
