/// <reference lib="es2024.promise" />
import { BoxStartAction } from '../managers/box-actions/box-start.action'
import { LockCode } from '../common/redis-lock.provider'
import { JobService } from '../services/job.service'
import { Job } from '../entities/job.entity'
import Redis from 'ioredis'
import { ProxyExchange } from './proxy-exchange'
import { ProxyBootController } from '../controllers/proxy-boot.controller'
import { RunnerAdapterV2 } from '../runner-adapter/runnerAdapter.v2'
import { withV2Runner } from './tests/v2-runner'
import type { RunnerContext } from '../../common/interfaces/runner-context.interface'
import type { Request } from 'express'
import { createHmac, randomUUID } from 'node:crypto'
import { ProxyBootStore } from './proxy-boot.store'
import { ProxyBootService } from './proxy-boot.service'
import { ProxyRouteClient } from '../runner-adapter/proxy-route'
import { DataSource } from 'typeorm'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { IndexBoxOrganizationForProxy1795000000000 } from '../../migrations/pre-deploy/1795000000000-index-box-organization-for-proxy-migration'
import { AddOutboundProxyRegistry1795000001000 } from '../../migrations/pre-deploy/1795000001000-add-outbound-proxy-registry-migration'
import { Box } from '../entities/box.entity'
import { Checkpoint } from '../entities/checkpoint.entity'
import { Runner } from '../entities/runner.entity'
import { RunnerState } from '../enums/runner-state.enum'
import { ProxyRouteService } from './proxy-route.service'
import { ProxyCredentialCipher } from './proxy-credential-cipher'
import { ProxyRegistryStore } from './proxy-registry.store'
import { proxyCreate } from './proxy-registration.input'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxRepository } from '../repositories/box.repository'
import { ExtendOutboundProxyRuntimeState1795153000000 } from '../../migrations/pre-deploy/1795153000000-extend-outbound-proxy-runtime-state-migration'
import { AddProxyReferenceIntent1797379200000 } from '../../migrations/pre-deploy/1797379200000-add-proxy-reference-intent-migration'
import { ProxyRouteStore, RouteAttempt, RouteObservation } from './proxy-route.store'

const databaseSuite = process.env.DB_HOST ? describe : describe.skip
const schema = `proxy_routes_${randomUUID().replaceAll('-', '')}`
const organizationId = randomUUID()
const runnerId = randomUUID()
const registration = randomUUID()
const policy = { mode: 'enabled' as const, allow_net: ['new.example'] }

databaseSuite('proxy route ownership (PostgreSQL)', () => {
  const keys = new ProxyCredentialCipher(JSON.stringify({ key: Buffer.alloc(32, 7).toString('base64') }))
  let db: DataSource
  let redis: Redis
  let exchange: ProxyExchange
  let repository: BoxRepository
  let box: Box

  beforeAll(async () => {
    if (!['localhost', '127.0.0.1', '::1'].includes(process.env.DB_HOST ?? '')) throw new Error('Loopback only')
    redis = new Redis({ host: '127.0.0.1', port: Number(process.env.REDIS_PORT || 6379), maxRetriesPerRequest: 1 })
    exchange = new ProxyExchange(redis)
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema,
      entities: [Job, Box, BoxLastActivity, Runner, Checkpoint],
      namingStrategy: new CustomNamingStrategy(),
      entitySkipConstructor: true,
      extra: { application_name: schema, options: `-c search_path=${schema},public` },
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.synchronize()
    const runner = new Runner({
      name: 'test',
      region: 'us',
      apiKey: randomUUID(),
      apiVersion: '2',
      apiUrl: 'https://runner.example.test',
    })
    runner.id = runnerId
    runner.state = RunnerState.READY
    runner.lastChecked = new Date()
    runner.capabilities = ['outbound-proxy-v1']
    await db.getRepository(Runner).insert(runner)
    await db.query('CREATE TABLE organization (id uuid PRIMARY KEY)')
    await db.query('INSERT INTO organization VALUES ($1)', [organizationId])
    const migration = db.createQueryRunner()
    try {
      await new IndexBoxOrganizationForProxy1795000000000().up(migration)
      await new AddOutboundProxyRegistry1795000001000().up(migration)
      await new ExtendOutboundProxyRuntimeState1795153000000().up(migration)
      await new AddProxyReferenceIntent1797379200000().up(migration)
    } finally {
      await migration.release()
    }
    await new ProxyRegistryStore(db, keys).onModuleInit()
    await db.transaction(async (tx) => {
      await tx.query(
        `INSERT INTO outbound_proxy_registration (organization_id, id, name, current_revision)
        VALUES ($1, $2, 'corp', 1)`,
        [organizationId, registration],
      )
      await tx.query(
        `INSERT INTO outbound_proxy_revision (organization_id, registration_id, revision, url)
        VALUES ($1, $2, 1, 'https://example.test')`,
        [organizationId, registration],
      )
    })
    repository = new BoxRepository(
      db,
      { emit: jest.fn() } as never,
      { invalidate: jest.fn(), invalidateAndWait: jest.fn(), invalidateOrgId: jest.fn() } as never,
    )
  })

  afterAll(async () => {
    redis?.disconnect()
    if (!db?.isInitialized) return
    try {
      await db.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
    } finally {
      await db.destroy()
    }
  })

  beforeEach(async () => {
    await db
      .getRepository(Runner)
      .update(runnerId, { apiVersion: '2', lastChecked: new Date(), capabilities: ['outbound-proxy-v1'] })
    await db.query('UPDATE outbound_proxy_registration SET current_revision = 1 WHERE id = $1', [registration])
    box = Object.assign(new Box('us', randomUUID()), {
      organizationId,
      runnerId,
      osUser: 'root',
      state: BoxState.STARTED,
      pending: false,
      outboundEnabled: true,
      outboundAllowNet: ['old.example'],
    })
    await db.getRepository(Box).insert(box)
  })

  afterEach(async () => {
    // The retry worker claims due requests across all Boxes in this schema.
    await db.query('DELETE FROM outbound_proxy_reference WHERE box_id = $1', [box.id])
  })

  function assignment() {
    return { organizationId, boxId: box.id, runnerId, epoch: 'epoch' }
  }

  function directBoot() {
    return {
      epoch: 'epoch',
      generation: randomUUID(),
      outcome: 'confirmed',
      key: {
        runner_id: runnerId,
        attempt_id: randomUUID(),
        registration_id: null,
        registration_revision: null,
        policy: observation().durable.snapshot,
      },
    }
  }

  function observation(allow_net: string[] = ['old.example']): RouteObservation {
    const route = { snapshot: { policy: { mode: 'enabled' as const, allow_net }, revision: 'initial' }, binding: null }
    return {
      runner_id: runnerId,
      epoch: 'epoch',
      durable: route,
      installed: route,
      ordinary_pending: false,
      pending_attempt: null,
      unbind_settlement: null,
    }
  }

  it('waits behind a rule replacement, then pins its committed rules and excludes later writes', async () => {
    const routes = new ProxyRouteStore(db)
    const ready = Promise.withResolvers<void>()
    const paused = Promise.withResolvers<void>()
    const writer = repository.replaceOutbound(box.id, organizationId, policy, async () => {
      ready.resolve()
      await paused.promise
    })
    await Promise.race([ready.promise, writer])
    const observe = jest.fn(async () => observation(policy.allow_net))
    const reservation = routes.reserve(assignment(), { proxy: 'corp' }, observe)
    try {
      // Wait for PostgreSQL to report actual contention, not a timer race.
      const until = Date.now() + 3000
      let waiting = false
      while (Date.now() < until && !waiting) {
        const [row] = await db.query(
          `SELECT EXISTS (
          SELECT 1 FROM pg_stat_activity WHERE datname = current_database()
          AND application_name = $1 AND wait_event_type = 'Lock' AND cardinality(pg_blocking_pids(pid)) > 0
        ) AS waiting`,
          [schema],
        )
        waiting = row.waiting
      }
      expect(waiting).toBe(true)
      expect(observe).not.toHaveBeenCalled()
    } finally {
      paused.resolve()
      await Promise.allSettled([writer, reservation])
    }
    const [latest, { update }] = await Promise.all([writer, reservation])
    expect(update.reserved_at_ms).toBeGreaterThan(latest.updatedAt.getTime())
    expect(update.candidate.snapshot.policy).toEqual(policy)
    expect(update.candidate.binding).toEqual({
      registration_id: registration,
      registration_revision: '1',
      epoch: 'epoch',
    })
    expect(await db.query('SELECT intent, udp FROM outbound_proxy_reference WHERE box_id = $1', [box.id])).toEqual([
      { intent: { phase: 'reserved', update, deadline: expect.any(String) }, udp: 'blocked' },
    ])
    const dispatch = jest.fn()
    await expect(repository.replaceOutbound(box.id, organizationId, policy, dispatch)).rejects.toMatchObject({
      status: 409,
    })
    expect(dispatch).not.toHaveBeenCalled()
  })

  it.each([
    { installed: null },
    { ordinary_pending: true },
    { ordinary_pending: undefined },
    { epoch: 'old' },
    { pending_attempt: 'busy' },
    { runner_id: 'other' },
    { unbind_settlement: 'settling' },
    { ...observation(['wrong.example']) },
  ])('rejects incomplete or stale first binding evidence %j', async (mismatch) => {
    const routes = new ProxyRouteStore(db)
    await expect(
      routes.reserve(
        assignment(),
        { proxy: 'corp' },
        async () => ({ ...observation(), ...mismatch }) as RouteObservation,
      ),
    ).rejects.toMatchObject({ status: 409 })
    expect(await db.query('SELECT kind FROM outbound_proxy_reference WHERE box_id = $1', [box.id])).toEqual([])
  })

  function applied({ update }: RouteAttempt) {
    return { ...observation(), last_applied: update, installed: update.candidate, durable: update.candidate }
  }

  it('opens only the committed UDP generation and retries a missing release receipt', async () => {
    const routes = new ProxyRouteStore(db)
    const verify = jest.fn()
    const first = await routes.reserve(assignment(), { proxy: 'corp' }, async () => observation())
    await routes.authorize(first, verify)
    await routes.confirm(first, applied(first), verify)
    const enable = { ...policy, udp: 'proxy' as const }
    await expect(routes.reserve(assignment(), enable, async () => applied(first))).rejects.toMatchObject({
      status: 409,
    })
    const attempt = await routes.reserve(assignment(), enable, async () => ({
      ...applied(first),
      proxy_udp_supported: true,
    }))
    await routes.authorize(attempt, verify)
    const udp = { epoch: attempt.epoch, generation: randomUUID(), phase: 'installed_closed' as const }
    const closed = { ...applied(attempt), proxy_udp_supported: true, proxy_udp: udp }
    const opened = { ...closed, proxy_udp: { ...udp, phase: 'open' as const } }
    const send = jest.fn().mockResolvedValue(opened)
    await expect(routes.confirm(attempt, opened, verify)).rejects.toMatchObject({ status: 409 })
    await expect(routes.releaseUdp(attempt, verify, send)).rejects.toMatchObject({ status: 409 })
    expect(send).not.toHaveBeenCalled()
    await routes.confirm(attempt, closed, verify)
    const authorize = (command: Record<string, unknown>) =>
      routes.verifyPoll(box.id, runnerId, attempt.epoch, command, 'grant', verify)
    const command = { operation: 'release_udp', expected: attempt.update.candidate, generation: udp.generation }
    await expect(authorize({ ...command, generation: randomUUID() })).rejects.toMatchObject({ status: 409 })
    await authorize(command)
    send.mockRejectedValueOnce(new Error('lost reply'))
    await expect(routes.releaseUdp(attempt, verify, send)).rejects.toThrow('lost reply')
    send.mockResolvedValueOnce({ ...opened, proxy_udp: { ...opened.proxy_udp, generation: randomUUID() } })
    await expect(routes.releaseUdp(attempt, verify, send)).rejects.toMatchObject({ status: 409 })
    await db.query("UPDATE outbound_proxy_reference SET retry_at = now() WHERE kind = 'pending' AND box_id = $1", [
      box.id,
    ])
    const recovered = new ProxyRouteStore(db)
    const [retry] = await recovered.claimUdp()
    expect(retry).toEqual(attempt)
    await recovered.releaseUdp(retry, verify, send)
    expect(send).toHaveBeenLastCalledWith(command)
    await expect(authorize(command)).rejects.toMatchObject({ status: 409 })
    const switchAttempt = await recovered.reserve(assignment(), { proxy: 'corp' }, async () => opened)
    expect(switchAttempt.update.candidate.snapshot.policy).toEqual(enable)
  })

  it('requires durable rollback proof before reopening the restored generation', async () => {
    const routes = new ProxyRouteStore(db)
    const verify = jest.fn()
    const first = await routes.reserve(assignment(), { proxy: 'corp' }, async () => observation())
    await routes.authorize(first, verify)
    await routes.confirm(first, applied(first), verify)
    const pending = await routes.reserve(assignment(), { ...policy, udp: 'proxy' }, async () => ({
      ...applied(first),
      proxy_udp_supported: true,
    }))
    await routes.authorize(pending, verify)
    const closed = {
      ...applied(pending),
      proxy_udp_supported: true,
      proxy_udp: { epoch: pending.epoch, generation: randomUUID(), phase: 'installed_closed' as const },
    }
    await routes.confirm(pending, closed, verify)
    const open = { ...closed, proxy_udp: { ...closed.proxy_udp, phase: 'open' as const } }
    await routes.releaseUdp(pending, verify, async () => open)
    const unbind = await routes.reserve(assignment(), { proxy: null }, async () => open)
    expect(unbind.update.candidate.snapshot.policy.udp).toBeUndefined()
    await routes.authorize(unbind, verify)
    await db.query(
      `UPDATE outbound_proxy_reference SET intent = intent || jsonb_build_object('deadline', now() - interval '1 second')
      WHERE box_id = $1 AND kind = 'pending'`,
      [box.id],
    )
    const prior = unbind.update.predecessor
    const restored = { ...prior, snapshot: { ...prior.snapshot, revision: randomUUID() } }
    const proof = {
      ...closed,
      installed: restored,
      durable: restored,
      last_applied: null,
      proxy_udp: { ...closed.proxy_udp, generation: randomUUID() },
      rollback: { failed: unbind.update, restored },
    }
    await expect(
      routes.reconcile(unbind, verify, async () => ({
        ...proof,
        durable: prior,
      })),
    ).rejects.toMatchObject({ status: 409 })
    expect(await routes.reconcile(unbind, verify, async () => proof)).toBe('udp')
    await routes.releaseUdp(unbind, verify, async (command) => {
      expect(command.expected).toEqual(restored)
      expect(command.generation).toBe(proof.proxy_udp.generation)
      return { ...proof, proxy_udp: { ...proof.proxy_udp, phase: 'open' } }
    })
  })

  describe('proxy creation', () => {
    afterEach(() => jest.restoreAllMocks())

    async function reserve(udp: 'blocked' | 'proxy' = 'blocked') {
      const store = new ProxyBootStore(db, keys, repository, exchange)
      const runner = await db.getRepository(Runner).findOneByOrFail({ id: runnerId })
      box.state = BoxState.UNKNOWN
      box.pending = true
      await db.getRepository(Box).update(box.id, { state: box.state, pending: true })
      await db.transaction((tx) => store.reserve(tx, box, runner, 'corp', udp))
      const intent = await store.pending(box.id)
      if (!intent) throw new Error('missing boot intent')
      return { store, runner, intent, client: new ProxyRouteClient(runner, box.id, exchange) }
    }

    it('keeps a lost proxy prepare reply out of the ordinary V2 queue during synchronization', async () => {
      const { runner, store } = await reserve()
      await db.getRepository(Box).update(box.id, { image: 'alpine:3.21', cpu: 1, mem: 1, disk: 2 })
      const snapshot = await db.getRepository(Box).findOneByOrFail({ id: box.id })
      expect(snapshot.state).toBe(BoxState.UNKNOWN)
      expect(snapshot.desiredState).toBe(BoxDesiredState.STARTED)
      const jobs = new JobService(db.getRepository(Job), db.getRepository(Box), redis, {} as never)
      jest.spyOn(jobs, 'notifyRunner').mockResolvedValue(undefined)
      const adapter = new RunnerAdapterV2(repository, db.getRepository(Job), jobs)
      Object.assign(adapter, { config: { get: () => false } })
      await adapter.init(runner)
      const lockCode = new LockCode('legacy-sync')
      const request = jest.spyOn(exchange, 'request').mockRejectedValue(new Error('lost prepare reply'))
      const start = new BoxStartAction(
        { findOneOrFail: async () => runner } as never,
        { create: async () => adapter } as never,
        repository,
        { readNestedVirtualizationPolicy: async () => false, findOne: async () => ({ boxMetadata: {} }) } as never,
        { getOrThrow: () => 1 } as never,
        { getCode: async () => lockCode } as never,
        {} as never,
        { refFor: async () => snapshot.image } as never,
        {} as never,
        new ProxyBootService(store),
      )
      await start.run(snapshot, { lockCode }, true)
      const rows = await jobs.findJobsByBoxId(box.id)
      expect(rows).toEqual([])
      expect(request.mock.calls.map((call) => call[2])).toEqual(['prepare'])
      expect((await store.pending(box.id))?.phase).toBe('armed')
    })

    it('requires a keyring for pending passwordless grants but retires expired allocations without keys', async () => {
      const { store, runner, intent, client } = await reserve()
      const { key } = intent
      const digest = '1'.repeat(64)
      const request = { box_id: box.id, key, fingerprint: digest, operation: 'start' as const, native_id: 'native' }
      await store.transition(box.id, key, client, 'reserved', { phase: 'prepared', nativeId: 'native', start: digest })
      const keyless = new ProxyBootStore(db, new ProxyCredentialCipher(undefined), repository, exchange)
      await expect(keyless.authorize(runnerId, runner.apiKey, request)).rejects.toMatchObject({ status: 403 })
      expect((await store.pending(box.id))?.phase).toBe('prepared')
      await expect(store.authorize(runnerId, runner.apiKey, request)).resolves.toMatchObject({ start_claimed: true })
      await db.query(
        `UPDATE outbound_proxy_reference SET retry_at = now(), intent = intent || jsonb_build_object('deadline', now() - interval '1 second') WHERE box_id = $1`,
        [box.id],
      )
      expect((await keyless.expired()).map((item) => item.boxId)).toContain(box.id)
      const retire = { box_id: box.id, key, operation: 'retire' as const }
      await expect(keyless.authorize(runnerId, runner.apiKey, retire)).resolves.toMatchObject({ start_claimed: true })
      const cleanup = await keyless.retirementClient(box.id, key)
      await keyless.retired(box.id, key, cleanup, {
        box_id: box.id,
        receipt: {
          key,
          outcome: 'retired',
          nativeId: 'native',
          epoch: randomUUID(),
          generation: intent.generation,
          allocationClosed: true,
        },
      })
      expect(await store.hasReference(box.id)).toBe(false)
      expect((await db.getRepository(Box).findOneByOrFail({ id: box.id })).state).toBe(BoxState.ERROR)
    })

    it('rejects stale authentication, altered requests and missing native identity before giving out a route', async () => {
      const { store, runner, intent, client } = await reserve()
      const { key } = intent
      const digest = 'f'.repeat(64)
      const request = { box_id: box.id, key, fingerprint: digest, operation: 'start' as const, native_id: 'native' }
      await store.transition(box.id, key, client, 'reserved', { phase: 'prepared', nativeId: 'native', start: digest })
      await expect(store.authorize(runnerId, randomUUID(), request)).rejects.toMatchObject({ status: 403 })
      await expect(store.authorize(randomUUID(), runner.apiKey, request)).rejects.toMatchObject({ status: 403 })
      await expect(store.authorize(runnerId, runner.apiKey, { ...request, native_id: '' })).rejects.toMatchObject({
        status: 403,
      })
      await expect(
        store.authorize(runnerId, runner.apiKey, { ...request, fingerprint: '0'.repeat(64) }),
      ).rejects.toMatchObject({ status: 403 })
      expect((await store.pending(box.id))?.phase).toBe('prepared')
      const grant = await store.authorize(runnerId, runner.apiKey, request)
      expect(grant.route).toMatchObject({ scheme: 'https', host: 'example.test', port: 443 })
      await expect(store.authorize(runnerId, runner.apiKey, request)).rejects.toMatchObject({ status: 403 })
    })

    it('rechecks the restore lease once after download and before native import', async () => {
      const { runner } = await reserve()
      const response = exchange.request(runner, box.id, 'prepare', { restore: { targetBoxId: box.id } })
      const work = await exchange.poll(runner.id, runner.apiKey)
      if (!work) throw new Error('missing prepare')
      const { body, ...identity } = work
      const fingerprint = createHmac('sha256', Buffer.from(work.nonce, 'base64url')).update(body).digest('hex')
      const claim = { ...identity, fingerprint }
      const recheck = { ...claim, recheck: true }
      const grant = (request: typeof claim) => exchange.match(runner.id, runner.apiKey, request, 'grant')
      try {
        await expect(grant(recheck)).rejects.toMatchObject({ status: 403 })
        const first = await grant(claim)
        await expect(grant(recheck)).rejects.toMatchObject({ status: 403 })
        await exchange.issued(first)
        await expect(grant(claim)).rejects.toMatchObject({ status: 403 })
        const second = await grant(recheck)
        await exchange.issued(second)
        await expect(grant(recheck)).rejects.toMatchObject({ status: 403 })
      } finally {
        const pending = await exchange.match(runner.id, runner.apiKey, claim, 'complete')
        await exchange.complete(pending, runner.apiKey, null)
        await expect(response).rejects.toMatchObject({ status: 503 })
      }
    })

    it.each(['none', 'before issuance', 'after grant', 'after completion'] as const)(
      'polls a committed boot across API replicas and grants once with Redis loss %s',
      async (loss) => {
        const { store, runner, intent } = await reserve()
        const { key, generation } = intent
        const peer = new ProxyExchange(redis)
        const controller = new ProxyBootController(
          new ProxyBootStore(db, keys, repository, peer),
          new ProxyRouteService(db, keys, peer),
        )
        const context = { runnerId, runner, role: 'runner' } as RunnerContext
        const authorization = 'Bearer ' + runner.apiKey
        const capabilities = ['outbound-proxy-v1']
        const req = {} as Request
        await expect(controller.poll(context, authorization, { capabilities: [] }, req)).rejects.toMatchObject({
          status: 403,
        })
        const nativeId = 'native'
        const epoch = randomUUID()
        const boot = { key, generation, epoch, outcome: 'confirmed' }
        const binding = {
          registration_id: key.registration_id,
          registration_revision: key.registration_revision,
          epoch,
        }
        const marker = randomUUID()
        // Suspend only the sender's reply read. The second replica still authenticates,
        // claims and completes real work through Redis and PostgreSQL.
        const reply = Promise.withResolvers<string | null>()
        const send = exchange.request.bind(exchange)
        const requests = jest.spyOn(exchange, 'request').mockImplementation((...args) => {
          if (args[2] === 'start' && loss !== 'none') {
            const get = redis.get.bind(redis)
            jest
              .spyOn(redis, 'get')
              .mockImplementation((key) => (String(key).endsWith(':reply') ? reply.promise : get(key)))
          }
          return send(...args)
        })
        const pending = new ProxyBootService(store).start(box, runner, intent, { id: box.id, authToken: marker })
        const outcome = pending.then(
          () => 'started',
          () => 'uncertain',
        )
        const receipts = [
          ['prepare', { box_id: box.id, native_id: nativeId }],
          ['start', { box_id: box.id, receipt: { ...boot, nativeId } }],
          ...(loss !== 'none' ? [['receipt', { box_id: box.id, receipt: { ...boot, nativeId } }] as const] : []),
          [
            'release-gate',
            {
              box_id: box.id,
              native_id: nativeId,
              receipt: {
                boot,
                generation,
                closed: false,
                sealed: false,
                outbound: { snapshot: key.policy, binding },
              },
            },
          ],
        ] as const
        for (const [operation, result] of receipts) {
          const { work } = await controller.poll(context, authorization, { capabilities }, req)
          if (!work) throw new Error('no work')
          expect(work.operation).toBe(operation)
          expect(work.body).not.toContain('example.test')
          const sealed = await redis.get('proxy-poll:{' + runnerId + '}:' + work.id)
          expect(sealed).toBeTruthy()
          expect(sealed).not.toContain(marker)
          const { body, ...identity } = work
          const fingerprint = createHmac('sha256', Buffer.from(work.nonce, 'base64url')).update(body).digest('hex')
          const claim = { ...identity, fingerprint }
          const request = { ...claim, native_id: operation === 'prepare' ? undefined : nativeId }
          await expect(
            controller.authorize(context, authorization, { ...request, nonce: randomUUID() }),
          ).rejects.toMatchObject({ status: 403 })
          await expect(controller.complete(context, authorization, { claim, result })).rejects.toMatchObject({
            status: 403,
          })
          if (operation === 'start' && loss !== 'none') {
            const name = 'proxy-poll:{' + runnerId + '}:' + work.id
            const lose = async () => {
              await redis.del(name, name + ':grant', name + ':issued', name + ':reply')
            }
            if (loss === 'before issuance') {
              const issue = peer.issued.bind(peer)
              jest.spyOn(peer, 'issued').mockImplementationOnce(async (pendingGrant) => {
                await lose()
                return issue(pendingGrant)
              })
              await expect(controller.authorize(context, authorization, request)).rejects.toMatchObject({ status: 403 })
            } else {
              const grant = await controller.authorize(context, authorization, request)
              expect(grant).toMatchObject({ route: { host: 'example.test' } })
              if (loss === 'after completion') {
                await controller.complete(context, authorization, { claim, result })
                expect(await redis.exists(name + ':reply')).toBe(1)
              }
              await lose()
            }
            await expect(controller.complete(context, authorization, { claim, result })).rejects.toMatchObject({
              status: 403,
            })
            expect(await store.pending(box.id)).toMatchObject({ key, phase: 'claimed' })
            expect(await store.hasReference(box.id)).toBe(true)
            jest.mocked(redis.get).mockRestore()
            reply.reject(new Error('Redis connection lost'))
            continue
          }
          if (operation === 'receipt' && loss === 'before issuance') {
            await controller.authorize(context, authorization, request)
            await controller.complete(context, authorization, { claim, result: null })
            expect(await outcome).toBe('uncertain')
            expect(requests.mock.calls.map((call) => call[2])).toEqual(['prepare', 'start', 'receipt'])
            await db.query(
              `UPDATE outbound_proxy_reference SET retry_at = now(), intent = intent || jsonb_build_object('deadline', now() - interval '1 second') WHERE box_id = $1`,
              [box.id],
            )
            expect((await store.expired()).map((item) => item.boxId)).toContain(box.id)
            const client = await store.retirementClient(box.id, key)
            await store.retired(box.id, key, client, {
              box_id: box.id,
              receipt: { key, nativeId, outcome: 'retired', allocationClosed: true, noSpawn: true, epoch: null },
            })
            expect((await db.getRepository(Box).findOneByOrFail({ id: box.id })).state).toBe(BoxState.ERROR)
            expect(await store.hasReference(box.id)).toBe(false)
            return
          }
          const grant = await controller.authorize(context, authorization, request)
          await expect(
            controller.authorize(context, authorization, { ...request, recheck: true }),
          ).rejects.toMatchObject({ status: 403 })
          if (operation === 'start') expect(grant).toMatchObject({ route: { host: 'example.test' } })
          else expect(grant).not.toHaveProperty('route')
          await expect(controller.authorize(context, authorization, request)).rejects.toMatchObject({ status: 403 })
          if (operation === 'start') {
            // Simulate a cached authentication result after the token was revoked.
            await db.getRepository(Runner).update(runnerId, { apiKey: randomUUID() })
            try {
              await expect(controller.complete(context, authorization, { claim, result })).rejects.toMatchObject({
                status: 403,
              })
            } finally {
              await db.getRepository(Runner).update(runnerId, { apiKey: runner.apiKey })
            }
          }
          await controller.complete(context, authorization, { claim, result })
          await expect(controller.complete(context, authorization, { claim, result })).rejects.toMatchObject({
            status: 403,
          })
        }
        await pending
        expect(requests.mock.calls.map((call) => call[2])).toEqual(receipts.map(([op]) => op))
        expect((await db.getRepository(Box).findOneByOrFail({ id: box.id })).state).toBe(BoxState.STARTED)
      },
      15_000,
    )

    const vm = process.env.BOXLITE_TEST_V2_PROXY_VM === '1' ? it : it.skip
    vm.each(['blocked', 'proxy'] as const)(
      'boots and stops a real V2 guest over the control plane HTTPS poll with UDP %s',
      async (udp) => {
        const expectedPolicy = udp === 'proxy' ? { ...policy, udp } : policy
        const runner = await db.getRepository(Runner).findOneByOrFail({ id: runnerId })
        const store = new ProxyBootStore(db, keys, repository, exchange)
        const routes = new ProxyRouteService(db, keys, exchange)
        await withV2Runner(runner, store, routes, async () => {
          await db.getRepository(Runner).update(runner.id, { lastChecked: new Date() })
          runner.lastChecked = new Date()
          const client = new ProxyRouteClient(runner, box.id, exchange)
          await client.checkSupport(['prepare', 'start', 'receipt', 'release-gate', 'retire'])
          expect(client.supportsUdp).toBe(true)
          const { intent } = await reserve(udp)
          const jobs = { createJob: jest.fn() }
          const adapter = new RunnerAdapterV2(repository, {} as never, jobs as never)
          Object.assign(adapter, { config: { get: () => false } })
          await adapter.init(runner)
          Object.assign(box, { cpu: 1, mem: 1, disk: 2, entrypoint: ['sleep'], cmd: ['3600'] })
          const config = await adapter.createParameters(box, 'alpine:3.21')
          const boots = new ProxyBootService(store)
          await boots.start(box, runner, intent, config)
          expect(box.state).toBe(BoxState.STARTED)
          expect(await store.boundProxies([box])).toEqual(new Map([[box.id, { proxy: 'corp', udp }]]))
          const [pin] = await db.query(
            "SELECT runtime_epoch FROM outbound_proxy_reference WHERE box_id=$1 AND kind='committed'",
            [box.id],
          )
          const live = await client.send({ operation: 'inspect' }, pin.runtime_epoch)
          expect(live.owner?.key).toEqual(intent.key)
          const checkUdp = (proof: RouteObservation) => {
            if (udp === 'blocked') expect(proof.proxy_udp).toBeUndefined()
            else expect(proof.proxy_udp).toEqual({ epoch: proof.epoch, generation: expect.any(String), phase: 'open' })
          }
          checkUdp(live)
          const changed = await routes.replace(box, organizationId, policy)
          expect(changed.outboundAllowNet).toEqual(policy.allow_net)
          const after = await client.send({ operation: 'inspect' }, pin.runtime_epoch)
          checkUdp(after)
          expect(after.installed?.snapshot.policy).toEqual(expectedPolicy)
          expect(after.installed?.binding).toEqual(live.installed?.binding)
          expect(after.owner?.nativeId).toEqual(live.owner?.nativeId)
          await db.getRepository(Box).update(box.id, { pending: true, desiredState: BoxDesiredState.STOPPED })
          await boots.stopIfBound(box, runner)
          expect(box.state).toBe(BoxState.STOPPED)
          await db.getRepository(Box).update(box.id, { pending: true, desiredState: BoxDesiredState.STARTED })
          Object.assign(box, { pending: true, desiredState: BoxDesiredState.STARTED })
          await boots.restartIfBound(box, runner)
          expect(box.state).toBe(BoxState.STARTED)
          const [restarted] = await db.query(
            "SELECT runtime_epoch FROM outbound_proxy_reference WHERE box_id=$1 AND kind='committed'",
            [box.id],
          )
          expect(restarted.runtime_epoch).not.toEqual(pin.runtime_epoch)
          const next = await new ProxyRouteClient(runner, box.id, exchange).send(
            { operation: 'inspect' },
            restarted.runtime_epoch,
          )
          checkUdp(next)
          expect(next.installed?.snapshot.policy).toEqual(expectedPolicy)
          expect(next.owner?.nativeId).toBe(live.owner?.nativeId)
          expect(next.installed?.binding?.registration_revision).toBe(live.installed?.binding?.registration_revision)
          const registry = new ProxyRegistryStore(db, keys)
          await registry.onModuleInit()
          const name = `vm-switch-${udp}`
          const replacement = await registry.create(
            organizationId,
            proxyCreate({
              name,
              url: 'https://replacement.example:443',
              credential: { username: 'fixture', password: randomUUID() },
            }),
          )
          expect(replacement.url).toBe('https://replacement.example')
          await routes.replace(box, organizationId, { proxy: name })
          const current = new ProxyRouteClient(runner, box.id, exchange)
          const inspect = () => current.send({ operation: 'inspect' }, restarted.runtime_epoch)
          const switched = await inspect()
          checkUdp(switched)
          expect(switched.installed?.snapshot.policy).toEqual(expectedPolicy)
          expect(switched.installed?.binding?.registration_id).not.toEqual(registration)
          expect(await store.boundProxies([box])).toEqual(new Map([[box.id, { proxy: name, udp }]]))
          await registry.update(organizationId, name, {
            ...(await registry.get(organizationId, name)),
            credential: { username: 'fixture', password: randomUUID() },
          })
          await routes.rotate()
          const rotated = await inspect()
          checkUdp(rotated)
          expect(rotated.installed?.binding?.registration_revision).toBe('2')
          expect(rotated.owner?.nativeId).toBe(live.owner?.nativeId)
          await routes.replace(box, organizationId, { proxy: null })
          const direct = await inspect()
          expect(direct.proxy_udp).toBeUndefined()
          expect(direct.installed?.binding).toBeNull()
          expect(direct.installed?.snapshot.policy).toEqual(policy)
          expect(direct.unbind_settlement).toBeNull()
          expect(await store.boundProxies([box])).toEqual(new Map())
          await routes.replace(box, organizationId, { proxy: 'corp' })
          expect((await inspect()).installed?.binding?.registration_id).toBe(registration)
          await routes.replace(box, organizationId, { ...policy, udp: 'proxy' })
          const enabled = await inspect()
          expect(enabled.proxy_udp?.phase).toBe('open')
          await routes.replace(box, organizationId, { ...policy, udp: 'blocked' })
          expect((await inspect()).proxy_udp).toBeUndefined()
          await db.getRepository(Box).update(box.id, { pending: true, desiredState: BoxDesiredState.DESTROYED })
          await boots.stopIfBound(box, runner)
          expect(box.state).toBe(BoxState.DESTROYED)
          expect(await store.hasReference(box.id)).toBe(false)
          expect(jobs.createJob).not.toHaveBeenCalled()
        })
      },
      160_000,
    )

    async function started(interruption?: 'before-publish' | 'after-publish') {
      const { store, runner, intent, client } = await reserve()
      const { key, generation } = intent
      const nativeId = 'native'
      const epoch = randomUUID()
      const boot = { key, generation, epoch, outcome: 'confirmed' }
      const proof = {
        box_id: box.id,
        native_id: nativeId,
        receipt: {
          boot,
          generation,
          closed: false,
          sealed: false,
          outbound: {
            snapshot: key.policy,
            binding: {
              registration_id: key.registration_id,
              registration_revision: key.registration_revision,
              epoch,
            },
          },
        },
      }
      const publish = repository.publishCommittedUpdate.bind(repository)
      const events = jest.spyOn(repository, 'publishCommittedUpdate')
      let published = 0
      if (interruption)
        events.mockImplementationOnce(async (...args) => {
          if (interruption === 'after-publish') {
            await publish(...args)
            published++
          }
          throw new Error('publication interrupted')
        })
      const operations: string[] = []
      jest.spyOn(exchange, 'request').mockImplementation(async (_, __, op, data, secret) => {
        const body = JSON.stringify(data)
        const fingerprint = secret
          ? createHmac('sha256', Buffer.from(secret, 'base64url')).update(body).digest('hex')
          : undefined
        operations.push(op)
        if (op === 'release-gate') {
          const invalid = { ...proof, receipt: { ...proof.receipt, generation: randomUUID() } }
          await expect(store.finish(box.id, key, client, invalid)).rejects.toMatchObject({ status: 409 })
          return proof
        }
        if (op !== 'prepare' && op !== 'start' && op !== 'receipt') throw new Error('unexpected operation')
        const request = JSON.parse(body)
        const grant = await store.authorize(runnerId, runner.apiKey, {
          operation: op,
          key: request.key ?? request,
          box_id: box.id,
          native_id: op === 'prepare' ? '' : nativeId,
          fingerprint,
        })
        if (op === 'prepare') return { box_id: box.id, native_id: nativeId }
        if (op === 'start' && grant.route) throw new Error('lost start reply')
        return { box_id: box.id, receipt: { ...boot, nativeId } }
      })
      const start = new ProxyBootService(store).start(box, runner, intent, { id: box.id })
      if (interruption) await expect(start).rejects.toThrow('publication interrupted')
      else await start
      expect(operations).toEqual(['prepare', 'start', 'receipt', 'release-gate'])
      const saved = await db.getRepository(Box).findOneByOrFail({ id: box.id })
      expect(saved).toMatchObject({ state: BoxState.STARTED, pending: false })
      const peer = new ProxyBootStore(db, keys, repository, exchange)
      await expect(peer.finish(box.id, key, client, proof)).rejects.toMatchObject({ status: 409 })
      expect(events).toHaveBeenCalledTimes(1)
      if (interruption) expect(published).toBe(interruption === 'before-publish' ? 0 : 1)
      expect(
        await db.query('SELECT kind, runtime_epoch FROM outbound_proxy_reference WHERE box_id = $1', [box.id]),
      ).toEqual([{ kind: 'committed', runtime_epoch: epoch }])
      return { store, runner, client, boot, nativeId }
    }

    it.each(['before-publish', 'after-publish'] as const)(
      'does not republish STARTED on replay after %s interruption',
      async (interruption) => {
        await started(interruption)
      },
    )

    it('starts once after a lost response and reports only the committed name to its organization', async () => {
      const { store } = await started()
      expect(await store.boundProxies([box])).toEqual(new Map([[box.id, { proxy: 'corp', udp: 'blocked' }]]))
      const other = Object.assign(new Box('us', randomUUID()), { id: box.id, organizationId: randomUUID() })
      expect(await store.boundProxies([other])).toEqual(new Map())
    })

    it('retains the native allocation for restart, mounts volumes and refuses stale retirement after restart', async () => {
      const { store, runner, client, boot, nativeId } = await started()
      const service = new ProxyBootService(store)
      const desired = async (desiredState: BoxDesiredState) => {
        await db.getRepository(Box).update(box.id, { desiredState, pending: true })
        Object.assign(box, { desiredState, pending: true })
      }
      await desired(BoxDesiredState.STOPPED)
      const oldProof = { box_id: box.id, receipt: { ...boot, nativeId, outcome: 'retired' } }
      const fetch = jest.spyOn(exchange, 'request')
      fetch.mockImplementationOnce(async (_, __, op, data) => {
        expect(op).toBe('retire')
        const grant = await store.authorize(runnerId, runner.apiKey, {
          operation: 'retire',
          box_id: box.id,
          native_id: nativeId,
          key: JSON.parse(JSON.stringify(data)),
        })
        expect(grant).toMatchObject({ preserve_allocation: true, epoch: boot.epoch })
        return oldProof
      })
      await service.stopIfBound(box, runner)
      expect(box.state).toBe(BoxState.STOPPED)
      expect(await store.boundProxies([box])).toEqual(new Map([[box.id, { proxy: 'corp', udp: 'blocked' }]]))
      await desired(BoxDesiredState.STARTED)
      box.volumes = [{ volumeId: 'vol-123', mountPath: '/work', subpath: 'src', readOnly: true }]
      const epoch = randomUUID()
      const calls: string[] = []
      fetch.mockImplementation(async (_, __, operation, data, secret) => {
        calls.push(operation)
        if (operation === 'probe')
          return {
            runner_id: runnerId,
            version: 1,
            operations: [
              'managed-route',
              'live-binding-v1',
              'restart-volumes',
              'start',
              'receipt',
              'release-gate',
              'retire',
            ],
          }
        const raw = JSON.stringify(data)
        const request = JSON.parse(raw)
        const { key } = request
        if (operation === 'release-gate') {
          const { generation } = request
          return {
            box_id: box.id,
            native_id: nativeId,
            receipt: {
              boot: { key, epoch, generation, outcome: 'confirmed' },
              generation,
              closed: false,
              sealed: false,
              outbound: {
                snapshot: key.policy,
                binding: {
                  registration_id: key.registration_id,
                  registration_revision: key.registration_revision,
                  epoch,
                },
              },
            },
          }
        }
        expect(request.restart).toBe(true)
        expect(request.restart_volumes).toEqual(box.volumes)
        expect(key.attempt_id).not.toEqual(boot.key.attempt_id)
        expect(key.registration_revision).toBe(boot.key.registration_revision)
        expect(key.policy.policy).toEqual(boot.key.policy.policy)
        if (!secret) throw new Error('missing restart authorization key')
        const fingerprint = createHmac('sha256', Buffer.from(secret, 'base64url')).update(raw).digest('hex')
        const grant = await store.authorize(runnerId, runner.apiKey, {
          operation: 'start',
          key,
          box_id: box.id,
          native_id: nativeId,
          fingerprint,
        })
        expect(grant.route?.host).toBe('example.test')
        return {
          box_id: box.id,
          receipt: { key, nativeId, epoch, generation: request.recovery_generation, outcome: 'confirmed' },
        }
      })
      await service.restartIfBound(box, runner)
      expect(calls).toEqual(['probe', 'start', 'release-gate'])
      expect(box.state).toBe(BoxState.STARTED)
      await desired(BoxDesiredState.DESTROYED)
      await expect(store.stopped(box.id, boot.key, client, oldProof)).rejects.toMatchObject({ status: 409 })
      const [pin] = await db.query(
        "SELECT intent FROM outbound_proxy_reference WHERE box_id = $1 AND kind = 'committed'",
        [box.id],
      )
      expect(pin.intent.epoch).toBe(epoch)
      const key = await store.stopTarget(box.id, runnerId, client)
      const retirement = { key, nativeId, epoch, generation: pin.intent.generation, outcome: 'retired' }
      await expect(store.stopped(box.id, key, client, { box_id: box.id, receipt: retirement })).rejects.toMatchObject({
        status: 409,
      })
      const deleted = await store.stopped(box.id, key, client, {
        box_id: box.id,
        receipt: { ...retirement, allocationClosed: true },
      })
      expect(deleted.state).toBe(BoxState.DESTROYED)
      expect(await store.hasReference(box.id)).toBe(false)
    })

    it('rolls back STARTED and the activity write if confirmation crosses the deadline', async () => {
      const { store, runner, intent, client } = await reserve()
      const { key, generation } = intent
      const fingerprint = 'a'.repeat(64)
      const epoch = randomUUID()
      await store.transition(box.id, key, client, 'reserved', {
        phase: 'prepared',
        nativeId: 'native',
        start: fingerprint,
      })
      await store.authorize(runnerId, runner.apiKey, {
        box_id: box.id,
        operation: 'start',
        key,
        fingerprint,
        native_id: 'native',
      })
      await store.transition(box.id, key, client, 'claimed', { phase: 'opening', epoch })
      const events = jest.spyOn(repository, 'publishCommittedUpdate')
      const proof = {
        box_id: box.id,
        native_id: 'native',
        receipt: {
          boot: { key, generation, epoch, outcome: 'confirmed' },
          generation,
          closed: false,
          sealed: false,
          outbound: {
            snapshot: key.policy,
            binding: {
              registration_id: key.registration_id,
              registration_revision: key.registration_revision,
              epoch,
            },
          },
        },
      }
      const keyless = new ProxyBootStore(db, new ProxyCredentialCipher(undefined), repository, exchange)
      await expect(keyless.finish(box.id, key, client, proof)).rejects.toMatchObject({ status: 409 })
      expect((await keyless.pending(box.id))?.phase).toBe('opening')
      expect(events).not.toHaveBeenCalled()
      // A sequence is visible even when the blocked transaction rolls back.
      await db.query(`
        CREATE SEQUENCE activity_started;
        CREATE FUNCTION wait_until_expiry() RETURNS trigger AS $$
        BEGIN
          PERFORM nextval('activity_started');
          PERFORM pg_sleep_until((SELECT (intent->>'deadline')::timestamptz
            FROM outbound_proxy_reference WHERE box_id = NEW."boxId" AND kind = 'pending'));
          RETURN NEW;
        END $$ LANGUAGE plpgsql;
        CREATE TRIGGER hold_activity BEFORE INSERT ON box_last_activity
          FOR EACH ROW EXECUTE FUNCTION wait_until_expiry();
      `)
      try {
        await db.query(
          `UPDATE outbound_proxy_reference SET intent = intent ||
          jsonb_build_object('deadline', clock_timestamp() + interval '500 milliseconds') WHERE box_id = $1`,
          [box.id],
        )
        await expect(store.finish(box.id, key, client, proof)).rejects.toMatchObject({ status: 409 })
        expect(await db.query('SELECT is_called FROM activity_started')).toEqual([{ is_called: true }])
        expect(await db.getRepository(Box).findOneByOrFail({ id: box.id })).toMatchObject({
          state: BoxState.UNKNOWN,
          pending: true,
        })
        expect(await db.query('SELECT 1 FROM box_last_activity WHERE "boxId" = $1', [box.id])).toEqual([])
        expect((await store.pending(box.id))?.phase).toBe('opening')
        expect(events).not.toHaveBeenCalled()
      } finally {
        await db.query(
          'DROP TRIGGER hold_activity ON box_last_activity; DROP FUNCTION wait_until_expiry(); DROP SEQUENCE activity_started',
        )
      }
    })

    it('recovers an expired allocation after restart only with matching closure evidence', async () => {
      const { store, intent, client } = await reserve()
      const { key } = intent
      await db.query(
        `UPDATE outbound_proxy_reference SET retry_at = now(), intent = intent || jsonb_build_object('deadline', now() - interval '1 second') WHERE box_id = $1`,
        [box.id],
      )
      await expect(store.transition(box.id, key, client, 'reserved', { phase: 'armed' })).rejects.toMatchObject({
        status: 409,
      })
      const restarted = new ProxyBootStore(db, keys, repository, exchange)
      const jobs = await restarted.expired()
      expect(jobs.map((j) => j.boxId)).toContain(box.id)
      const owner = await restarted.retirementClient(box.id, key)
      const receipt = { key, outcome: 'retired', epoch: null, noSpawn: true }
      await expect(restarted.retired(box.id, key, owner, { box_id: box.id, receipt })).rejects.toMatchObject({
        status: 409,
      })
      expect(await restarted.hasReference(box.id)).toBe(true)
      await restarted.retired(box.id, key, owner, { box_id: box.id, receipt: { ...receipt, allocationClosed: true } })
      expect(await restarted.hasReference(box.id)).toBe(false)
      expect(await db.getRepository(Box).findOneByOrFail({ id: box.id })).toMatchObject({
        state: BoxState.ERROR,
        pending: false,
      })
    })
  })

  describe('V2 live route delivery', () => {
    afterEach(() => jest.restoreAllMocks())

    it.each([{ apiVersion: '0' }, { capabilities: [] as string[] }, { lastChecked: new Date(0) }])(
      'refuses an ineligible owner before sending anything (%p)',
      async (change) => {
        const runner = await db.getRepository(Runner).findOneByOrFail({ id: runnerId })
        const send = jest.spyOn(exchange, 'request')
        await db.getRepository(Runner).update(runnerId, change)
        await expect(
          new ProxyRouteService(db, keys, exchange).replace(box, organizationId, { proxy: 'corp' }),
        ).rejects.toMatchObject({ status: 409 })
        const store = new ProxyBootStore(db, keys, repository, exchange)
        await expect(
          db.transaction((tx) => store.reserve(tx, Object.assign(box, { state: BoxState.UNKNOWN }), runner, 'corp')),
        ).rejects.toMatchObject({ status: 409 })
        expect(send).not.toHaveBeenCalled()
        expect(await db.query('SELECT 1 FROM outbound_proxy_reference WHERE box_id = $1', [box.id])).toEqual([])
      },
    )

    it('keeps a direct Box unreserved on an incompatible Runner', async () => {
      const call = jest.spyOn(exchange, 'request').mockResolvedValue({
        runner_id: runnerId,
        version: 1,
        operations: ['managed-route'],
      })
      await expect(
        new ProxyRouteService(db, keys, exchange).replace(box, organizationId, { proxy: 'corp' }),
      ).rejects.toMatchObject({ status: 409 })
      expect(call).toHaveBeenCalledTimes(1)
      expect(await db.query('SELECT kind FROM outbound_proxy_reference WHERE box_id = $1', [box.id])).toEqual([])
    })

    it('refuses incomplete retirement identity before creating a pin', async () => {
      const fetch = jest
        .spyOn(exchange, 'request')
        .mockResolvedValueOnce({ runner_id: runnerId, version: 1, operations: ['managed-route', 'live-binding-v1'] })
        .mockResolvedValueOnce({ box_id: box.id, native_id: 'native', receipt: observation() })
      await expect(
        new ProxyRouteService(db, keys, exchange).replace(box, organizationId, { proxy: 'corp' }),
      ).rejects.toMatchObject({ status: 503 })
      expect(fetch).toHaveBeenCalledTimes(2)
      expect(await db.query('SELECT 1 FROM outbound_proxy_reference WHERE box_id = $1', [box.id])).toEqual([])
    })

    async function bindPrivate(name: string) {
      const registry = new ProxyRegistryStore(db, keys)
      await registry.onModuleInit()
      const credential = { username: 'fixture', password: randomUUID() }
      await registry.create(organizationId, { name, url: 'socks5://proxy.example', credential })
      let observed = observation()
      const boot = directBoot()
      const sends: Array<{ operation: string; phase: string; credential?: unknown }> = []
      jest.spyOn(exchange, 'request').mockImplementation(async (runner, id, op, data) => {
        if (op === 'probe') return { runner_id: runnerId, version: 1, operations: ['managed-route', 'live-binding-v1'] }
        const raw = JSON.stringify(data)
        expect(raw).not.toContain(credential.password)
        const grant = await new ProxyRouteService(db, keys, exchange).verifyPoll(
          id,
          runner.id,
          raw,
          'grant',
          async () => runner,
        )
        const command = grant.applied_command ?? JSON.parse(raw).command
        const [row] = await db.query(
          "SELECT intent->>'phase' AS phase FROM outbound_proxy_reference WHERE box_id = $1 AND kind = 'pending'",
          [box.id],
        )
        sends.push({ operation: command.operation, phase: row?.phase, credential: command.route?.credential })
        if (command.operation === 'prepare') {
          observed = { ...observed, pending_attempt: command.update.attempt_id }
        } else if (command.operation === 'apply') {
          const [pending] = await db.query(
            "SELECT intent->'update' AS change FROM outbound_proxy_reference WHERE box_id = $1 AND kind = 'pending'",
            [box.id],
          )
          observed = Object.assign(applied({ ...assignment(), update: pending.change }), {
            drained_attempt: pending.change.attempt_id,
          })
          throw new Error('response lost')
        }
        return { box_id: box.id, native_id: 'native', receipt: { ...observed, boot } }
      })
      await new ProxyRouteService(db, keys, exchange).replace(box, organizationId, { proxy: name })
      return { registry, sends, credential, boot }
    }

    it('hands a running Box to the rotated version without replacing its owner or replaying an old selection', async () => {
      const name = 'rotating'
      const { registry, sends, boot } = await bindPrivate(name)
      const routes = new ProxyRouteStore(db)
      const replacement = { username: 'replacement', password: randomUUID() }
      await registry.update(organizationId, name, {
        ...(await registry.get(organizationId, name)),
        credential: replacement,
      })
      const due = () =>
        db.query(
          'UPDATE outbound_proxy_registration SET rollout_check_after = now() WHERE name = $1 AND organization_id = $2',
          [name, organizationId],
        )
      const tickets = await Promise.all([routes.claimRotations(), routes.claimRotations()])
      const claimed = tickets.flat().filter((item) => item.box_id === box.id)
      expect(claimed).toHaveLength(1)
      await due()
      await new ProxyRouteService(db, keys, exchange).rotate()
      expect(sends.filter((send) => send.operation === 'apply').at(-1)?.credential).toEqual(replacement)
      const pins = await db.query('SELECT kind, revision, intent FROM outbound_proxy_reference WHERE box_id = $1', [
        box.id,
      ])
      expect(pins).toMatchObject([
        { kind: 'committed', revision: 2, intent: { key: boot.key, generation: boot.generation } },
      ])
      expect(JSON.stringify(pins)).not.toContain(replacement.password)
      await registry.retireRevision(organizationId, name, 1)
      const inspect = jest.fn()
      await expect(routes.reserve(assignment(), { proxy: name }, inspect, claimed[0])).rejects.toMatchObject({
        status: 409,
      })
      expect(inspect).not.toHaveBeenCalled()
      await due()
      await new ProxyRouteService(db, keys, exchange).rotate()
      expect(sends.filter((send) => send.operation === 'apply')).toHaveLength(2)
      expect(await db.query('SELECT rollout_pending FROM outbound_proxy_registration WHERE name = $1', [name])).toEqual(
        [{ rollout_pending: false }],
      )
    })

    it('delivers a pinned credential only after authorization and recovers a lost reply without a second apply', async () => {
      const { sends, credential, boot } = await bindPrivate('private')
      expect(sends.filter((send) => send.operation === 'apply')).toEqual([
        { operation: 'apply', phase: 'authorized', credential },
      ])
      expect(sends.filter((send) => send.operation !== 'apply').every((send) => !send.credential)).toBe(true)
      const rows = await db.query('SELECT * FROM outbound_proxy_reference WHERE box_id = $1', [box.id])
      expect(rows).toMatchObject([
        {
          kind: 'committed',
          revision: 1,
          intent: {
            phase: 'running',
            generation: boot.generation,
            key: boot.key,
            nativeId: 'native',
          },
        },
      ])
      expect(JSON.stringify(rows)).not.toContain(credential.password)
      const store = new ProxyBootStore(db, keys, repository, exchange)
      const runner = await db.getRepository(Runner).findOneByOrFail({ id: runnerId })
      const client = new ProxyRouteClient(runner, box.id, exchange, true)
      await db.getRepository(Box).update(box.id, { desiredState: BoxDesiredState.STOPPED, pending: true })
      const key = await store.stopTarget(box.id, runnerId, client)
      expect(key).toEqual(boot.key)
      const stopped = await store.stopped(box.id, key, client, {
        box_id: box.id,
        receipt: { ...boot, outcome: 'retired', nativeId: 'native' },
      })
      expect(stopped.state).toBe(BoxState.STOPPED)
    })
  })

  it('rechecks ownership and the exact reservation before authorizing delivery once', async () => {
    const routes = new ProxyRouteStore(db)
    const reserved = await routes.reserve(assignment(), { proxy: 'corp' }, async () => observation())
    const verify = jest.fn().mockRejectedValueOnce(new Error('stale process'))
    await expect(routes.authorize(reserved, verify)).rejects.toThrow('stale process')
    const wrong = structuredClone(reserved)
    wrong.update.candidate.snapshot.policy.allow_net = []
    await expect(routes.authorize(wrong, verify)).rejects.toMatchObject({ status: 409 })
    await routes.authorize(reserved, verify)
    await expect(routes.authorize(reserved, verify)).rejects.toMatchObject({ status: 409 })
    await db.getRepository(Box).update(box.id, { runnerId: randomUUID() })
    await expect(routes.confirm(reserved, applied(reserved), verify)).rejects.toMatchObject({ status: 409 })
    expect(await db.query('SELECT kind FROM outbound_proxy_reference WHERE box_id = $1', [box.id])).toEqual([
      { kind: 'pending' },
    ])
  })

  it('refuses delivery when the stored reference points to a different revision', async () => {
    const routes = new ProxyRouteStore(db)
    const reserved = await routes.reserve(assignment(), { proxy: 'corp' }, async () => observation())
    await db.query(
      `INSERT INTO outbound_proxy_revision (organization_id, registration_id, revision, url)
      VALUES ($1, $2, 3, 'https://third.example.test')`,
      [organizationId, registration],
    )
    await db.query('UPDATE outbound_proxy_reference SET revision = 3 WHERE box_id = $1', [box.id])
    await expect(routes.authorize(reserved, jest.fn())).rejects.toMatchObject({ status: 409 })
    expect(
      await db.query("SELECT intent->>'phase' AS phase FROM outbound_proxy_reference WHERE box_id = $1", [box.id]),
    ).toEqual([{ phase: 'reserved' }])
  })

  it('keeps both pinned revisions through a lost switch reply and retains the old one after recovery', async () => {
    const routes = new ProxyRouteStore(db)
    const verify = jest.fn()
    const first = await routes.reserve(assignment(), { proxy: 'corp' }, async () => observation())
    await routes.authorize(first, verify)
    await routes.confirm(first, applied(first), verify)
    await db.query(
      `INSERT INTO outbound_proxy_revision (organization_id, registration_id, revision, url)
      VALUES ($1, $2, 2, 'https://second.example.test')`,
      [organizationId, registration],
    )
    await db.query('UPDATE outbound_proxy_registration SET current_revision = 2 WHERE id = $1', [registration])
    const next = await routes.reserve(assignment(), { proxy: 'corp' }, async () => applied(first))
    await routes.authorize(next, verify)
    const pins = () =>
      db.query('SELECT kind, revision FROM outbound_proxy_reference WHERE box_id = $1 ORDER BY revision', [box.id])
    const invalid = { ...applied(next), last_applied: first.update }
    await expect(routes.confirm(next, invalid, verify)).rejects.toMatchObject({ status: 409 })
    expect(await pins()).toEqual([
      { kind: 'committed', revision: 1 },
      { kind: 'pending', revision: 2 },
    ])
    await routes.confirm(next, applied(next), verify)
    expect(await pins()).toEqual([
      { kind: 'retained', revision: 1 },
      { kind: 'committed', revision: 2 },
    ])
    await expect(
      db.query('DELETE FROM outbound_proxy_revision WHERE registration_id = $1 AND revision = 1', [registration]),
    ).rejects.toMatchObject({ code: '23503' })
  })

  async function prepareUnbind(routes: ProxyRouteStore) {
    const first = await routes.reserve(assignment(), { proxy: 'corp' }, async () => observation())
    await routes.authorize(first, jest.fn())
    await routes.confirm(first, applied(first), jest.fn())
    const unbind = await routes.reserve(assignment(), { proxy: null }, async () => applied(first))
    await routes.authorize(unbind, jest.fn())
    return unbind
  }

  it('replays the exact release after a lost reply and a controller restart', async () => {
    const routes = new ProxyRouteStore(db)
    const unbind = await prepareUnbind(routes)
    const attempt = unbind.update.attempt_id
    await routes.confirm(unbind, { ...applied(unbind), unbind_settlement: attempt }, jest.fn())
    const due = () =>
      db.query("UPDATE outbound_proxy_reference SET retry_at = now() WHERE box_id = $1 AND kind = 'pending'", [box.id])
    const commands: unknown[] = []
    const fetch = jest.spyOn(exchange, 'request').mockImplementation(async (runner, id, op, data) => {
      if (op === 'probe') return { runner_id: runnerId, version: 1, operations: ['managed-route', 'live-binding-v1'] }
      commands.push(data)
      if (commands.length === 1) throw new Error('lost reply')
      return {
        box_id: box.id,
        native_id: 'native',
        receipt: { ...applied(unbind), drained_attempt: attempt, boot: directBoot() },
      }
    })
    try {
      await due()
      await new ProxyRouteService(db, keys, exchange).retryUnbind()
      expect(await routes.pendingUnbind(assignment(), jest.fn())).toEqual(unbind)
      expect(await routes.claimReleases()).toEqual([])
      await due()
      await new ProxyRouteService(db, keys, exchange).retryUnbind()
      const expected = {
        command: {
          operation: 'settle_unbind',
          attempt_id: attempt,
          revision: unbind.update.candidate.snapshot.revision,
        },
        epoch: unbind.epoch,
        runner_id: runnerId,
      }
      expect(commands).toEqual([expected, expected])
      expect(await db.query('SELECT kind FROM outbound_proxy_reference WHERE box_id = $1', [box.id])).toEqual([])
    } finally {
      fetch.mockRestore()
    }
  })

  it.each([true, false])('retires the unbound pin only for an exact drain receipt (matches %p)', async (matches) => {
    const routes = new ProxyRouteStore(db)
    const unbind = await prepareUnbind(routes)
    const attempt = unbind.update.attempt_id
    await routes.confirm(
      unbind,
      { ...applied(unbind), unbind_settlement: attempt, drained_attempt: attempt },
      jest.fn(),
    )
    const receipt = { ...applied(unbind), drained_attempt: matches ? attempt : randomUUID() }
    await routes.settleUnbind(unbind, receipt, jest.fn())
    const pins = await db.query('SELECT kind FROM outbound_proxy_reference WHERE box_id = $1', [box.id])
    expect(pins).toEqual(matches ? [] : [{ kind: 'retained' }])
    if (matches) {
      const next = await routes.reserve(assignment(), { proxy: 'corp' }, async () => receipt)
      expect(next.update.predecessor).toEqual(unbind.update.candidate)
    }
  })

  it('rejects an unbind that reports direct traffic already open before Cloud commits', async () => {
    const routes = new ProxyRouteStore(db)
    const unbind = await prepareUnbind(routes)
    await expect(routes.confirm(unbind, applied(unbind), jest.fn())).rejects.toMatchObject({ status: 409 })
  })

  it('commits the exact closed unbind with a retryable release and the original pin', async () => {
    const routes = new ProxyRouteStore(db)
    const unbind = await prepareUnbind(routes)
    const closed = { ...applied(unbind), unbind_settlement: unbind.update.attempt_id }
    await routes.confirm(unbind, closed, jest.fn())
    expect(
      await db.query(
        `SELECT kind, revision, intent->>'phase' AS phase, retry_at IS NOT NULL AS retry
       FROM outbound_proxy_reference WHERE box_id = $1 ORDER BY kind`,
        [box.id],
      ),
    ).toEqual([
      { kind: 'pending', revision: 1, phase: 'release', retry: true },
      { kind: 'retained', revision: 1, phase: null, retry: false },
    ])
  })

  it('replays only the committed unbind across restart and keeps its pin after release', async () => {
    const routes = new ProxyRouteStore(db)
    const unbind = await prepareUnbind(routes)
    const verified = jest.fn()
    expect(await routes.pendingUnbind(assignment(), verified)).toBeNull()
    expect(verified).not.toHaveBeenCalled()
    const closed = { ...applied(unbind), unbind_settlement: unbind.update.attempt_id }
    await routes.confirm(unbind, closed, verified)
    expect(await routes.pendingUnbind(assignment(), verified)).toEqual(unbind)
    await db.query(
      `UPDATE outbound_proxy_reference SET intent = jsonb_set(intent, '{deadline}', to_jsonb(now() - interval '1 minute'))
       WHERE box_id = $1 AND kind = 'pending'`,
      [box.id],
    )
    const restarted = new ProxyRouteStore(db)
    expect(await restarted.pendingUnbind({ ...assignment(), epoch: 'successor' }, verified)).toBeNull()
    await expect(
      restarted.pendingUnbind(assignment(), async () => {
        throw new Error('assignment revoked')
      }),
    ).rejects.toThrow('assignment revoked')
    await expect(restarted.settleUnbind(unbind, closed, verified)).rejects.toMatchObject({ status: 409 })
    const stale = structuredClone(unbind)
    stale.update.attempt_id = randomUUID()
    await expect(restarted.settleUnbind(stale, applied(stale), verified)).rejects.toMatchObject({ status: 409 })
    expect(await restarted.pendingUnbind(assignment(), verified)).toEqual(unbind)
    await restarted.settleUnbind(unbind, applied(unbind), verified)
    expect(await restarted.pendingUnbind(assignment(), verified)).toBeNull()
    expect(await db.query('SELECT kind, revision FROM outbound_proxy_reference WHERE box_id = $1', [box.id])).toEqual([
      { kind: 'retained', revision: 1 },
    ])
  })

  it('requires a fresh read of an installed candidate after the original deadline', async () => {
    const routes = new ProxyRouteStore(db)
    const reserved = await routes.reserve(assignment(), { proxy: 'corp' }, async () => observation())
    await routes.authorize(reserved, jest.fn())
    await db.query(
      `UPDATE outbound_proxy_reference SET retry_at=now(),
      intent = jsonb_set(intent,'{deadline}',to_jsonb(clock_timestamp())) WHERE box_id = $1`,
      [box.id],
    )
    const recovering = new ProxyRouteStore(db)
    const due = (await recovering.claimUnresolved()).find((entry) => entry.boxId === box.id)
    expect(due).toEqual(reserved)
    const receipt = applied(reserved)
    const inspect = jest
      .fn()
      .mockResolvedValueOnce({ ...receipt, installed: null })
      .mockResolvedValue(receipt)
    await expect(recovering.reconcile(reserved, jest.fn(), inspect)).rejects.toMatchObject({ status: 409 })
    expect(await recovering.reconcile(reserved, jest.fn(), inspect)).toBe('committed')
    expect(inspect.mock.calls).toEqual([[{ operation: 'inspect' }], [{ operation: 'inspect' }]])
    expect(await db.query('SELECT kind, attempt_id FROM outbound_proxy_reference WHERE box_id = $1', [box.id])).toEqual(
      [{ kind: 'committed', attempt_id: reserved.update.attempt_id }],
    )
    await expect(recovering.reconcile(reserved, jest.fn(), inspect)).rejects.toMatchObject({ status: 409 })
    expect(inspect).toHaveBeenCalledTimes(2)
  })

  it('keeps the pending pin through a lost retirement and releases only the exact unperformed attempt', async () => {
    const routes = new ProxyRouteStore(db)
    const attempt = await routes.reserve(assignment(), { proxy: 'corp' }, async () => observation())
    const { update } = attempt
    await db.query(
      `UPDATE outbound_proxy_reference SET retry_at=now(),
      intent=jsonb_set(intent,'{deadline}',to_jsonb(clock_timestamp())) WHERE box_id = $1`,
      [box.id],
    )
    const inspect = jest
      .fn()
      .mockResolvedValueOnce({ ...observation(), pending_attempt: update.attempt_id })
      .mockResolvedValueOnce({ ...observation(), retired_attempt: randomUUID() })
      .mockResolvedValueOnce(observation())
      .mockResolvedValueOnce({ ...observation(), retired_attempt: update.attempt_id })
    await expect(routes.reconcile(attempt, jest.fn(), inspect)).rejects.toMatchObject({ status: 409 })
    expect(await db.query('SELECT kind FROM outbound_proxy_reference WHERE box_id = $1', [box.id])).toEqual([
      { kind: 'pending' },
    ])
    expect(await routes.reconcile(attempt, jest.fn(), inspect)).toBe('retired')
    expect(inspect.mock.calls[3]).toEqual([
      {
        operation: 'retire_prepared',
        attempt_id: update.attempt_id,
        reserved_at_ms: update.reserved_at_ms,
        predecessor: update.predecessor,
      },
    ])
    expect(await db.query('SELECT 1 FROM outbound_proxy_reference WHERE box_id = $1', [box.id])).toEqual([])
  })

  it('rejects an exact but late acknowledgement without freeing the pin', async () => {
    const routes = new ProxyRouteStore(db)
    const reserved = await routes.reserve(assignment(), { proxy: 'corp' }, async () => observation())
    await routes.authorize(reserved, jest.fn())
    await db.query(
      `UPDATE outbound_proxy_reference SET intent = jsonb_set(intent, '{deadline}', to_jsonb(clock_timestamp()))
      WHERE box_id = $1`,
      [box.id],
    )
    await expect(routes.confirm(reserved, applied(reserved), jest.fn())).rejects.toMatchObject({ status: 409 })
    expect(await db.query('SELECT kind FROM outbound_proxy_reference WHERE box_id = $1', [box.id])).toEqual([
      { kind: 'pending' },
    ])
  })

  it.each(['pending', 'committed'])('excludes the ordinary setter during %s ownership', async (kind) => {
    await db.query(
      `INSERT INTO outbound_proxy_reference
      (organization_id, box_id, kind, registration_id, revision, runner_id, runtime_epoch, attempt_id)
      VALUES ($1, $2, $3, $4, 1, $5, 'epoch', 'attempt')`,
      [organizationId, box.id, kind, registration, runnerId],
    )
    const dispatch = jest.fn()
    await expect(repository.replaceOutbound(box.id, organizationId, policy, dispatch)).rejects.toMatchObject({
      status: 409,
    })
    expect(dispatch).not.toHaveBeenCalled()
    expect((await db.getRepository(Box).findOneByOrFail({ id: box.id })).outboundAllowNet).toEqual(['old.example'])
  })
})
