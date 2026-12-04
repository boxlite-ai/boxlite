import { createHmac, randomUUID } from 'node:crypto'
import { setTimeout as delay } from 'node:timers/promises'
import { execFileSync, spawn } from 'node:child_process'
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { Agent } from 'node:https'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { Test } from '@nestjs/testing'
import axios from 'axios'
import { DataSource } from 'typeorm'
import { createServer, Server, ServerResponse } from 'node:http'
import { AddressInfo } from 'node:net'
import { Box } from '../entities/box.entity'
import { Context } from '../../common/context/context'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { JobStatus } from '../enums/job-status.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { BoxConflictError } from '../errors/box-conflict.error'
import { ApiKeyStrategy } from '../../auth/api-key.strategy'
import { RunnerState } from '../enums/runner-state.enum'
import { LockCode } from '../common/redis-lock.provider'
import { BoxStartAction } from '../managers/box-actions/box-start.action'
import { DONT_SYNC_AGAIN } from '../managers/box-actions/box.action'
import { AddOutboundControl1794888000000 } from '../../migrations/pre-deploy/1794888000000-add-outbound-control-migration'
import { IndexBoxOrganizationForProxy1795000000000 } from '../../migrations/pre-deploy/1795000000000-index-box-organization-for-proxy-migration'
import { AddOutboundProxyRegistry1795000001000 } from '../../migrations/pre-deploy/1795000001000-add-outbound-proxy-registry-migration'
import { ExtendOutboundProxyRuntimeState1795153000000 } from '../../migrations/pre-deploy/1795153000000-extend-outbound-proxy-runtime-state-migration'
import {
  OutboundCommitUnknown,
  OutboundPolicyStore,
  outboundRecord,
  persistedOutbound,
  primaryClockMs,
} from './outbound-policy.store'
import { PostgresCommitProxy } from './tests/postgres-commit-proxy'
import { Runner } from '../entities/runner.entity'
import { RunnerOutboundControl, OutboundSnapshot } from '../runner-adapter/outbound-control'
import { OutboundPolicyCoordinator } from '../services/outbound-policy.coordinator'
import { BoxRepository } from '../repositories/box.repository'
import { ProtectedBootstrapService } from '../services/protected-bootstrap.service'
import { ProtectedBootstrapController } from '../controllers/protected-bootstrap.controller'
import { ProtectedJobQueue } from '../services/protected-job-queue.service'
import { PROTECTED_JOB_TYPE, type ProtectedJobCommand } from '../constants/protected-job'
import { Job } from '../entities/job.entity'
import { RunnerAdapterV0 } from '../runner-adapter/runnerAdapter.v0'
import { RunnerAdapterV2 } from '../runner-adapter/runnerAdapter.v2'
import { ProxyCredentialCipher } from '../outbound-proxy/proxy-credential-cipher'
import { ProxyRegistryStore } from '../outbound-proxy/proxy-registry.store'
import { ManagedCommand, ManagedReceipt } from '../runner-adapter/protected-outbound'
import { OutboundPolicy } from '../runner-adapter/network-policy'
import { ProtectedBootKey, ProtectedBootReceipt } from '../runner-adapter/protected-runner'
import { ManagedOutboundBootstrap } from '../services/managed-outbound-bootstrap'
import { ManagedOutboundCoordinator } from '../services/managed-outbound.coordinator'
import { RunnerAdapter } from '../runner-adapter/runnerAdapter'
import { BoxService } from '../services/box.service'
import type { PostgresConnectionOptions } from 'typeorm/driver/postgres/PostgresConnectionOptions'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schema = `outbound_${process.pid}_${randomUUID().replaceAll('-', '')}`
const org = '00000000-0000-4000-8000-0000000000aa'
const runnerId = '00000000-0000-4000-8000-0000000000bb'
const candidate = { revision: 'candidate-b', policy: { mode: 'disabled' as const, allow_net: [] } }
const reserved = { version: 1 as const, revision: 'initial', pending: { expected: 'initial', candidate, runnerId } }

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
  let onApply: (next: OutboundSnapshot) => Promise<void>
  let acknowledge: (next: OutboundSnapshot, response: ServerResponse) => void
  let runtimePhase: 'confirmed' | 'pending' | 'uncertain'
  let coordinator: OutboundPolicyCoordinator
  let control: (box: Box) => Promise<RunnerOutboundControl>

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
      entities: [Box, BoxLastActivity, Runner, Job],
      synchronize: false,
      entitySkipConstructor: true,
      ssl: false as const,
      extra: { options: `-c search_path=${schema},public`, connectionTimeoutMillis: 3000, query_timeout: 10000 },
    }
    primary = await new DataSource(options).initialize()
    await primary.query(`CREATE SCHEMA "${schema}"`)
    ownsSchema = true
    await primary.synchronize()
    await primary.query('CREATE TABLE organization (id uuid PRIMARY KEY)')
    await primary.query('INSERT INTO organization VALUES ($1)', [org])
    const migration = primary.createQueryRunner()
    try {
      await new IndexBoxOrganizationForProxy1795000000000().up(migration)
      await new AddOutboundProxyRegistry1795000001000().up(migration)
      await new ExtendOutboundProxyRuntimeState1795153000000().up(migration)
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
    onApply = async () => undefined
    runtimePhase = 'confirmed'
    acknowledge = (next, response) => {
      response.setHeader('ETag', `"${next.revision}"`)
      response.end(JSON.stringify(next.policy))
    }
    http = createServer((request, response) => {
      void (async () => {
        expect(request.headers.authorization).toBe('Bearer synthetic-secret')
        if (request.method === 'GET' && request.url.endsWith('/status')) {
          response.end(
            JSON.stringify({
              persisted: live,
              observed: { ...live, application_state: runtimePhase },
              application_state: runtimePhase,
              ...(runtimePhase === 'pending' ? { pending_revision: live.revision } : {}),
              capabilities: ['revision-v1'],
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
        writes.push({ expected, candidate: next })
        if (expected !== `"${live.revision}"`) {
          response.writeHead(412)
          response.end()
          return
        }
        await onApply(next)
        live = next
        acknowledge(next, response)
      })().catch((error) => {
        response.statusCode = 500
        response.end(JSON.stringify({ error: String(error) }))
      })
    })
    await new Promise<void>((resolve) => http.listen(0, '127.0.0.1', resolve))
    const runner = {
      apiUrl: `http://127.0.0.1:${(http.address() as AddressInfo).port}`,
      apiKey: 'synthetic-secret',
    } as Runner
    control = async (locked) => new RunnerOutboundControl(runner, locked.id)
    coordinator = new OutboundPolicyCoordinator(store, control)
  })

  afterEach(async () => {
    proxy.rejectConnections = false
    proxy.rejectAfterCut = false
    http.closeAllConnections()
    await new Promise<void>((resolve) => http.close(() => resolve()))
    jest.restoreAllMocks()
    await primary.query('DELETE FROM outbound_proxy_reference WHERE box_id = $1', [box.id])
    await primary.query('UPDATE box SET "outboundControl" = NULL WHERE id = $1', [box.id])
  })

  it('reserves before bound startup and promotes on exact readback before releasing the gate', async () => {
    const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
    const bootstrap = new ManagedOutboundBootstrap(primary, registry)
    const name = `proxy-${randomUUID()}`
    await registry.create(org, { name, url: 'socks5://proxy.example.com' })
    await primary.transaction(async (manager) => {
      Object.assign(box, { state: BoxState.UNKNOWN, pending: true })
      await manager.update(Box, box.id, { state: BoxState.UNKNOWN, pending: true })
      await bootstrap.seed(manager, box, name)
    })
    const getPins = () =>
      primary.query('SELECT kind, revision, runtime_epoch FROM outbound_proxy_reference WHERE box_id = $1', [box.id])
    expect(await getPins()).toEqual([{ kind: 'pending', revision: 1, runtime_epoch: null }])
    let attested: ProtectedBootReceipt | undefined
    const epoch = 'protected-first-epoch'
    const nativeId = 'first-native-allocation'
    const start = jest.fn(async (_id: string, key: ProtectedBootKey, generation: string) => {
      await store.locked(box.id, org, async (locked) => {
        const record = outboundRecord(locked.box)
        expect(record.bootstrap.claim).toBeDefined()
        expect(record.bootstrap.generation).toBe(generation)
        await locked.writeBootstrap({ ...record.bootstrap, nativeId })
      })
      expect(await getPins()).toEqual([{ kind: 'pending', revision: 1, runtime_epoch: null }])
      attested = { key, epoch, generation, nativeId, outcome: 'confirmed' }
      throw new Error('Lost initial start receipt')
    })
    const release = jest.fn(async () => {
      expect(await getPins()).toEqual([{ kind: 'committed', revision: 1, runtime_epoch: epoch }])
      expect(outboundRecord(await store.read(box.id, org)).managed.epoch).toBe(epoch)
      return nativeId
    })
    const adapter = {
      protectedBootstrap: {
        supportsProtectedBootstrap: async () => true,
        startProtectedBox: start,
        readProtectedBoot: async () => attested,
        changeProtectedBootGate: release,
      },
    } as unknown as RunnerAdapter
    const placeholder = { image: 'test/image', metadata: {}, nested: false }
    expect(await bootstrap.start(box, adapter, placeholder)).toBe('pending')
    expect(release).not.toHaveBeenCalled()
    expect(await bootstrap.start(box, adapter, placeholder)).toBe('ready')
    expect(start).toHaveBeenCalledTimes(1)
    expect(release).toHaveBeenCalledTimes(1)
    expect(outboundRecord(await store.read(box.id, org)).bootstrap).toBeUndefined()
  })

  it.each(['retry', 'stop', 'destroy'] as const)(
    'keeps the original launch pin until Runner completes cleanup during %s',
    async (action) => {
      const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
      const bootstrap = new ManagedOutboundBootstrap(primary, registry)
      const name = `proxy-${randomUUID()}`
      await registry.create(org, { name, url: 'socks5://proxy.example.com' })
      await primary.transaction(async (manager) => {
        Object.assign(box, { state: BoxState.UNKNOWN, pending: true })
        await manager.update(Box, box.id, { state: BoxState.UNKNOWN, pending: true })
        await bootstrap.seed(manager, box, name)
      })

      const nativeId = 'original-native-allocation'
      let readback: ProtectedBootReceipt
      const retireProtectedBoot = jest.fn(async () => ({ ...readback, allocationClosed: true }))
      retireProtectedBoot.mockRejectedValueOnce(new Error('Runner has not persisted closure'))
      const changeProtectedBootGate = jest.fn()
      const adapter = {
        protectedBootstrap: {
          supportsProtectedBootstrap: async () => true,
          startProtectedBox: async (_id: string, key: ProtectedBootKey, generation: string) => {
            await store.locked(box.id, org, async (locked) => {
              await locked.writeBootstrap({ ...outboundRecord(locked.box).bootstrap, nativeId })
            })
            readback = { key, generation, nativeId, epoch: 'original-epoch', outcome: 'retired' }
            throw new Error('Lost the first launch reply')
          },
          readProtectedBoot: async () => readback,
          retireProtectedBoot,
          changeProtectedBootGate,
        },
      } as unknown as RunnerAdapter
      const placeholder = { image: 'test/image', metadata: {}, nested: false }
      const readAttempt = async () => outboundRecord(await store.read(box.id, org)).bootstrap?.key.attempt_id
      const readPins = () =>
        primary.query('SELECT attempt_id FROM outbound_proxy_reference WHERE box_id = $1', [box.id])

      expect(await bootstrap.start(box, adapter, placeholder)).toBe('pending')
      const original = await readAttempt()
      expect(original).toBeDefined()
      expect(await readPins()).toEqual([{ attempt_id: original }])
      if (action !== 'retry') {
        const desiredState = action === 'stop' ? BoxDesiredState.STOPPED : BoxDesiredState.DESTROYED
        await primary.getRepository(Box).update(box.id, { desiredState })
      }

      const reconcile = () =>
        action === 'retry' ? bootstrap.start(box, adapter, placeholder) : bootstrap.retire(box, adapter, action)
      expect(await reconcile()).toBe(action === 'retry' ? 'pending' : false)
      expect(retireProtectedBoot).toHaveBeenCalledWith(box.id, readback.key, undefined, true)
      expect(await readAttempt()).toBe(original)
      expect(await readPins()).toEqual([{ attempt_id: original }])

      expect(await reconcile()).toBe(action === 'retry' ? 'pending' : true)
      expect(retireProtectedBoot).toHaveBeenCalledTimes(2)
      expect(await readAttempt()).toBeUndefined()
      expect(await readPins()).toEqual([])
      if (action === 'retry') {
        const settled = await store.read(box.id, org)
        expect(settled.state).toBe(BoxState.ERROR)
        expect(outboundRecord(settled).bootstrapRetirement?.key.attempt_id).toBe(original)
        expect(await bootstrap.start(box, adapter, placeholder)).toBe('managed-stopped')
      }
      expect(changeProtectedBootGate).not.toHaveBeenCalled()
    },
  )

  it('never releases the gate for a retiring launch after a late installed receipt', async () => {
    const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
    const bootstrap = new ManagedOutboundBootstrap(primary, registry)
    const repository = new BoxRepository(primary, { emit: jest.fn() } as never, { invalidate: jest.fn() } as never)
    const authority = new ProtectedBootstrapService(primary, repository, registry)
    const name = `proxy-${randomUUID()}`
    await registry.create(org, { name, url: 'https://retiring-proxy.example.com' })
    await primary.transaction(async (manager) => {
      Object.assign(box, { state: BoxState.UNKNOWN, pending: true })
      await manager.update(Box, box.id, { state: BoxState.UNKNOWN, pending: true })
      await bootstrap.seed(manager, box, name)
    })

    const nativeId = 'retiring-native-allocation'
    let installed: ProtectedBootReceipt
    const seal = jest.fn(async () => ({}))
    const retire = jest.fn(async () => ({ ...installed, outcome: 'retired', allocationClosed: true }))
    const release = jest.fn(async () => nativeId)
    const adapter = {
      protectedBootstrap: {
        supportsProtectedBootstrap: async () => true,
        startProtectedBox: async (_id: string, key: ProtectedBootKey, generation: string) => {
          await store.locked(box.id, org, async (locked) => {
            await locked.writeBootstrap({
              ...outboundRecord(locked.box).bootstrap,
              nativeId,
              startFingerprint: 'd'.repeat(64),
              phase: 'claimed',
              startClaimed: true,
            })
          })
          installed = { key, generation, nativeId, epoch: 'retiring-epoch', outcome: 'confirmed' }
          throw new Error('Lost the first launch reply')
        },
        readProtectedBoot: async () => installed,
        sealProtectedEpoch: seal,
        retireProtectedBoot: retire,
        changeProtectedBootGate: release,
      },
    } as unknown as RunnerAdapter
    const placement = { image: 'test/image', metadata: {}, nested: false }
    expect(await bootstrap.start(box, adapter, placement)).toBe('pending')
    await authority.beginRetirement(box.id, installed.key)
    expect(await bootstrap.start(box, adapter, placement)).toBe('pending')
    expect(release).not.toHaveBeenCalled()
    expect(seal).toHaveBeenCalledWith(box.id, installed.key, installed.epoch, installed.generation)
    expect(retire).toHaveBeenCalledTimes(1)
    const current = await store.read(box.id, org)
    expect(current.state).toBe(BoxState.ERROR)
    expect(outboundRecord(current).bootstrap).toBeUndefined()
    expect(outboundRecord(current).bootstrapRetirement?.key.attempt_id).toBe(installed.key.attempt_id)
  })

  it('ignores abandoned readiness challenges without relaxing downgrade checks for Box jobs', async () => {
    const runner = await primary
      .getRepository(Runner)
      .save(new Runner({ name: randomUUID(), apiKey: randomUUID(), apiVersion: '2', region: org }))
    const jobs = primary.getRepository(Job)
    for (const status of [JobStatus.PENDING, JobStatus.IN_PROGRESS]) {
      const challenge = randomUUID()
      const job = new Job({
        type: PROTECTED_JOB_TYPE,
        resourceType: ResourceType.ARTIFACT,
        runnerId: runner.id,
        resourceId: challenge,
        status,
        payload: JSON.stringify({ operation: 'readiness', challenge }),
      })
      job.createdAt = new Date(Date.now() - 60_000)
      await jobs.insert(job)
    }
    const queue = new ProtectedJobQueue(primary)
    const token = ['Bearer', runner.apiKey].join(' ')
    expect(await queue.poll(runner.id, token, false, false)).toEqual([])
    expect(await queue.poll(runner.id, token)).toEqual([])

    const flag = process.env.OUTBOUND_PROXY_REGISTRY_ENABLED
    try {
      process.env.OUTBOUND_PROXY_REGISTRY_ENABLED = 'false'
      await expect(queue.ensureDowngradeReady()).resolves.toBeUndefined()
      const operation = new Job({
        type: PROTECTED_JOB_TYPE,
        resourceType: ResourceType.BOX,
        runnerId: runner.id,
        resourceId: box.id,
      })
      await jobs.insert(operation)
      try {
        await expect(queue.ensureDowngradeReady()).rejects.toThrow('still require compatible artifacts')
      } finally {
        await jobs.delete(operation.id)
      }
    } finally {
      if (flag === undefined) delete process.env.OUTBOUND_PROXY_REGISTRY_ENABLED
      else process.env.OUTBOUND_PROXY_REGISTRY_ENABLED = flag
    }
  })

  it.each(['ownership', 'credential reference'])(
    'rejects downgrade with %s after Runner registration disappears',
    async (kind) => {
      jest.replaceProperty(process, 'env', { ...process.env, OUTBOUND_PROXY_REGISTRY_ENABLED: 'false' })
      const queue = new ProtectedJobQueue(primary)
      const runner = await primary
        .getRepository(Runner)
        .save(new Runner({ name: randomUUID(), apiKey: randomUUID(), apiVersion: '2', region: org }))
      await primary.getRepository(Box).update(box.id, { runnerId: runner.id })
      if (kind === 'ownership') {
        await primary.query('UPDATE box SET "outboundControl" = $1 WHERE id = $2', [
          JSON.stringify({ version: 1, managed: { runnerId: runner.id } }),
          box.id,
        ])
      } else {
        const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
        const name = `proxy-${randomUUID()}`
        await registry.create(org, { name, url: 'https://fixture-proxy.example.com' })
        await registry.reserveBootstrapReference(
          {
            organizationId: org,
            boxId: box.id,
            runnerId: runner.id,
            attemptId: 'lost-registration',
          },
          name,
        )
      }
      try {
        await expect(queue.ensureDowngradeReady()).rejects.toThrow('still require compatible artifacts')
        await primary.getRepository(Runner).delete(runner.id)
        await expect(queue.ensureDowngradeReady()).rejects.toThrow('still require compatible artifacts')
      } finally {
        await primary.query('DELETE FROM outbound_proxy_reference WHERE box_id = $1', [box.id])
        await primary.query('UPDATE box SET "outboundControl" = NULL WHERE id = $1', [box.id])
      }
      await expect(queue.ensureDowngradeReady()).resolves.toBeUndefined()
    },
  )

  it('commits V2 launch and update authority before Runner callbacks and publishes exact evidence', async () => {
    const runners = primary.getRepository(Runner)
    const owner = await runners.save(
      new Runner({ name: randomUUID(), apiKey: randomUUID(), apiVersion: '2', region: org }),
    )
    const other = await runners.save(
      new Runner({ name: randomUUID(), apiKey: randomUUID(), apiVersion: '2', region: org }),
    )
    const bearer = (runner: Runner) => ['Bearer', runner.apiKey].join(' ')
    const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
    const repository = new BoxRepository(primary, { emit: jest.fn() } as never, { invalidate: jest.fn() } as never)
    const lifecycle = new ManagedOutboundBootstrap(primary, registry, repository)
    const authority = new ProtectedBootstrapService(primary, repository, registry)
    const queue = new ProtectedJobQueue(primary, { get: async () => 'ready', lpush: async () => 1 } as never)
    const waitForJob = queue.wait.bind(queue)
    jest
      .spyOn(queue, 'wait')
      .mockImplementation((job, deadline) => waitForJob(job, Math.min(deadline, Date.now() + 3_000)))
    const adapter = new RunnerAdapterV2(repository, primary.getRepository(Job), {} as never, queue, authority)
    await adapter.init(owner)
    const name = `proxy-${randomUUID()}`
    await registry.create(org, { name, url: 'http://proxy.example.test' })
    await primary.transaction(async (manager) => {
      Object.assign(box, { state: BoxState.UNKNOWN, runnerId: owner.id, pending: true })
      await manager.update(Box, box.id, { state: box.state, runnerId: owner.id, pending: true })
      await lifecycle.seed(manager, box, name)
    })
    const placement = { image: 'test/image', metadata: {}, nested: false }

    const next = async (operation: ProtectedJobCommand['operation']) => {
      const deadline = Date.now() + 2_500
      while (Date.now() < deadline) {
        const jobs = await queue.poll(owner.id, bearer(owner))
        const job = jobs.find(({ command }) => command.operation === operation)
        if (job) return job
        await delay(20)
      }
      throw new Error(`Runner did not receive ${operation}`)
    }
    const fingerprint = ({ body, nonce }: { body: string; nonce: string }) =>
      createHmac('sha256', Buffer.from(nonce, 'base64url')).update(body).digest('hex')
    // A lost API process cannot consume the preparation result or dispatch start.
    let stopWaiter: () => void
    jest.spyOn(queue, 'wait').mockImplementationOnce(
      () =>
        new Promise((_, reject) => {
          stopWaiter = () => reject(new Error('API process exited'))
        }),
    )
    const interrupted = lifecycle.start(box, adapter, placement)
    const prepare = await next('prepare')
    const nativeId = 'queued-native-allocation'
    const preparedFingerprint = fingerprint(prepare.command as { body: string; nonce: string })
    await expect(
      authority.authorizeQueued(other.id, bearer(other), prepare.id, box.id, preparedFingerprint),
    ).rejects.toThrow('assigned')
    await authority.authorizeQueued(owner.id, bearer(owner), prepare.id, box.id, preparedFingerprint)
    await queue.finish(owner.id, bearer(owner), box.id, prepare.id, { box_id: box.id, native_id: nativeId })

    const start = await next('start')
    const command = start.command as Extract<ProtectedJobCommand, { operation: 'prepare' | 'start' }>
    const startFingerprint = fingerprint(command)
    expect(JSON.parse(command.body)).not.toHaveProperty('route')
    const grant = () => authority.authorizeQueued(owner.id, bearer(owner), start.id, box.id, startFingerprint, nativeId)
    await expect(grant()).resolves.toMatchObject({ start_claimed: true, route: { host: 'proxy.example.test' } })
    await expect(grant()).rejects.toThrow('reservation')
    await expect(
      authority.authorizeQueued(owner.id, bearer(owner), start.id, box.id, undefined, nativeId, true),
    ).resolves.not.toHaveProperty('route')
    const receipt = {
      key: command.key,
      nativeId,
      generation: JSON.parse(command.body).recovery_generation,
      epoch: 'queued-runtime-epoch',
      outcome: 'confirmed',
    }
    const evidence = { box_id: box.id, receipt }
    await queue.finish(owner.id, bearer(owner), box.id, start.id, evidence)
    await queue.finish(owner.id, bearer(owner), box.id, start.id, evidence)

    const resumed = new ManagedOutboundBootstrap(primary, registry, repository)
    const boot = resumed.start(box, adapter)
    const release = await next('release-gate')
    expect((await store.read(box.id, org)).state).not.toBe(BoxState.STARTED)
    await authority.authorizeQueued(owner.id, bearer(owner), release.id, box.id)
    await queue.finish(owner.id, bearer(owner), box.id, release.id, {
      box_id: box.id,
      native_id: nativeId,
      receipt: {
        boot: receipt,
        generation: receipt.generation,
        closed: false,
        sealed: false,
        outbound: (release.command as { outbound: unknown }).outbound,
      },
    })
    await expect(boot).resolves.toBe('ready')
    stopWaiter()
    await expect(interrupted).resolves.toBe('pending')
    const started = await store.read(box.id, org)
    expect(started.state).toBe(BoxState.STARTED)

    const routes = new ManagedOutboundCoordinator(primary, registry, queue)
    const control = async () => new RunnerOutboundControl(owner, box.id, adapter.managedOutbound.bind(adapter, box.id))
    const current = { snapshot: persistedOutbound(started), binding: outboundRecord(started).managed.binding }
    const nextPolicy = { mode: 'enabled' as const, allow_net: ['example.test'] }
    const replacing = routes.replace(box.id, org, nextPolicy, name, control)
    const result = (durable = current, pendingAttempt: string | null = null) => ({
      box_id: box.id,
      receipt: {
        runner_id: owner.id,
        epoch: receipt.epoch,
        durable,
        installed: durable,
        pending_attempt: pendingAttempt,
        unbind_settlement: null,
        rollback: null,
        retired_attempt: null,
      },
    })
    const nextRoute = async (operation: string) => {
      const job = await next('managed-route')
      const command = job.command as Extract<ProtectedJobCommand, { operation: 'managed-route' }>
      expect(command.command.operation).toBe(operation)
      return { ...job, command }
    }
    const inspect = await nextRoute('inspect')
    await queue.finish(owner.id, bearer(owner), box.id, inspect.id, result())
    const pendingInspect = await nextRoute('inspect')
    await queue.finish(owner.id, bearer(owner), box.id, pendingInspect.id, result())
    const marker = await nextRoute('prepare')
    const update = (marker.command.command as Extract<ManagedCommand, { operation: 'prepare' }>).update
    await queue.finish(owner.id, bearer(owner), box.id, marker.id, result(current, update.attempt_id))
    const apply = await nextRoute('apply')
    expect(apply.command.command).toEqual({ operation: 'apply', attempt_id: update.attempt_id })
    expect(outboundRecord(await store.read(box.id, org)).managed.claim).toBe(apply.command.claim)
    await expect(authority.authorizeQueued(owner.id, bearer(owner), apply.id, box.id)).resolves.toMatchObject({
      candidate_route: { host: 'proxy.example.test' },
      predecessor_route: { host: 'proxy.example.test' },
    })
    await queue.finish(owner.id, bearer(owner), box.id, apply.id, result(update.candidate))
    const updated = await replacing
    expect(persistedOutbound(updated).policy).toEqual(nextPolicy)
    expect(outboundRecord(updated).managed.pending).toBeUndefined()
    const durable = { snapshot: persistedOutbound(updated), binding: outboundRecord(updated).managed.binding }

    const rotation = routes.replace(box.id, org, { mode: 'enabled', allow_net: ['rotated.test'] }, name, control)
    const rejected = expect(rotation).rejects.toMatchObject({ status: 409 })
    const firstRotationRead = await nextRoute('inspect')
    await queue.finish(owner.id, bearer(owner), box.id, firstRotationRead.id, result(durable))
    const pendingRotationRead = await nextRoute('inspect')
    await queue.finish(owner.id, bearer(owner), box.id, pendingRotationRead.id, result(durable))
    const preparedRotation = await nextRoute('prepare')
    const superseded = (preparedRotation.command.command as Extract<ManagedCommand, { operation: 'prepare' }>).update
    await registry.update(org, name, { url: 'http://rotated.example.test', credential: null })
    await queue.finish(owner.id, bearer(owner), box.id, preparedRotation.id, result(durable, superseded.attempt_id))
    const retiredRotation = await nextRoute('retire_prepared')
    const retiredResult = result(durable)
    await queue.finish(owner.id, bearer(owner), box.id, retiredRotation.id, {
      ...retiredResult,
      receipt: { ...retiredResult.receipt, retired_attempt: superseded.attempt_id },
    })
    await rejected
    expect(outboundRecord(await store.read(box.id, org)).managed).toMatchObject({ binding: durable.binding })

    const desired = primary.getRepository(Box)
    await desired.update(box.id, { desiredState: BoxDesiredState.STOPPED, pending: true })
    const stopping = lifecycle.retire(updated, adapter, 'stop')
    const seal = await next('seal-gate')
    await queue.finish(owner.id, bearer(owner), box.id, seal.id, {
      box_id: box.id,
      native_id: nativeId,
      receipt: {
        boot: receipt,
        generation: receipt.generation,
        closed: true,
        sealed: true,
        evidence: {
          durable,
          installed: durable,
          pending: null,
          rollback: null,
          ordinary_pending: false,
          unbind_settlement: null,
        },
      },
    })
    const retire = await next('retire')
    await expect(authority.authorizeQueued(owner.id, bearer(owner), retire.id, box.id)).resolves.toMatchObject({
      preserve_allocation: true,
    })
    await queue.finish(owner.id, bearer(owner), box.id, retire.id, {
      box_id: box.id,
      receipt: { ...receipt, outcome: 'retired' },
    })
    await expect(stopping).resolves.toBe(true)

    const volumes = [{ volumeId: 'persisted-volume', mountPath: '/data', subpath: 'logs' }]
    await desired.update(box.id, {
      state: BoxState.STOPPED,
      pending: false,
      volumes,
    })
    expect(await queue.poll(owner.id, bearer(owner))).toEqual([])
    const admission = process.env.OUTBOUND_PROXY_REGISTRY_ENABLED
    try {
      process.env.OUTBOUND_PROXY_REGISTRY_ENABLED = 'false'
      await expect(queue.ensureDowngradeReady()).rejects.toThrow('Box ownership still require compatible artifacts')
    } finally {
      if (admission === undefined) delete process.env.OUTBOUND_PROXY_REGISTRY_ENABLED
      else process.env.OUTBOUND_PROXY_REGISTRY_ENABLED = admission
    }
    await desired.update(box.id, {
      desiredState: BoxDesiredState.STARTED,
      pending: true,
    })
    const restarting = lifecycle.start(await store.read(box.id, org), adapter)
    const restart = await next('start')
    const restartCommand = restart.command as Extract<ProtectedJobCommand, { operation: 'start' | 'prepare' }>
    const restartPayload = JSON.parse(restartCommand.body)
    expect(restartPayload).toMatchObject({ restart: true, restart_volumes: volumes })
    expect(restartCommand.key.attempt_id).not.toBe(receipt.key.attempt_id)
    await expect(
      authority.authorizeQueued(owner.id, bearer(owner), restart.id, box.id, fingerprint(restartCommand), nativeId),
    ).resolves.toMatchObject({ route: { host: 'proxy.example.test' } })
    const newBoot = {
      ...receipt,
      key: restartCommand.key,
      epoch: 'restarted-runtime-epoch',
      generation: restartPayload.recovery_generation,
    }
    expect((await queue.poll(owner.id, bearer(owner))).map(({ command }) => command.operation)).toEqual(['start'])
    expect((await store.read(box.id, org)).state).toBe(BoxState.STOPPED)
    await queue.finish(owner.id, bearer(owner), box.id, restart.id, { box_id: box.id, receipt: newBoot })
    const restartRelease = await next('release-gate')
    expect(restartRelease.command).toMatchObject({ epoch: newBoot.epoch, generation: newBoot.generation })
    const releaseEnvelope = {
      box_id: box.id,
      native_id: nativeId,
      receipt: {
        boot: newBoot,
        generation: newBoot.generation,
        closed: false,
        sealed: false,
        outbound: (restartRelease.command as { outbound: unknown }).outbound,
      },
    }
    await expect(
      queue.finish(owner.id, bearer(owner), box.id, restartRelease.id, {
        ...releaseEnvelope,
        receipt: { ...releaseEnvelope.receipt, boot: receipt },
      }),
    ).rejects.toThrow('exact protected bootstrap evidence')
    expect((await store.read(box.id, org)).state).toBe(BoxState.STOPPED)
    await queue.finish(owner.id, bearer(owner), box.id, restartRelease.id, releaseEnvelope)
    await expect(restarting).resolves.toBe('ready')
    expect(await store.read(box.id, org)).toMatchObject({ state: BoxState.STARTED, volumes })
  }, 12_000)

  it('probes V2 Runner readiness with a single primary connection', async () => {
    const runner = await primary
      .getRepository(Runner)
      .save(new Runner({ name: randomUUID(), apiKey: randomUUID(), apiVersion: '2', region: org }))
    const options = primary.options as PostgresConnectionOptions
    const single = await new DataSource({
      ...options,
      poolSize: 1,
      extra: { ...options.extra, connectionTimeoutMillis: 400 },
    }).initialize()
    const queue = new ProtectedJobQueue(single)
    const token = ['Bearer', runner.apiKey].join(' ')
    const answer = async () => {
      const deadline = Date.now() + 2_500
      while (Date.now() < deadline) {
        const [job] = await queue.poll(runner.id, token)
        if (job?.command.operation === 'readiness') {
          const { challenge } = job.command
          await queue.finish(runner.id, token, challenge, job.id, { challenge, process: randomUUID(), ready: true })
          return
        }
        await delay(20)
      }
      throw new Error('Runner did not receive the readiness challenge')
    }
    try {
      const [probe, worker] = await Promise.allSettled([queue.probeFleet([runner.name]), answer()])
      expect(probe).toMatchObject({ status: 'fulfilled', value: [{ runner_id: runner.id, name: runner.name }] })
      expect(worker.status).toBe('fulfilled')
    } finally {
      await single.destroy()
    }
  })

  it('reserves V2 restoration from the exact queued result if Cloud publication fails', async () => {
    const runner = await primary
      .getRepository(Runner)
      .save(new Runner({ name: randomUUID(), apiKey: randomUUID(), apiVersion: '2', region: org }))
    const key = ['Bearer', runner.apiKey].join(' ')
    const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
    const repository = new BoxRepository(primary, { emit: jest.fn() } as never, { invalidate: jest.fn() } as never)
    const authority = new ProtectedBootstrapService(primary, repository, registry)
    const queue = new ProtectedJobQueue(primary, undefined, registry)
    const adapter = new RunnerAdapterV2(repository, primary.getRepository(Job), {} as never, queue, authority)
    await adapter.init(runner)
    const routes = new ManagedOutboundCoordinator(primary, registry, queue)
    const resolve = async () => new RunnerOutboundControl(runner, box.id, adapter.managedOutbound.bind(adapter, box.id))
    const name = `proxy-${randomUUID()}`
    const epoch = 'fixture-v2-publication'
    await registry.create(org, { name, url: 'https://candidate.example.test' })
    await primary.getRepository(Box).update(box.id, { runnerId: runner.id })
    await store.locked(box.id, org, ({ write }) =>
      write({ version: 1, revision: live.revision, managed: { runnerId: runner.id, epoch, binding: null } }, live),
    )
    const predecessor = { snapshot: live, binding: null }
    const result = (snapshot = predecessor, pending: string | null = null) => ({
      box_id: box.id,
      receipt: {
        runner_id: runner.id,
        epoch,
        durable: snapshot,
        installed: snapshot,
        pending_attempt: pending,
        unbind_settlement: null,
        retired_attempt: null,
        rollback: null,
      },
    })
    const next = async (operation: ManagedCommand['operation']) => {
      const deadline = Date.now() + 3_000
      while (Date.now() < deadline) {
        const [job] = await queue.poll(runner.id, key)
        if (job?.command.operation === 'managed-route') {
          expect(job.command.command.operation).toBe(operation)
          return { id: job.id, command: job.command.command }
        }
        await delay(20)
      }
      throw new Error(`Runner did not receive ${operation}`)
    }
    const replacing = routes.replace(box.id, org, candidate.policy, name, resolve)
    const rejected = expect(replacing).rejects.toMatchObject({ status: 409 })
    for (let read = 0; read < 2; read++) {
      const inspect = await next('inspect')
      await queue.finish(runner.id, key, box.id, inspect.id, result())
    }
    const preparation = await next('prepare')
    const { update } = preparation.command as Extract<ManagedCommand, { operation: 'prepare' }>
    await queue.finish(runner.id, key, box.id, preparation.id, result(predecessor, update.attempt_id))
    const apply = await next('apply')
    await authority.authorizeQueued(runner.id, key, apply.id, box.id)
    const evidence = result(update.candidate)
    await refuseDisabledPublication(async () => {
      await expect(queue.finish(runner.id, key, box.id, apply.id, evidence)).resolves.toBeUndefined()
    })
    await rejected

    const current = await store.read(box.id, org)
    expect(persistedOutbound(current)).toEqual(live)
    expect(outboundRecord(current).managed).toMatchObject({
      pending: update,
      restoration: {
        predecessor: update.candidate,
        candidate: { binding: null, snapshot: { policy: live.policy } },
      },
    })
    expect(outboundRecord(current).managed.claim).toBeUndefined()
    await expect(queue.finish(runner.id, key, box.id, apply.id, evidence)).resolves.toBeUndefined()
  }, 12_000)

  it('commits managed readiness after exact release and publishes one state notification across replay', async () => {
    const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
    const cache = { invalidate: jest.fn(), invalidateOrgId: jest.fn() }
    const repository = new BoxRepository(primary, { emit: jest.fn() } as never, cache as never)
    const bootstrap = new ManagedOutboundBootstrap(primary, registry, repository)
    const published = jest.spyOn(repository, 'publishCommittedUpdate')
    const volumes = [{ volumeId: 'durable-volume', mountPath: '/data', subpath: 'logs' }]
    await primary.getRepository(Box).update(box.id, { state: BoxState.STOPPED, pending: false, volumes })
    const scheduled = await bootstrap.legacyRestartIntent(box)
    expect(scheduled?.bootstrap?.restart).toBe(true)
    await store.locked(box.id, org, ({ write }) => write(scheduled))
    await primary.getRepository(Box).update(box.id, { desiredState: BoxDesiredState.STARTED, pending: true })
    const epoch = 'released-restart-epoch'
    const key = scheduled.bootstrap.key
    const nativeId = 'existing-native-allocation'
    const generation = scheduled.bootstrap.generation
    const start = jest.fn(async () => {
      await store.locked(box.id, org, async (locked) => {
        await locked.writeBootstrap({ ...outboundRecord(locked.box).bootstrap, nativeId })
      })
      return { key, epoch, generation, nativeId, outcome: 'confirmed' }
    })
    const release = jest.fn().mockResolvedValueOnce('stale-native-allocation').mockResolvedValue(nativeId)
    const read = jest.fn()
    const startBox = jest.fn()
    const capabilities = jest.fn(async (_recovery: boolean, volumeRestart: boolean) => !volumeRestart)
    const adapter = {
      startBox,
      boxInfo: jest.fn().mockResolvedValue({ state: BoxState.STARTED }),
      protectedBootstrap: {
        supportsProtectedBootstrap: capabilities,
        startProtectedBox: start,
        changeProtectedBootGate: release,
        readProtectedBoot: read,
      },
    } as unknown as RunnerAdapter
    const lock = new LockCode('restart')
    const action = new BoxStartAction(
      { findOneOrFail: jest.fn().mockResolvedValue({ id: runnerId, state: RunnerState.READY }) } as never,
      { create: jest.fn().mockResolvedValue(adapter) } as never,
      repository,
      { findOne: jest.fn().mockResolvedValue(undefined) } as never,
      {} as never,
      { getCode: jest.fn().mockResolvedValue(lock) } as never,
      {} as never,
      {} as never,
      {} as never,
      bootstrap,
    )

    expect(await action.run(await store.read(box.id, org), lock)).toBe(DONT_SYNC_AGAIN)
    expect(outboundRecord(await store.read(box.id, org)).bootstrap.claim).toBeUndefined()
    expect(start).not.toHaveBeenCalled()

    capabilities.mockResolvedValue(true)
    expect(await action.run(await store.read(box.id, org), lock)).toBe(DONT_SYNC_AGAIN)
    expect((await store.read(box.id, org)).state).toBe(BoxState.STOPPED)
    expect(published).not.toHaveBeenCalled()

    expect(await action.run(await store.read(box.id, org), lock)).toBe(DONT_SYNC_AGAIN)
    const started = await store.read(box.id, org)
    expect(started.state).toBe(BoxState.STARTED)
    expect(outboundRecord(started).bootstrap).toBeUndefined()
    expect(outboundRecord(started).managed.epoch).toBe(epoch)
    expect(await action.run(started, lock)).toBe(DONT_SYNC_AGAIN)
    expect(published).toHaveBeenCalledTimes(1)
    expect(published.mock.calls[0][0]).toMatchObject({ id: box.id, state: BoxState.STARTED })
    expect(read).not.toHaveBeenCalled()
    expect(startBox).not.toHaveBeenCalled()
    expect(start).toHaveBeenCalledTimes(1)
    expect(start).toHaveBeenCalledWith(box.id, key, generation, true, volumes, undefined)
    expect(release).toHaveBeenCalledTimes(2)
  })

  it.each(['commit', 'rollback', 'expired'] as const)(
    'gates managed readiness and notification at the primary cutoff on %s',
    async (outcome) => {
      const registry = new ProxyRegistryStore(transport, new ProxyCredentialCipher(undefined), true)
      const cache = { invalidate: jest.fn(), invalidateOrgId: jest.fn() }
      const repository = new BoxRepository(transport, { emit: jest.fn() } as never, cache as never)
      const bootstrap = new ManagedOutboundBootstrap(transport, registry, repository)
      const published = jest.spyOn(repository, 'publishCommittedUpdate')
      const name = `proxy-${randomUUID()}`
      await registry.create(org, { name, url: 'https://cutoff-proxy.example.com' })
      await primary.transaction(async (manager) => {
        Object.assign(box, { state: BoxState.UNKNOWN, pending: true })
        await manager.update(Box, box.id, { state: BoxState.UNKNOWN, pending: true })
        await bootstrap.seed(manager, box, name)
      })

      const nativeId = 'cutoff-native-allocation'
      const epoch = 'cutoff-launch-epoch'
      let installed: ProtectedBootReceipt
      const release = jest.fn(async () => nativeId)
      const seal = jest.fn(async () => ({}))
      const retire = jest.fn(async () => ({ ...installed, outcome: 'retired', allocationClosed: true }))
      type HeldConfirmation = { deadline: number; hold: ReturnType<PostgresCommitProxy['holdNextCommit']> }
      let confirmationReady!: (value: HeldConfirmation) => void
      const confirmation = new Promise<HeldConfirmation>((resolve) => {
        confirmationReady = resolve
      })
      const start = jest.fn(async (_boxId: string, key: ProtectedBootKey, generation: string) => {
        const deadline = await store.locked(box.id, org, async (locked) => {
          const expiry = (await primaryClockMs(locked.manager)) + (outcome === 'expired' ? -1 : 800)
          await locked.writeBootstrap({
            ...outboundRecord(locked.box).bootstrap,
            nativeId,
            launchDeadlineMs: expiry,
          })
          return expiry
        })
        if (outcome !== 'expired') confirmationReady({ deadline, hold: proxy.holdNextCommit() })
        installed = { key, generation, nativeId, epoch, outcome: 'confirmed' }
        return installed
      })
      const adapter = {
        protectedBootstrap: {
          supportsProtectedBootstrap: async () => true,
          startProtectedBox: start,
          readProtectedBoot: async () => installed,
          changeProtectedBootGate: release,
          sealProtectedEpoch: seal,
          retireProtectedBoot: retire,
        },
      } as unknown as RunnerAdapter
      const placement = { image: 'test/image', metadata: {}, nested: false }
      const result = bootstrap.start(box, adapter, placement)
      if (outcome !== 'expired') {
        const { deadline, hold } = await Promise.race([
          confirmation,
          result.then(() => {
            throw new Error('Runner did not reach the confirmation boundary')
          }),
        ])
        try {
          await Promise.race([
            hold.reached,
            result.then(() => {
              throw new Error('The confirmed epoch did not reach COMMIT')
            }),
          ])
          await primary.query('SELECT pg_sleep(GREATEST(0, $1 - extract(epoch FROM clock_timestamp())))', [
            deadline / 1000 + 0.01,
          ])
          const pending = await store.read(box.id, org)
          expect(pending.state).toBe(BoxState.UNKNOWN)
          expect(outboundRecord(pending).bootstrap?.epoch).toBeUndefined()
          expect(release).not.toHaveBeenCalled()
          expect(published).not.toHaveBeenCalled()
        } finally {
          hold.finish(outcome === 'commit')
        }
      }

      if (outcome === 'commit') {
        await expect(result).resolves.toBe('ready')
        const started = await store.read(box.id, org)
        expect(started.state).toBe(BoxState.STARTED)
        expect(outboundRecord(started).managed?.epoch).toBe(epoch)
        expect(await bootstrap.start(started, adapter, placement)).toBe('ready')
        expect(release).toHaveBeenCalledTimes(1)
        expect(release).toHaveBeenCalledWith(
          box.id,
          installed.key,
          epoch,
          installed.generation,
          'release',
          expect.anything(),
        )
        expect(published).toHaveBeenCalledTimes(1)
        expect(published.mock.calls[0][0]).toMatchObject({ id: box.id, state: BoxState.STARTED })
      } else {
        await expect(result).resolves.toBe('pending')
        const pending = await store.read(box.id, org)
        expect(pending.state).toBe(BoxState.UNKNOWN)
        expect(outboundRecord(pending).bootstrap?.epoch).toBeUndefined()
        expect(await bootstrap.start(pending, adapter, placement)).toBe('pending')
        const settled = await store.read(box.id, org)
        expect(settled.state).toBe(BoxState.ERROR)
        expect(outboundRecord(settled).bootstrapRetirement).toMatchObject({ epoch, nativeId, allocationClosed: true })
        expect(seal).toHaveBeenCalledWith(box.id, installed.key, epoch, installed.generation)
        expect(retire).toHaveBeenCalledTimes(1)
        expect(release).not.toHaveBeenCalled()
        expect(published).not.toHaveBeenCalled()
      }
      expect(start).toHaveBeenCalledTimes(1)
    },
  )

  it.each(['pending attempt', 'durable mismatch'])(
    'keeps UDP closed with a matching installation and %s',
    async (failure) => {
      const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
      const managedCoordinator = new ManagedOutboundCoordinator(primary, registry)
      const name = `proxy-${randomUUID()}`
      await registry.create(org, { name, url: 'https://proxy.example.com' })
      const epoch = 'udp-epoch'
      const generation = 'udp-generation'
      await store.locked(box.id, org, ({ write }) =>
        write({ version: 1, revision: live.revision, managed: { runnerId, epoch, binding: null } }),
      )
      const baseline = { snapshot: live, binding: null }
      let runtime: ManagedReceipt = {
        runner_id: runnerId,
        epoch,
        durable: baseline,
        installed: baseline,
        pending_attempt: null,
        unbind_settlement: null,
        rollback: null,
        retired_attempt: null,
        proxy_udp_supported: true,
      }
      const runner = jest.fn(async (_epoch: string, command: ManagedCommand) => {
        if (command.operation === 'prepare') {
          runtime.pending_attempt = command.update.attempt_id
        } else if (command.operation === 'apply') {
          const { managed } = outboundRecord(await store.read(box.id, org))
          runtime = {
            ...runtime,
            installed: managed.pending.candidate,
            durable: failure === 'durable mismatch' ? baseline : managed.pending.candidate,
            pending_attempt: failure === 'pending attempt' ? command.attempt_id : null,
            proxy_udp: { epoch, generation, phase: 'installed_closed' },
          }
        } else if (command.operation === 'release_udp') {
          const committed = await store.read(box.id, org)
          expect(persistedOutbound(committed)).toEqual(command.expected.snapshot)
          expect(outboundRecord(committed).managed.udpRelease).toEqual({
            revision: command.expected.snapshot.revision,
            generation,
          })
          expect(command.generation).toBe(generation)
          runtime.proxy_udp = { epoch, generation, phase: 'open' }
          throw new Error('Controlled UDP release reply loss')
        }
        return structuredClone(runtime)
      })
      const proxyControl = async (current: Box) => Object.assign(await control(current), { managed: runner })
      const policy: OutboundPolicy = { mode: 'enabled', allow_net: [], udp: 'proxy' }
      await expect(managedCoordinator.replace(box.id, org, policy, name, proxyControl)).rejects.toMatchObject({
        status: 409,
      })
      expect(persistedOutbound(await store.read(box.id, org))).toEqual(baseline.snapshot)
      expect(runner.mock.calls.some(([, command]) => command.operation === 'release_udp')).toBe(false)

      runtime.durable = runtime.installed
      runtime.pending_attempt = null
      await managedCoordinator.advance(box.id, org, proxyControl)
      const installed = await store.read(box.id, org)
      expect(outboundRecord(installed).managed.udpRelease.generation).toBe(generation)
      expect(runtime.proxy_udp.phase).toBe('installed_closed')
      await managedCoordinator.advance(box.id, org, proxyControl)
      expect(outboundRecord(await store.read(box.id, org)).managed.udpRelease.generation).toBe(generation)
      await managedCoordinator.advance(box.id, org, proxyControl)
      expect(outboundRecord(await store.read(box.id, org)).managed.udpRelease).toBeUndefined()
      expect(runner.mock.calls.filter(([, command]) => command.operation === 'release_udp')).toHaveLength(1)
    },
  )

  it.each([false, true])('retains proxy pins until exact UDP open proof (resume on next write: %s)', async (resume) => {
    const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
    const coordinator = new ManagedOutboundCoordinator(primary, registry)
    const previousName = `proxy-${randomUUID()}`
    const nextName = `proxy-${randomUUID()}`
    await registry.create(org, { name: previousName, url: 'https://old.proxy.example.com' })
    await registry.create(org, { name: nextName, url: 'https://new.proxy.example.com' })
    const epoch = 'udp-pin-epoch'
    const generation = 'udp-pin-generation'
    await store.locked(box.id, org, ({ write }) =>
      write({ version: 1, revision: live.revision, managed: { runnerId, epoch, binding: null } }),
    )
    const initial = { snapshot: live, binding: null }
    let runtime: ManagedReceipt = {
      runner_id: runnerId,
      epoch,
      durable: initial,
      installed: initial,
      pending_attempt: null,
      unbind_settlement: null,
      rollback: null,
      retired_attempt: null,
      proxy_udp_supported: true,
    }
    const agent = jest.fn(async (_epoch: string, command: ManagedCommand) => {
      if (command.operation === 'prepare') runtime.pending_attempt = command.update.attempt_id
      if (command.operation === 'apply') {
        const { candidate, predecessor } = outboundRecord(await store.read(box.id, org)).managed.pending
        const udp = candidate.snapshot.policy.udp === 'proxy'
        runtime = {
          ...runtime,
          installed: candidate,
          durable: udp && resume ? predecessor : candidate,
          pending_attempt: null,
          proxy_udp: udp ? { epoch, generation, phase: 'installed_closed' } : undefined,
        }
      }
      if (command.operation === 'release_udp') {
        runtime.proxy_udp = { epoch, generation, phase: 'open' }
        throw new Error('Controlled UDP release reply loss')
      }
      return structuredClone(runtime)
    })
    const proxyControl = async (b: Box) => Object.assign(await control(b), { managed: agent })
    const policy: OutboundPolicy = { mode: 'enabled', allow_net: [] }
    const bound = await coordinator.replace(box.id, org, policy, previousName, proxyControl)
    const oldRegistration = outboundRecord(bound).managed.binding.registration_id
    await expect(
      coordinator.replace(box.id, org, { ...policy, udp: 'proxy' }, nextName, proxyControl),
    ).rejects.toMatchObject({ status: 409 })

    if (resume) {
      runtime.durable = runtime.installed
      await expect(coordinator.replace(box.id, org, policy, nextName, proxyControl)).rejects.toMatchObject({
        status: 409,
      })
      expect(outboundRecord(await store.read(box.id, org)).managed.udpRelease?.generation).toBe(generation)
      expect(outboundRecord(await store.read(box.id, org)).managed.pending).toBeUndefined()
      await coordinator.advance(box.id, org, proxyControl)
    }
    const readPins = () =>
      primary.query('SELECT kind, registration_id FROM outbound_proxy_reference WHERE box_id = $1 ORDER BY kind', [
        box.id,
      ])
    const nextRegistration = runtime.installed.binding.registration_id
    expect(await readPins()).toEqual([
      { kind: 'committed', registration_id: nextRegistration },
      { kind: 'retained', registration_id: oldRegistration },
    ])
    expect(outboundRecord(await store.read(box.id, org)).managed.udpRelease?.generation).toBe(generation)
    await coordinator.advance(box.id, org, proxyControl)
    expect(await readPins()).toEqual([{ kind: 'committed', registration_id: nextRegistration }])
    expect(outboundRecord(await store.read(box.id, org)).managed.udpRelease).toBeUndefined()
    expect(agent.mock.calls.filter(([, command]) => command.operation === 'release_udp')).toHaveLength(1)
  })

  it('drives bind, registry rotation and explicit unbind through one durable Cloud coordinator', async () => {
    const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
    const managedCoordinator = new ManagedOutboundCoordinator(primary, registry)
    const name = `proxy-${randomUUID()}`
    await registry.create(org, { name, url: 'https://proxy.example.com' })
    const epoch = 'managed-epoch'
    await store.locked(box.id, org, ({ write }) =>
      write({ version: 1, revision: live.revision, managed: { runnerId, epoch, binding: null } }),
    )
    let runtime: ManagedReceipt = {
      runner_id: runnerId,
      epoch,
      durable: { snapshot: live, binding: null },
      installed: { snapshot: live, binding: null },
      pending_attempt: null,
      unbind_settlement: null,
      rollback: null,
      retired_attempt: null,
    }
    let dropPrepareReply = false
    const agent = jest.fn(async (_epoch: string, command: ManagedCommand) => {
      expect(_epoch).toBe(epoch)
      if (command.operation === 'prepare') {
        const managed = outboundRecord(await store.read(box.id, org)).managed
        expect(managed.pending).toEqual(command.update)
        expect(managed.claim).toBeUndefined()
        runtime.pending_attempt = command.update.attempt_id
        if (dropPrepareReply) throw new Error('Controlled Runner acknowledgement loss')
      } else if (command.operation === 'apply') {
        const managed = outboundRecord(await store.read(box.id, org)).managed
        expect(managed.claim).toBeDefined()
        expect(managed.pending.attempt_id).toBe(command.attempt_id)
        expect(command.route?.binding ?? null).toEqual(managed.pending.candidate.binding)
        expect(command.predecessor_route?.binding ?? null).toEqual(managed.pending.predecessor.binding)
        runtime = {
          ...runtime,
          durable: managed.pending.candidate,
          installed: managed.pending.candidate,
          pending_attempt: null,
          unbind_settlement: command.route === null ? command.attempt_id : null,
        }
      } else if (command.operation === 'settle_unbind') {
        expect(outboundRecord(await store.read(box.id, org)).managed.unbindRelease.attemptId).toBe(command.attempt_id)
        runtime.unbind_settlement = null
      }
      return { ...runtime }
    })
    const protectedControl = async (b: Box) => Object.assign(await control(b), { managed: agent })
    const policy = { mode: 'enabled' as const, allow_net: ['packages.example.com'] }
    await expect(
      managedCoordinator.replace(box.id, org, policy, 'foreign-or-unknown', protectedControl),
    ).rejects.toMatchObject({ status: 404 })
    await expect(
      managedCoordinator.replace(box.id, org, policy, name, protectedControl, () => false),
    ).rejects.toMatchObject({ status: 412 })
    expect(agent.mock.calls.some(([, command]) => command.operation === 'apply')).toBe(false)
    const bound = await managedCoordinator.replace(box.id, org, policy, name, protectedControl)
    expect(outboundRecord(bound).managed.binding.registration_revision).toBe('1')
    runtime.proxy_diagnostic = 'proxy_timeout'
    expect((await managedCoordinator.status(box.id, org, protectedControl)).proxy).toHaveProperty(
      'diagnostic.code',
      'proxy_timeout',
    )
    for (const lock of ['LOCK TABLE box IN EXCLUSIVE MODE', 'SELECT id FROM box WHERE id = $1 FOR UPDATE']) {
      const holder = primary.createQueryRunner()
      try {
        await holder.startTransaction()
        await holder.query(lock, lock.startsWith('SELECT') ? [box.id] : [])
        const duringLock = await managedCoordinator.status(box.id, org, protectedControl)
        expect(duringLock.application_state).toBe('confirmed')
        expect(duringLock.proxy).not.toHaveProperty('diagnostic')
      } finally {
        if (holder.isTransactionActive) await holder.rollbackTransaction()
        await holder.release()
      }
    }
    const boundRecord = outboundRecord(bound)
    const binding = boundRecord.managed.binding
    const boundSnapshot = persistedOutbound(bound)
    const change = {
      attempt_id: 'diagnostic-race',
      predecessor: { snapshot: boundSnapshot, binding },
      candidate: { snapshot: { ...boundSnapshot, revision: 'diagnostic-next' }, binding },
    }
    const duringApply = await managedCoordinator.status(box.id, org, async (current) => {
      const existing = await protectedControl(current)
      return Object.assign(existing, {
        managed: async () => {
          await store.locked(box.id, org, ({ write }) =>
            write({ ...boundRecord, managed: { ...boundRecord.managed, pending: change } }),
          )
          return { ...runtime }
        },
      })
    })
    expect(duringApply.proxy).not.toHaveProperty('diagnostic')
    await store.locked(box.id, org, ({ write }) => write(boundRecord))
    delete runtime.proxy_diagnostic
    await registry.update(org, name, { url: 'https://replacement.example.com', credential: null })
    const duringRollout = await managedCoordinator.status(box.id, org, protectedControl)
    expect(duringRollout.proxy).toEqual({
      desired: { name, revision: 2 },
      committed: { name, revision: 1 },
      pending: null,
      installed: { policy_revision: persistedOutbound(bound).revision, proxy: { name, revision: 1 } },
      runtime_readback: 'authenticated',
    })
    const stale = await managedCoordinator.status(box.id, org, async (b) =>
      Object.assign(await control(b), { managed: async () => ({ ...runtime, epoch: 'stale' }) }),
    )
    expect(stale.proxy.installed).toBeNull()
    expect(stale.proxy.runtime_readback).toBe('unknown')
    const offline = Array.from({ length: 32 }, () =>
      Object.assign(new Box('local', randomUUID()), {
        organizationId: org,
        osUser: 'boxlite',
        labels: {},
        runnerId,
        state: BoxState.STARTED,
        desiredState: BoxDesiredState.STARTED,
        pending: false,
        outboundControl: {
          version: 1 as const,
          revision: live.revision,
          managed: {
            runnerId,
            epoch: 'offline-epoch',
            binding: null,
            unbindRelease: { attemptId: 'offline-unbind', revision: live.revision },
          },
        },
      }),
    )
    const boxes = primary.getRepository(Box)
    await boxes.insert(offline)
    try {
      for (const { id, outboundControl } of offline) {
        await store.locked(id, org, ({ write }) => write(outboundControl, undefined, new Date(1)))
      }
      const attempted = new Set<string>()
      const errors = await managedCoordinator.poll(async (claimed) => {
        attempted.add(claimed.id)
        if (claimed.id !== box.id) throw new Error('offline Runner')
        return protectedControl(claimed)
      })
      expect(attempted.has(box.id)).toBe(true)
      expect(attempted.size).toBeLessThanOrEqual(16)
      expect(errors).toBe(attempted.size - 1)
    } finally {
      await boxes.delete(offline.map(({ id }) => id))
    }
    const rotated = await store.read(box.id, org)
    expect(outboundRecord(rotated).managed.binding.registration_revision).toBe('2')
    expect(persistedOutbound(rotated).policy).toEqual(policy)
    await managedCoordinator.replace(box.id, org, policy, null, protectedControl)
    expect(outboundRecord(await store.read(box.id, org)).managed.binding).toBeNull()
    expect(outboundRecord(await store.read(box.id, org)).managed.unbindRelease).toBeUndefined()
    await expect(registry.remove(org, name)).resolves.toBeUndefined()

    const committed = persistedOutbound(await store.read(box.id, org)).revision
    const stalePrecondition = (revision: string) => revision === persistedOutbound(rotated).revision
    await expect(
      managedCoordinator.replace(box.id, org, policy, null, protectedControl, stalePrecondition),
    ).rejects.toMatchObject({ status: 412 })

    dropPrepareReply = true
    await expect(managedCoordinator.replace(box.id, org, policy, null, protectedControl)).rejects.toMatchObject({
      status: 409,
      response: { code: 'outbound_application_unconfirmed' },
    })
    const pending = outboundRecord(await store.read(box.id, org)).managed.pending
    expect(pending.attempt_id).toBe(runtime.pending_attempt)
    await expect(
      managedCoordinator.replace(box.id, org, policy, null, protectedControl, stalePrecondition),
    ).rejects.toMatchObject({ status: 409, response: { code: 'outbound_update_blocked' } })
    const after = outboundRecord(await store.read(box.id, org))
    expect(after.revision).toBe(committed)
    expect(after.managed.pending).toEqual(pending)
  })

  it('settles due outbound work when PostgreSQL has only one connection available', async () => {
    const options = primary.options as PostgresConnectionOptions
    const limited = await new DataSource({
      ...options,
      poolSize: 1,
      extra: { ...options.extra, connectionTimeoutMillis: 500 },
    }).initialize()
    const originalEnabled = process.env.OUTBOUND_PROXY_REGISTRY_ENABLED
    try {
      const runner = Object.assign(
        new Runner({
          region: 'local',
          name: 'protected-runner',
          apiKey: 'fixture',
          apiVersion: '0',
          apiUrl: 'https://runner.test',
        }),
        { id: runnerId },
      )
      await primary.getRepository(Runner).insert(runner)
      const epoch = 'single-connection-epoch'
      const durable = { snapshot: persistedOutbound(box), binding: null }
      await store.locked(box.id, org, ({ write }) =>
        write(
          {
            version: 1,
            revision: durable.snapshot.revision,
            managed: {
              runnerId,
              epoch,
              binding: null,
              unbindRelease: { attemptId: 'unbind', revision: live.revision },
            },
          },
          undefined,
          new Date(1),
        ),
      )
      const registry = new ProxyRegistryStore(limited, new ProxyCredentialCipher(undefined), true)
      const service = Object.create(BoxService.prototype) as BoxService
      Object.assign(service, {
        outboundCoordinator: new ManagedOutboundCoordinator(limited, registry),
        runnerService: { findOne: (id: string) => limited.getRepository(Runner).findOneBy({ id }) },
        runnerAdapterFactory: {
          create: async () => ({
            managedOutbound: async (): Promise<ManagedReceipt> => ({
              runner_id: runnerId,
              epoch,
              durable,
              installed: durable,
              pending_attempt: null,
              unbind_settlement: null,
              rollback: null,
              retired_attempt: null,
            }),
          }),
        },
        logger: { warn: jest.fn() },
      })
      process.env.OUTBOUND_PROXY_REGISTRY_ENABLED = 'true'
      await service.reconcileManagedOutbound()
      expect(outboundRecord(await store.read(box.id, org)).managed.unbindRelease).toBeUndefined()
    } finally {
      if (originalEnabled === undefined) delete process.env.OUTBOUND_PROXY_REGISTRY_ENABLED
      else process.env.OUTBOUND_PROXY_REGISTRY_ENABLED = originalEnabled
      await limited.destroy()
    }
  })

  it.each(['unspawned', 'installed'] as const)(
    'moves the pending revision only after exact previous Runner cleanup (%s)',
    async (outcome) => {
      const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
      const bootstrap = new ManagedOutboundBootstrap(primary, registry)
      const name = `proxy-${randomUUID()}`
      await registry.create(org, { name, url: 'https://original-proxy.example.com' })
      await primary.transaction(async (manager) => {
        Object.assign(box, { state: BoxState.UNKNOWN, pending: true })
        await manager.update(Box, box.id, { state: BoxState.UNKNOWN, pending: true })
        await bootstrap.seed(manager, box, name)
      })

      const nativeId = 'previous-allocation'
      const epoch = 'previous-epoch'
      let previous: ProtectedBootReceipt
      const retired = () => ({
        ...previous,
        outcome: 'retired',
        allocationClosed: true,
        ...(outcome === 'unspawned' ? { epoch: null, noSpawn: true } : {}),
      })
      const retire = jest.fn(async () => retired()).mockRejectedValueOnce(new Error('Cleanup incomplete'))
      const seal = jest.fn(async () => ({}))
      const release = jest.fn()
      const old = {
        protectedBootstrap: {
          supportsProtectedBootstrap: async () => true,
          startProtectedBox: async (_id: string, key: ProtectedBootKey, generation: string) => {
            await store.locked(box.id, org, async (locked) => {
              await locked.writeBootstrap({ ...outboundRecord(locked.box).bootstrap, nativeId })
            })
            previous = { key, epoch, generation, nativeId, outcome: 'confirmed' }
            throw new Error('Lost previous Runner reply')
          },
          readProtectedBoot: async () => (outcome === 'installed' ? previous : undefined),
          retireProtectedBoot: retire,
          sealProtectedEpoch: seal,
          changeProtectedBootGate: release,
        },
      } as unknown as RunnerAdapter
      const placeholder = { image: 'test/image', metadata: {}, nested: false }
      expect(await bootstrap.start(box, old, placeholder)).toBe('pending')
      const token = randomUUID()
      const replacement = await primary.getRepository(Runner).save(
        new Runner({
          name: token,
          apiKey: token,
          apiVersion: '0',
          region: org,
          apiUrl: 'https://runner.example.test',
        }),
      )
      await primary.getRepository(Box).update(box.id, { runnerId: replacement.id, prevRunnerId: runnerId })
      await registry.update(org, name, { url: 'https://rotated-proxy.example.com', credential: null })
      const pins = () =>
        primary.query('SELECT runner_id, attempt_id, revision FROM outbound_proxy_reference WHERE box_id = $1', [
          box.id,
        ])

      expect(await bootstrap.retire(box, old, 'previous')).toBe(false)
      expect((await store.read(box.id, org)).prevRunnerId).toBe(runnerId)
      expect(await pins()).toEqual([{ runner_id: runnerId, attempt_id: previous.key.attempt_id, revision: 1 }])

      expect(await bootstrap.retire(box, old, 'previous')).toBe(true)
      expect(retire).toHaveBeenCalledTimes(2)
      expect(seal).toHaveBeenCalledTimes(outcome === 'installed' ? 2 : 0)
      expect(release).not.toHaveBeenCalled()
      const current = await store.read(box.id, org)
      expect(current).toMatchObject({
        runnerId: replacement.id,
        prevRunnerId: null,
        state: BoxState.UNKNOWN,
        pending: true,
      })
      const next = outboundRecord(current).bootstrap
      expect(next.key).toMatchObject({
        runner_id: replacement.id,
        registration_revision: '1',
        policy: previous.key.policy,
      })
      expect(next.key.attempt_id).not.toBe(previous.key.attempt_id)
      expect(await pins()).toEqual([{ runner_id: replacement.id, attempt_id: next.key.attempt_id, revision: 1 }])

      expect(await bootstrap.retire(box, old, 'previous')).toBe(false)
      expect(outboundRecord(await store.read(box.id, org)).bootstrap).toEqual(next)

      const repository = new BoxRepository(primary, { emit: jest.fn() } as never, { invalidate: jest.fn() } as never)
      const authority = new ProtectedBootstrapService(primary, repository, registry)
      const authorization = `Bearer ${token}`
      const fingerprint = 'c'.repeat(64)
      const replacementNativeId = 'replacement-allocation'
      const request = { box_id: box.id, fingerprint, native_id: replacementNativeId }
      await expect(
        authority.authorize(replacement.id, authorization, { ...request, key: previous.key, operation: 'receipt' }),
      ).rejects.toThrow('owner differs')
      const replacementControl = {
        protectedBootstrap: {
          supportsProtectedBootstrap: async () => true,
          startProtectedBox: async (_id: string, key: ProtectedBootKey, generation: string) => {
            await authority.armManagedAttempt(box.id, key, fingerprint, fingerprint)
            await authority.prepared(box.id, key, replacementNativeId)
            const grant = await authority.authorize(replacement.id, authorization, {
              ...request,
              key,
              operation: 'start',
            })
            expect(grant.route?.host).toBe('original-proxy.example.com')
            return { key, epoch: 'replacement-epoch', generation, nativeId: replacementNativeId, outcome: 'confirmed' }
          },
          changeProtectedBootGate: async () => replacementNativeId,
        },
      } as unknown as RunnerAdapter
      expect(await bootstrap.start(current, replacementControl, placeholder)).toBe('ready')
      expect((await store.read(box.id, org)).state).toBe(BoxState.STARTED)
      expect(await pins()).toEqual([{ runner_id: replacement.id, attempt_id: next.key.attempt_id, revision: 1 }])
    },
  )

  it('retains the previous assignment through failed termination proof and restarts with the exact pinned version', async () => {
    const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
    const bootstrap = new ManagedOutboundBootstrap(primary, registry)
    const name = `proxy-${randomUUID()}`
    await registry.create(org, { name, url: 'https://old-proxy.example.com' })
    const epoch = 'old-epoch'
    const baseline = await registry.reserveBootstrapReference(
      {
        organizationId: org,
        boxId: box.id,
        runnerId,
        attemptId: 'old-start-attempt',
      },
      name,
    )
    await registry.confirmBootstrapReference(baseline, epoch)
    const key: ProtectedBootKey = {
      runner_id: runnerId,
      attempt_id: baseline.attemptId,
      registration_id: baseline.registrationId,
      registration_revision: '1',
      policy: live,
    }
    const binding = { epoch, registration_id: baseline.registrationId, registration_revision: '1' }
    const current = { snapshot: live, binding }
    await store.locked(box.id, org, ({ write }) =>
      write({
        version: 1,
        revision: live.revision,
        managed: { epoch, runnerId, binding, launch: { key, generation: 'old-gate', nativeId: 'old-allocation' } },
      }),
    )
    const replacement = randomUUID()
    Object.assign(box, { runnerId: replacement, prevRunnerId: runnerId, state: BoxState.STARTING, pending: true })
    await primary.getRepository(Box).update(box.id, {
      runnerId: replacement,
      prevRunnerId: runnerId,
      state: BoxState.STARTING,
      pending: true,
    })
    await registry.update(org, name, { url: 'https://newer-proxy.example.com', credential: null })
    const exact = { key, epoch, generation: 'old-gate', nativeId: 'old-allocation', outcome: 'retired' }
    const terminate = jest.fn().mockResolvedValue({ ...exact, epoch: 'unknown-epoch' })
    const remove = jest.fn(async () => {
      expect(outboundRecord(await store.read(box.id, org)).managed.retirement).toMatchObject({
        terminated: true,
        resolved: true,
      })
      return exact
    })
    const old = {
      stopBox: jest.fn(),
      protectedBootstrap: {
        sealProtectedEpoch: jest.fn().mockResolvedValue({
          durable: current,
          installed: current,
          pending: null,
          rollback: null,
          unbind_settlement: null,
          ordinary_pending: false,
        }),
        retireProtectedBoot: terminate,
        removeRetiredEpoch: remove,
      },
    } as unknown as RunnerAdapter
    expect(await bootstrap.retire(box, old, 'previous')).toBe(false)
    expect((await store.read(box.id, org)).prevRunnerId).toBe(runnerId)
    expect(remove).not.toHaveBeenCalled()
    await expect(registry.retireRevision(org, name, 1)).rejects.toMatchObject({ status: 409 })
    terminate.mockResolvedValue(exact)
    expect(await bootstrap.retire(box, old, 'previous')).toBe(true)
    expect((await store.read(box.id, org)).prevRunnerId).toBeNull()
    expect(remove).toHaveBeenCalledWith(box.id, key, epoch)
    const nextEpoch = 'replacement-epoch'
    const nativeId = 'replacement-allocation'
    const start = jest.fn(async (_id: string, next: ProtectedBootKey, generation: string) => {
      expect(next.registration_revision).toBe('1')
      await store.locked(box.id, org, async (locked) => {
        await locked.writeBootstrap({ ...outboundRecord(locked.box).bootstrap, nativeId })
      })
      return { key: next, epoch: nextEpoch, generation, nativeId, outcome: 'confirmed' }
    })
    const release = jest.fn(async () => {
      const [pin] = await primary.query(
        'SELECT revision, runtime_epoch FROM outbound_proxy_reference WHERE box_id = $1',
        [box.id],
      )
      expect(pin).toEqual({ revision: 1, runtime_epoch: nextEpoch })
      return nativeId
    })
    const adapter = {
      protectedBootstrap: {
        supportsProtectedBootstrap: async () => true,
        startProtectedBox: start,
        changeProtectedBootGate: release,
      },
    } as unknown as RunnerAdapter
    expect(await bootstrap.start(box, adapter, { image: 'test/image', metadata: {}, nested: false })).toBe('ready')
    expect(release).toHaveBeenCalledTimes(1)
    expect(outboundRecord(await store.read(box.id, org)).managed.epoch).toBe(nextEpoch)
  })

  it('holds a stopped bound Box on V2 without dispatching a legacy start job', async () => {
    jest.replaceProperty(process, 'env', { ...process.env, OUTBOUND_PROXY_REGISTRY_ENABLED: 'true' })
    const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
    const bootstrap = new ManagedOutboundBootstrap(primary, registry)
    const name = `proxy-${randomUUID()}`
    const epoch = 'bound-v0-epoch'
    await registry.create(org, { name, url: 'https://fixture-proxy.example.com' })
    const pin = await registry.reserveBootstrapReference(
      {
        organizationId: org,
        boxId: box.id,
        runnerId,
        attemptId: 'v0-binding',
      },
      name,
    )
    await registry.confirmBootstrapReference(pin, epoch)
    const binding = { epoch, registration_id: pin.registrationId, registration_revision: '1' }
    const key: ProtectedBootKey = {
      runner_id: runnerId,
      attempt_id: pin.attemptId,
      registration_id: pin.registrationId,
      registration_revision: '1',
      policy: live,
    }
    await store.locked(box.id, org, ({ write }) =>
      write({
        version: 1,
        revision: live.revision,
        managed: { runnerId, epoch, binding, launch: { key, generation: 'v0-generation' } },
      }),
    )
    const v2 = await primary.getRepository(Runner).save(
      Object.assign(new Runner({ region: box.region, name: 'bound-v2-fixture', apiVersion: '2', apiKey: 'fixture' }), {
        state: RunnerState.READY,
      }),
    )
    await primary.getRepository(Box).update(box.id, {
      runnerId: v2.id,
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STOPPED,
      pending: false,
    })
    const pins = () =>
      primary.query('SELECT kind, revision, runner_id, runtime_epoch FROM outbound_proxy_reference WHERE box_id = $1', [
        box.id,
      ])
    const before = await pins()
    expect(before).toEqual([{ kind: 'committed', revision: 1, runner_id: runnerId, runtime_epoch: epoch }])

    const repository = new BoxRepository(
      primary,
      { emit: jest.fn() } as never,
      {
        invalidate: jest.fn(),
        invalidateOrgId: jest.fn(),
      } as never,
    )
    const createJob = jest.fn()
    const adapter = new RunnerAdapterV2(repository, {} as never, { createJob } as never)
    await adapter.init(v2)
    const findOne = jest.fn(async (id: string) => (id === v2.id ? v2 : undefined))
    const organizationService = { findOne: async () => undefined, assertOrganizationIsNotSuspended: jest.fn() }
    const runnerService = { findOne, findOneOrFail: findOne }
    const runnerAdapterFactory = { create: jest.fn().mockResolvedValue(adapter) }
    const service = Object.create(BoxService.prototype) as BoxService
    Object.assign(service, {
      boxRepository: repository,
      outboundBootstrap: bootstrap,
      runnerService,
      runnerAdapterFactory,
      organizationService,
      findOne: async () => Object.assign(await store.read(box.id, org), { runnerId }),
      regionService: { findOne: async () => ({ id: box.region }) },
      eventEmitter: { emit: jest.fn() },
    })
    const lock = new LockCode('v2-start')
    const action = new BoxStartAction(
      runnerService as never,
      runnerAdapterFactory as never,
      repository,
      organizationService as never,
      {} as never,
      { getCode: async () => lock } as never,
      {} as never,
      {} as never,
      {} as never,
      bootstrap,
    )

    await expect(repository.conditionalStartForProxy(box.id, org)).rejects.toMatchObject({
      status: 503,
      diagnostic: 'runner_proxy_unsupported',
    })
    await expect(service.start(box.id, { id: org } as never, Context.user(), { idOnly: true })).rejects.toMatchObject({
      status: 503,
      diagnostic: 'runner_proxy_unsupported',
    })
    expect(await store.read(box.id, org)).toMatchObject({
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STOPPED,
      pending: false,
    })
    expect(runnerAdapterFactory.create).not.toHaveBeenCalled()
    expect(service['eventEmitter'].emit).not.toHaveBeenCalled()
    expect(await pins()).toEqual(before)

    // Old pending intents can outlive a deployment. The worker still fences those.
    await primary.getRepository(Box).update(box.id, { desiredState: BoxDesiredState.STARTED, pending: true })
    expect(await action.run(await store.read(box.id, org), lock)).toBe(DONT_SYNC_AGAIN)
    expect(runnerAdapterFactory.create).toHaveBeenCalledWith(v2)
    expect(createJob).not.toHaveBeenCalled()
    const held = await store.read(box.id, org)
    expect(held).toMatchObject({ runnerId: v2.id, state: BoxState.STOPPED, pending: true })
    expect(outboundRecord(held).bootstrap).toBeUndefined()
    expect(outboundRecord(held).managed).toMatchObject({ runnerId, epoch, binding })
    expect(await pins()).toEqual(before)
  })

  it('adopts an exact same-epoch rollback token atomically with release of only the abandoned pin', async () => {
    const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
    const name = `proxy-${randomUUID()}`
    await registry.create(org, { name, url: 'https://proxy.example.com' })
    const owner = { organizationId: org, boxId: box.id, runnerId, runtimeEpoch: 'test-epoch' }
    const baseline = await registry.reserveBootstrapReference({ ...owner, attemptId: 'boot' }, name)
    await registry.confirmBootstrapReference(baseline, owner.runtimeEpoch)
    await registry.update(org, name, { url: 'https://new-proxy.example.com', credential: null })
    const abandoned = await registry.reserveReference({ ...owner, attemptId: 'failed-attempt' }, name)
    const binding = (reference: typeof baseline | typeof abandoned) => ({
      epoch: owner.runtimeEpoch,
      registration_id: reference.registrationId,
      registration_revision: String(reference.revision),
    })
    const predecessor = { snapshot: live, binding: binding(baseline) }
    const pending = {
      attempt_id: abandoned.attemptId,
      predecessor,
      candidate: { snapshot: candidate, binding: binding(abandoned) },
    }
    const restored = { ...predecessor, snapshot: { ...live, revision: 'restored-after-failure' } }
    await store.locked(box.id, org, async ({ manager, write }) => {
      await write(
        {
          version: 1,
          revision: live.revision,
          managed: { runnerId, epoch: owner.runtimeEpoch, binding: predecessor.binding, pending },
        },
        undefined,
        new Date((await primaryClockMs(manager)) - 1),
      )
    })
    const proof: ManagedReceipt = {
      runner_id: runnerId,
      epoch: owner.runtimeEpoch,
      durable: restored,
      installed: restored,
      pending_attempt: null,
      unbind_settlement: null,
      rollback: { failed: pending, restored },
      retired_attempt: null,
    }
    const claimed = await Promise.all([store.claimManagedWork(), store.claimManagedWork()])
    expect(claimed.flat().filter(({ id }) => id === box.id)).toEqual([{ id: box.id, organizationId: org }])
    const managed = jest.fn().mockResolvedValue({ ...proof, epoch: 'stale-epoch' })
    const managedCoordinator = new OutboundPolicyCoordinator(store, async (record) =>
      Object.assign(await control(record), { managed }),
    )
    const replace = () => managedCoordinator.replace(box.id, org, candidate.policy)
    await expect(replace()).rejects.toMatchObject({ status: 409 })
    expect(outboundRecord(await store.read(box.id, org)).managed.pending).toEqual(pending)
    await expect(registry.retireRevision(org, name, baseline.revision)).rejects.toMatchObject({ status: 409 })
    managed.mockResolvedValue(proof)
    await expect(replace()).rejects.toMatchObject({ status: 409 })
    const settled = await store.read(box.id, org)
    expect(persistedOutbound(settled)).toEqual(restored.snapshot)
    expect(outboundRecord(settled).managed).toEqual({
      runnerId,
      epoch: owner.runtimeEpoch,
      binding: predecessor.binding,
    })
    const pins = await primary.query('SELECT kind, revision FROM outbound_proxy_reference WHERE box_id = $1', [box.id])
    expect(pins).toEqual([{ kind: 'committed', revision: baseline.revision }])
    const [work] = await primary.query('SELECT "outboundControlDueAt" FROM box WHERE id = $1', [box.id])
    expect(work.outboundControlDueAt).toBeNull()
    expect(writes).toHaveLength(0)
  })

  it('commits unbind before releasing its write fence, including a lost release receipt', async () => {
    const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
    const name = `proxy-${randomUUID()}`
    await registry.create(org, { name, url: 'https://proxy.example.com' })
    const epoch = 'unbind-epoch'
    const baseline = await registry.reserveBootstrapReference(
      {
        organizationId: org,
        boxId: box.id,
        runnerId,
        attemptId: 'boot-unbind',
      },
      name,
    )
    await registry.confirmBootstrapReference(baseline, epoch)
    const binding = { epoch, registration_id: baseline.registrationId, registration_revision: '1' }
    const pending = {
      attempt_id: 'pending-unbind',
      predecessor: { binding, snapshot: live },
      candidate: { binding: null, snapshot: candidate },
    }
    await store.locked(box.id, org, async ({ write }) => {
      await write(
        {
          version: 1,
          revision: live.revision,
          managed: { runnerId, epoch, binding, pending },
        },
        undefined,
        new Date(),
      )
    })
    const receipt: ManagedReceipt = {
      epoch,
      runner_id: runnerId,
      durable: pending.candidate,
      installed: pending.candidate,
      pending_attempt: null,
      unbind_settlement: pending.attempt_id,
      rollback: null,
      retired_attempt: null,
    }
    const managed = jest.fn(async (_epoch: string, command: { operation: string }) => {
      if (command.operation === 'settle_unbind') {
        receipt.unbind_settlement = null
        throw new Error('Lost settlement receipt')
      }
      return { ...receipt }
    })
    const managedCoordinator = new OutboundPolicyCoordinator(store, async (record) =>
      Object.assign(await control(record), { managed }),
    )
    const replace = () => managedCoordinator.replace(box.id, org, { mode: 'enabled', allow_net: [] })
    live = candidate

    await expect(replace()).rejects.toMatchObject({ status: 409 })
    expect(managed).toHaveBeenCalledTimes(1)
    expect(outboundRecord(await store.read(box.id, org)).managed.unbindRelease).toEqual({
      attemptId: pending.attempt_id,
      revision: candidate.revision,
    })
    await expect(replace()).rejects.toMatchObject({ status: 409 })
    expect(managed).toHaveBeenCalledWith(epoch, {
      operation: 'settle_unbind',
      attempt_id: pending.attempt_id,
      revision: candidate.revision,
    })
    expect(outboundRecord(await store.read(box.id, org)).managed.unbindRelease).toBeDefined()
    expect(writes).toHaveLength(0)

    await replace()
    expect(outboundRecord(await store.read(box.id, org)).managed).toEqual({ runnerId, epoch, binding: null })
    expect(writes).toHaveLength(1)
    await expect(registry.remove(org, name)).resolves.toBeUndefined()
  })

  it('expands and reverts the actual schema without rewriting existing policy', async () => {
    const runner = primary.createQueryRunner()
    const migration = new AddOutboundControl1794888000000()
    try {
      await migration.down(runner)
      await migration.up(runner)
      expect(persistedOutbound(await store.read(box.id, org))).toEqual({
        revision: 'initial',
        policy: { mode: 'enabled', allow_net: [] },
      })
    } finally {
      await runner.release()
    }
  })

  it('commits full pending intent before returning and hides it from ordinary loads', async () => {
    await store.locked(box.id, org, ({ write }) => write(reserved))
    const restarted = new OutboundPolicyStore(primary)
    expect(outboundRecord(await restarted.read(box.id, org))).toEqual(reserved)
    expect((await primary.getRepository(Box).findOneByOrFail({ id: box.id })).outboundControl).toBeUndefined()
    // An old lifecycle handle must not erase control metadata it did not load.
    const stale = await primary.getRepository(Box).findOneByOrFail({ id: box.id })
    stale.errorReason = 'lifecycle update'
    await primary.getRepository(Box).save(stale)
    expect(outboundRecord(await restarted.read(box.id, org))).toEqual(reserved)
  })

  it('fences ordinary startup and requires exact reclaim evidence after a lost confirmation', async () => {
    const token = randomUUID()
    const runner = await primary.getRepository(Runner).save(
      new Runner({
        name: token,
        apiKey: token,
        apiVersion: '0',
        region: org,
        apiUrl: 'https://runner.example.test',
        proxyUrl: 'https://proxy.example.test',
      }),
    )
    await primary.getRepository(Box).update(box.id, { state: BoxState.STARTING, runnerId: runner.id, pending: true })
    const key: ProtectedBootKey = {
      runner_id: runner.id,
      attempt_id: randomUUID(),
      registration_id: randomUUID(),
      registration_revision: '1',
      policy: persistedOutbound(await store.read(box.id, org)),
    }
    const emit = jest.fn()
    const repository = new BoxRepository(primary, { emit } as never, { invalidate: jest.fn() } as never)
    const bootstrap = new ProtectedBootstrapService(transport, repository)
    const fingerprint = 'f'.repeat(64)
    const command = { box_id: box.id, key, fingerprint, native_id: 'exact-native-box' }
    const authorization = `Bearer ${token}`
    const cuts = proxy.cuts
    proxy.arm('after')
    await expect(bootstrap.reserve(box, key, fingerprint, fingerprint)).rejects.toBeInstanceOf(OutboundCommitUnknown)
    expect(proxy.cuts).toBe(cuts + 1)
    await bootstrap.reserve(box, key, fingerprint, fingerprint)
    await expect(store.locked(box.id, org, ({ write }) => write(reserved))).rejects.toThrow('fenced')
    await expect(
      bootstrap.authorize(runner.id, authorization, { ...command, box_id: 'missingbox12', operation: 'prepare' }),
    ).rejects.toThrow()
    await expect(bootstrap.authorize(runnerId, authorization, { ...command, operation: 'prepare' })).rejects.toThrow(
      'unavailable or ambiguous',
    )
    await expect(
      bootstrap.authorize(runner.id, authorization, {
        ...command,
        key: { ...key, attempt_id: randomUUID() },
        operation: 'prepare',
      }),
    ).rejects.toThrow('owner differs')
    await expect(
      bootstrap.authorize(runner.id, authorization, { ...command, fingerprint: '0'.repeat(64), operation: 'prepare' }),
    ).rejects.toThrow('does not match its reservation')
    await bootstrap.authorize(runner.id, authorization, { ...command, operation: 'prepare' })
    await bootstrap.prepared(box.id, key, command.native_id)
    await expect(
      bootstrap.authorize(runner.id, authorization, { ...command, fingerprint: '0'.repeat(64), operation: 'start' }),
    ).rejects.toThrow('does not match its reservation')
    await bootstrap.authorize(runner.id, authorization, { ...command, operation: 'start' })
    await expect(bootstrap.authorize(runner.id, authorization, { ...command, operation: 'start' })).rejects.toThrow(
      'reservation is unavailable',
    )
    await expect(
      repository.updateWhere(box.id, {
        whereCondition: { state: BoxState.STARTING },
        updateData: { state: BoxState.STARTED },
      }),
    ).rejects.toThrow(BoxConflictError)
    expect((await store.read(box.id, org)).state).toBe(BoxState.STARTING)
    await bootstrap.beginRetirement(box.id, key)
    const evidence = (outcome: 'confirmed' | 'retired', allocationClosed = false) => ({
      box_id: box.id,
      receipt: { key, epoch: 'runtime-epoch', outcome, nativeId: command.native_id, allocationClosed },
    })
    await expect(bootstrap.settle(box.id, key, evidence('confirmed'))).rejects.toThrow('does not match its phase')
    await expect(bootstrap.settle(box.id, key, evidence('retired'))).rejects.toThrow('does not match its phase')
    await bootstrap.settle(box.id, key, evidence('retired', true))
    const settled = await store.read(box.id, org)
    expect(settled.state).toBe(BoxState.STOPPED)
    expect(outboundRecord(settled).bootstrap).toBeUndefined()
    expect(outboundRecord(settled).bootstrapRetirement?.epoch).toBe('runtime-epoch')
    expect(
      (await primary.getRepository(BoxLastActivity).findOneByOrFail({ boxId: box.id })).lastActivityAt,
    ).toBeDefined()
    expect(emit).toHaveBeenCalledTimes(1)
    expect(JSON.stringify(emit.mock.calls[0])).not.toContain('bootstrapRetirement')
    await expect(
      repository.updateWhere(box.id, {
        whereCondition: { state: BoxState.STOPPED },
        updateData: { state: BoxState.STARTED },
      }),
    ).rejects.toThrow(BoxConflictError)

    const replacement = { ...key, attempt_id: randomUUID() }
    await bootstrap.reserve(settled, replacement, fingerprint, fingerprint)
    await bootstrap.prepared(box.id, replacement, command.native_id)
    await bootstrap.authorize(runner.id, authorization, { ...command, key: replacement, operation: 'start' })
    const confirmation = {
      box_id: box.id,
      receipt: { key: replacement, epoch: 'replacement-epoch', outcome: 'confirmed', nativeId: command.native_id },
    }
    await expect(
      bootstrap.settle(box.id, replacement, {
        ...confirmation,
        receipt: { ...confirmation.receipt, nativeId: 'different-native-box' },
      }),
    ).rejects.toThrow('no longer owns the assignment')
    proxy.arm('after')
    await bootstrap.settle(box.id, replacement, confirmation)
    await bootstrap.settle(box.id, replacement, confirmation)
    const confirmed = await store.read(box.id, org)
    expect(confirmed.state).toBe(BoxState.STARTED)
    expect(outboundRecord(confirmed).bootstrap).toMatchObject({ phase: 'confirmed', epoch: 'replacement-epoch' })
    expect(emit).toHaveBeenCalledTimes(2)
    expect(JSON.stringify(emit.mock.calls[1])).not.toContain('replacement-epoch')
    await expect(bootstrap.beginRetirement(box.id, replacement, undefined, true)).rejects.toThrow('already settled')

    await primary
      .getRepository(Runner)
      .save(new Runner({ name: randomUUID(), apiKey: token, apiVersion: '2', region: org }))
    await expect(bootstrap.identity(runner.id, authorization)).rejects.toThrow('ambiguous')
  })

  it('authorizes only the matching Runner through the live private HTTPS controller', async () => {
    const owners = primary.getRepository(Runner)
    const saveRunner = () =>
      owners.save(
        new Runner({
          name: randomUUID(),
          apiKey: randomUUID(),
          apiVersion: '0',
          region: org,
          apiUrl: 'https://runner.example.test',
        }),
      )
    const owner = await saveRunner()
    const other = await saveRunner()
    await primary.getRepository(Box).update(box.id, { state: BoxState.STARTING, runnerId: owner.id, pending: true })
    const boxes = new BoxRepository(primary, { emit: jest.fn() } as never, { invalidate: jest.fn() } as never)
    const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
    const bootstrap = new ProtectedBootstrapService(transport, boxes, registry)
    const strategy = new ApiKeyStrategy(
      { get: async () => null } as never,
      {
        getApiKeyByValue: async () => {
          throw new Error('not a user key')
        },
      } as never,
      {} as never,
      { get: () => undefined } as never,
      { findByApiKey: (apiKey: string) => owners.findOneBy({ apiKey }) } as never,
      { findOneByProxyApiKey: async () => null } as never,
    )
    const module = await Test.createTestingModule({
      controllers: [ProtectedBootstrapController],
      providers: [
        { provide: ProtectedBootstrapService, useValue: bootstrap },
        { provide: ProtectedJobQueue, useValue: new ProtectedJobQueue(transport) },
        { provide: ApiKeyStrategy, useValue: strategy },
      ],
    }).compile()
    const directory = mkdtempSync(join(tmpdir(), 'protected-callback-'))
    try {
      const keyFile = join(directory, 'server.key')
      const certFile = join(directory, 'server.crt')
      execFileSync(
        'openssl',
        [
          'req',
          '-x509',
          '-newkey',
          'rsa:2048',
          '-nodes',
          '-days',
          '1',
          '-subj',
          '/CN=127.0.0.1',
          '-addext',
          'subjectAltName=IP:127.0.0.1',
          '-keyout',
          keyFile,
          '-out',
          certFile,
        ],
        { stdio: 'ignore' },
      )
      const cert = readFileSync(certFile)
      const app = module.createNestApplication({
        logger: false,
        httpsOptions: { cert, key: readFileSync(keyFile) },
      })
      try {
        app.setGlobalPrefix('api')
        const client = axios.create({ httpsAgent: new Agent({ ca: cert }), validateStatus: () => true, proxy: false })
        await app.listen(0, '127.0.0.1')
        const url = `${await app.getUrl()}/api/runners/protected-bootstrap`
        const authorizeOrdinary = (apiKey: string, boxId = box.id) =>
          client.post(`${url}/ordinary-create`, { box_id: boxId }, { headers: { Authorization: `Bearer ${apiKey}` } })
        const ordinary = await authorizeOrdinary(owner.apiKey)
        expect(ordinary.status).toBe(200)
        expect(ordinary.data).toEqual({ runner_id: owner.id, box_id: box.id })
        expect((await authorizeOrdinary(other.apiKey)).status).toBe(403)
        expect((await authorizeOrdinary(owner.apiKey, 'invalid!id')).status).toBe(400)
        const key: ProtectedBootKey = {
          runner_id: owner.id,
          attempt_id: randomUUID(),
          registration_id: randomUUID(),
          registration_revision: '1',
          policy: persistedOutbound(await store.read(box.id, org)),
        }
        const fingerprint = 'f'.repeat(64)
        await bootstrap.reserve(box, key, fingerprint, fingerprint)
        expect((await authorizeOrdinary(owner.apiKey)).status).toBe(403)
        const identity = await client.get(`${url}/identity`, { headers: { Authorization: `Bearer ${owner.apiKey}` } })
        expect(identity.status).toBe(200)
        expect(identity.data).toEqual({ runner_id: owner.id, ordinary_create: true })
        const command = { box_id: box.id, key, fingerprint, native_id: 'fixture-native', operation: 'start' }
        await bootstrap.prepared(box.id, key, command.native_id)
        const authorize = (apiKey: string, request: object) =>
          client.post(`${url}/authorize`, request, {
            headers: { Authorization: `Bearer ${apiKey}` },
          })
        const foreign = await authorize(other.apiKey, command)
        expect(foreign.status).toBe(403)
        const changed = await authorize(owner.apiKey, { ...command, fingerprint: '0'.repeat(64) })
        expect(changed.status).toBe(403)
        expect(outboundRecord(await store.read(box.id, org)).bootstrap?.phase).toBe('reserved')
        const allowed = await authorize(owner.apiKey, command)
        expect(allowed.status).toBe(200)
        expect(allowed.data).toMatchObject({ runner_id: owner.id, native_id: command.native_id })
        expect(outboundRecord(await store.read(box.id, org)).bootstrap?.phase).toBe('claimed')
        const repeated = await authorize(owner.apiKey, command)
        expect(repeated.status).toBe(403)

        if (process.env.BOXLITE_TEST_REAL_RUNNER === '1') {
          const disposablePort = createServer()
          await new Promise<void>((resolve) => disposablePort.listen(0, '127.0.0.1', resolve))
          const { port } = disposablePort.address() as AddressInfo
          await new Promise<void>((resolve) => disposablePort.close(() => resolve()))
          const runnerURL = `https://127.0.0.1:${port}`
          await owners.update(owner.id, { apiUrl: runnerURL, proxyUrl: runnerURL })
          const previousRunnerRoot = process.env.BOXLITE_TEST_PREVIOUS_RUNNER_ROOT
          if (previousRunnerRoot) chmodSync(directory, 0o755)
          const runnerFilter = 'TestProtectedRunnerExternalControl'
          const startRunner = async (cwd: string, version: string) => {
            const stopFile = join(directory, `stop-runner-${version}`)
            const args = ['test:apps:runner', 'SETUP_DONE=1', `FILTER=${runnerFilter}`]
            if (previousRunnerRoot) args.push(`GOTEST_FILTER=-run ${runnerFilter} -exec "sudo -n -E"`)
            const worker = spawn('make', args, {
              cwd,
              env: {
                ...process.env,
                BOXLITE_API_URL: `${await app.getUrl()}/api`,
                BOXLITE_LISTEN_HOST: '127.0.0.1',
                BOXLITE_RUNNER_TOKEN: owner.apiKey,
                BOXLITE_TEST_PROTECTED_RUNNER_PORT: String(port),
                BOXLITE_TEST_PROTECTED_RUNNER_STOP_FILE: stopFile,
                BOXLITE_TEST_PROTECTED_RUNTIME_HOME: join(directory, 'runtime'),
                RUNNER_DOMAIN: '127.0.0.1',
                TLS_CERT_FILE: certFile,
                TLS_KEY_FILE: keyFile,
                ENVIRONMENT: 'development',
              },
            })
            let output = ''
            worker.stdout.on('data', (data) => {
              output += String(data)
            })
            worker.stderr.on('data', (data) => {
              output += String(data)
            })
            const exited = new Promise<number | null>((resolve) => {
              worker.once('exit', resolve)
              worker.once('error', () => resolve(null))
            })
            const stop = async () => {
              writeFileSync(stopFile, '')
              if ((await exited) !== 0) throw new Error(output)
            }
            const deadline = Date.now() + 65000
            while (Date.now() < deadline) {
              if (worker.exitCode !== null) throw new Error(output)
              const health = await client.get(`${runnerURL}/`, { timeout: 250 }).catch(() => undefined)
              if (health?.status === 200) return stop
              await new Promise((resolve) => setTimeout(resolve, 150))
            }
            await stop()
            throw new Error(`Runner did not become healthy\n${output}`)
          }
          if (previousRunnerRoot) {
            const stopPrevious = await startRunner(previousRunnerRoot, 'previous')
            try {
              const legacy = await client.get(`${runnerURL}/v1/outbound-proxy/bootstrap`, {
                headers: { Authorization: `Bearer ${owner.apiKey}`, 'X-BoxLite-Runner-Id': owner.id },
              })
              expect(legacy.status).toBe(404)
            } finally {
              await stopPrevious()
            }
          }
          const stopCurrent = await startRunner(join(__dirname, '../../../../..'), 'current')
          try {
            const newAssignment = async () => {
              const assigned = Object.assign(new Box(org, randomUUID()), {
                organizationId: org,
                osUser: 'boxlite',
                runnerId: owner.id,
                state: BoxState.STARTING,
                desiredState: BoxDesiredState.STARTED,
                pending: true,
                cpu: 1,
                mem: 1,
                disk: 2,
                entrypoint: ['/bin/sleep'],
                cmd: ['120'],
              })
              await primary.getRepository(Box).insert(assigned)
              const attempt = {
                ...key,
                attempt_id: randomUUID(),
                policy: persistedOutbound(await store.read(assigned.id, org)),
              }
              return { assigned, attempt }
            }
            const { assigned, attempt } = await newAssignment()
            const adapter = new RunnerAdapterV0(bootstrap)
            const createClient = axios.create.bind(axios)
            jest
              .spyOn(axios, 'create')
              .mockImplementationOnce((options) => createClient({ ...options, httpsAgent: new Agent({ ca: cert }) }))
            await adapter.init(await owners.findOneByOrFail({ id: owner.id }))
            const prepared = bootstrap.prepared.bind(bootstrap)
            const prepareSpy = jest.spyOn(bootstrap, 'prepared').mockImplementation(async (id, owner, nativeId) => {
              await prepared(id, owner, nativeId)
              await primary.getRepository(Box).update(id, { desiredState: BoxDesiredState.STOPPED })
            })
            await expect(
              adapter.createProtectedBox(assigned, 'alpine:latest', attempt, async () => ({
                scheme: 'https',
                host: 'provider.example.test',
                port: 443,
              })),
            ).rejects.toThrow()
            expect(prepareSpy).toHaveBeenCalledTimes(1)
            const closed = await store.read(assigned.id, org)
            expect(closed.state).toBe(BoxState.STOPPED)
            expect(outboundRecord(closed).bootstrapRetirement).toMatchObject({
              key: attempt,
              epoch: null,
              allocationClosed: true,
              noSpawn: true,
            })
            prepareSpy.mockRestore()

            const { assigned: waiting } = await newAssignment()
            const name = `proxy-${randomUUID()}`
            await registry.create(org, { name, url: 'https://fixture-proxy.example.test' })
            const worker = new ManagedOutboundBootstrap(transport, registry)
            await primary.transaction((manager) => worker.seed(manager, waiting, name))
            const lostPrepare = jest.spyOn(bootstrap, 'prepared').mockRejectedValueOnce(new Error('Lost prepare reply'))
            const placement = { image: 'alpine:latest', metadata: {}, nested: false }
            expect(await worker.start(waiting, adapter, placement)).toBe('pending')
            expect(lostPrepare).toHaveBeenCalledTimes(1)
            const preparedNativeId = lostPrepare.mock.calls[0][2]
            lostPrepare.mockRestore()
            const interrupted = outboundRecord(await store.read(waiting.id, org)).bootstrap
            expect(interrupted).toMatchObject({ phase: 'reserved', startClaimed: false })
            expect(interrupted.nativeId).toBeUndefined()
            await expect(registry.remove(org, name)).rejects.toMatchObject({ status: 409 })

            const resumed = new ManagedOutboundBootstrap(transport, registry)
            const retire = jest.spyOn(adapter, 'retireProtectedBoot')
            expect(await resumed.start(waiting, adapter, placement)).toBe('pending')
            expect(retire).toHaveBeenCalledWith(waiting.id, interrupted.key, undefined, true)
            await expect(retire.mock.results[0].value).resolves.toMatchObject({
              key: interrupted.key,
              epoch: null,
              noSpawn: true,
              allocationClosed: true,
            })
            expect(preparedNativeId).toEqual(expect.any(String))
            expect(outboundRecord(await store.read(waiting.id, org)).bootstrap.key.attempt_id).not.toBe(
              interrupted.key.attempt_id,
            )

            if (previousRunnerRoot) {
              const { assigned: live, attempt: liveAttempt } = await newAssignment()
              const receipt = await adapter.createProtectedBox(live, 'alpine:latest', liveAttempt, async () => ({
                scheme: 'http',
                host: '11.23.0.1',
                port: 12345,
              }))
              expect(receipt).toMatchObject({ outcome: 'confirmed', key: liveAttempt })
              const started = await store.read(live.id, org)
              expect(started.state).toBe(BoxState.STARTED)
              expect(outboundRecord(started).bootstrap?.epoch).toBe(receipt.epoch)
              const retired = await adapter.retireProtectedBoot(live.id, liveAttempt, receipt.epoch ?? undefined)
              expect(retired).toMatchObject({ outcome: 'retired', epoch: receipt.epoch, allocationClosed: true })
            }
          } finally {
            await stopCurrent()
          }
        }
      } finally {
        await app.close()
      }
    } finally {
      if (process.env.BOXLITE_TEST_PREVIOUS_RUNNER_ROOT) {
        execFileSync('sudo', ['-n', 'rm', '-rf', '--', directory])
      } else {
        rmSync(directory, { recursive: true, force: true })
      }
    }
  }, 220000)

  it('publishes policy and revision together and rolls a failed callback back', async () => {
    await store.locked(box.id, org, async ({ write }) => {
      await write(reserved)
      await write({ version: 1, revision: candidate.revision }, candidate)
    })
    expect(persistedOutbound(await store.read(box.id, org))).toEqual(candidate)
    await expect(
      store.locked(box.id, org, async ({ write }) => {
        await write({ ...reserved, revision: candidate.revision })
        throw new Error('coordinator stopped before commit')
      }),
    ).rejects.toThrow('coordinator stopped')
    expect(outboundRecord(await store.read(box.id, org))).toEqual({ version: 1, revision: candidate.revision })
  })

  it('isolates organizations and rejects corrupt control instead of resetting to initial', async () => {
    await expect(store.read(box.id, randomUUID())).rejects.toThrow('Box not found')
    await expect(store.locked(box.id, randomUUID(), jest.fn())).rejects.toThrow('Box not found')
    await primary.getRepository(Box).update(box.id, { outboundControl: { version: 9 } as any })
    await expect(store.read(box.id, org)).rejects.toThrow('metadata is invalid')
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

  it('reserves the full candidate durably before its real HTTP dispatch', async () => {
    onApply = async (next) => {
      const durable = outboundRecord(await new OutboundPolicyStore(primary).read(box.id, org))
      expect(durable).toEqual({
        version: 1,
        revision: 'initial',
        pending: { expected: 'initial', candidate: next, runnerId },
      })
    }
    const result = await coordinator.replace(box.id, org, candidate.policy)
    expect(writes).toHaveLength(1)
    expect(persistedOutbound(result)).toEqual(live)
    expect(outboundRecord(await store.read(box.id, org)).pending).toBeUndefined()
    expect(await coordinator.status(box.id, org)).toMatchObject({
      application_state: 'confirmed',
      persisted: live,
      runtime_persisted: live,
    })
  })

  it('exposes the persisted snapshot and guarded replacement through BoxRepository', async () => {
    const cache = { invalidate: jest.fn(), invalidateOrgId: jest.fn() }
    const repository = new BoxRepository(primary, { emit: jest.fn() } as never, cache as never)
    expect((await repository.readOutbound(box.id, org)).revision).toBe('initial')
    const result = await repository.replaceOutbound(
      box.id,
      org,
      candidate.policy,
      control,
      (revision) => revision === 'initial',
    )
    expect(persistedOutbound(result)).toEqual(live)
    expect((await repository.outboundStatus(box.id, org, control)).application_state).toBe('confirmed')
    await expect(repository.readOutbound(box.id, randomUUID())).rejects.toThrow('Box not found')
  })

  it('preserves confirmed policy and revision through real lifecycle updates using a stale entity', async () => {
    const cache = { invalidate: jest.fn(), invalidateOrgId: jest.fn() }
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
    const durable = await store.read(box.id, org)
    expect(durable.errorReason).toBe('locked lifecycle observation')
    expect(persistedOutbound(durable)).toEqual(confirmed)
    expect(outboundRecord(durable)).toEqual({ version: 1, revision: confirmed.revision })
    expect((await coordinator.status(box.id, org)).application_state).toBe('confirmed')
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
    expect(outboundRecord(await store.read(box.id, org)).pending).toBeUndefined()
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
        expect(outboundRecord(await store.read(box.id, org)).pending).toBeUndefined()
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
        expect(persistedOutbound(await store.read(box.id, org))).toEqual(restored.candidate)
      }
    },
  )

  it('preserves pending after coordinator loss, then fences a delayed old request', async () => {
    await store.locked(box.id, org, ({ write }) => write(reserved))
    expect(await coordinator.status(box.id, org)).toMatchObject({
      application_state: 'pending',
      pending_revision: candidate.revision,
    })
    expect(outboundRecord(await store.read(box.id, org))).toEqual(reserved)
    await expect(
      coordinator.replace(box.id, org, candidate.policy, (revision) => revision === 'initial'),
    ).rejects.toThrow('unresolved')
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

  it('reconciles an ACK-before-persistence crash before evaluating a stale public precondition', async () => {
    await store.locked(box.id, org, ({ write }) => write(reserved))
    live = candidate
    expect((await coordinator.status(box.id, org)).application_state).toBe('pending')
    await expect(
      coordinator.replace(box.id, org, { mode: 'enabled', allow_net: [] }, (revision) => revision === 'initial'),
    ).rejects.toMatchObject({ status: 412 })
    expect(persistedOutbound(await store.read(box.id, org))).toEqual(candidate)
    expect(outboundRecord(await store.read(box.id, org)).pending).toBeUndefined()
    expect(writes).toHaveLength(0)
  })

  it('keeps status readable while a writer owns the row and refuses the later stale writer', async () => {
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
    const first = coordinator.replace(box.id, org, candidate.policy, (revision) => revision === 'initial')
    await dispatched
    const second = coordinator
      .replace(box.id, org, { mode: 'enabled', allow_net: ['example.com'] }, (revision) => revision === 'initial')
      .then(
        () => ({ status: 200 }),
        (error) => ({ status: error.status }),
      )
    try {
      expect((await coordinator.status(box.id, org)).application_state).toBe('pending')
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
    expect(await second).toEqual({ status: 412 })
    expect(writes).toHaveLength(1)
  })

  it('confirms a lost HTTP acknowledgement only through completed Runtime readback', async () => {
    acknowledge = (_next, response) => response.destroy()
    const result = await coordinator.replace(box.id, org, candidate.policy)
    expect(writes).toHaveLength(1)
    expect(persistedOutbound(result)).toEqual(live)
    expect(outboundRecord(await store.read(box.id, org)).pending).toBeUndefined()
    expect((await coordinator.status(box.id, org)).application_state).toBe('confirmed')
  })

  it.each(['pending', 'uncertain'] as const)(
    'retains durable pending when a matching Runtime revision is still %s after lost ACK',
    async (phase) => {
      runtimePhase = phase
      acknowledge = (_next, response) => response.destroy()
      await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow()
      expect(writes).toHaveLength(1)
      const durable = await store.read(box.id, org)
      expect(persistedOutbound(durable).revision).toBe('initial')
      expect(outboundRecord(durable).pending?.candidate).toEqual(live)
      expect((await coordinator.status(box.id, org)).application_state).toBe('pending')
      runtimePhase = 'confirmed'
      await expect(
        coordinator.replace(box.id, org, candidate.policy, (revision) => revision === 'initial'),
      ).rejects.toMatchObject({ status: 412 })
      expect(persistedOutbound(await store.read(box.id, org))).toEqual(live)
      expect(writes).toHaveLength(1)
    },
  )

  it('does not clear dispatch intent merely because refusal readback still has the old revision', async () => {
    onApply = async () => {
      throw new Error('controlled peer refused before publication')
    }
    await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow()
    const durable = await store.read(box.id, org)
    expect(writes).toHaveLength(1)
    expect(persistedOutbound(durable)).toEqual(live)
    expect(outboundRecord(durable).pending?.candidate).toEqual(writes[0].candidate)
    expect((await coordinator.status(box.id, org)).application_state).toBe('pending')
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

  it.each(['applied', 'lost'] as const)(
    'handles %s restoration after a managed Cloud publication fails',
    async (outcome) => {
      const registry = new ProxyRegistryStore(primary, new ProxyCredentialCipher(undefined), true)
      const managed = new ManagedOutboundCoordinator(primary, registry)
      const name = `proxy-${randomUUID()}`
      const epoch = 'managed-cloud-restoration'
      await registry.create(org, { name, url: 'https://predecessor.example.com' })
      await store.locked(box.id, org, ({ write }) =>
        write({ version: 1, revision: live.revision, managed: { runnerId, epoch, binding: null } }),
      )
      let snapshot: ManagedReceipt['durable'] = { snapshot: live, binding: null }
      let prepared: Extract<ManagedCommand, { operation: 'prepare' }>['update'] | undefined
      const delivered: string[] = []
      const peer = async (_epoch: string, command: ManagedCommand): Promise<ManagedReceipt> => {
        if (command.operation === 'prepare' || command.operation === 'prepare_restore') {
          if (command.operation === 'prepare_restore') {
            expect(command.failed.candidate).toEqual(snapshot)
            expect(outboundRecord(await store.read(box.id, org)).managed.restoration).toEqual(command.update)
            expect(
              await primary.query(
                'SELECT kind, revision FROM outbound_proxy_reference WHERE box_id = $1 ORDER BY kind',
                [box.id],
              ),
            ).toEqual([
              { kind: 'committed', revision: 1 },
              { kind: 'pending', revision: 1 },
              { kind: 'retained', revision: 2 },
            ])
          }
          prepared = command.update
        }
        if (command.operation === 'apply') {
          expect(prepared.attempt_id).toBe(command.attempt_id)
          delivered.push(command.route.host)
          if (delivered.length === 3 && outcome === 'lost') throw new Error('Controlled restoration loss')
          snapshot = prepared.candidate
          prepared = undefined
        }
        return {
          runner_id: runnerId,
          epoch,
          durable: snapshot,
          installed: snapshot,
          pending_attempt: prepared?.attempt_id ?? null,
          unbind_settlement: null,
          rollback: null,
          retired_attempt: null,
        }
      }
      const protectedControl = async (b: Box) => Object.assign(await control(b), { managed: peer })
      const original = await managed.replace(box.id, org, live.policy, name, protectedControl)
      await registry.update(org, name, { url: 'https://candidate.example.com' })
      await refuseDisabledPublication(async () => {
        await expect(managed.replace(box.id, org, candidate.policy, name, protectedControl)).rejects.toThrow(
          'fixture refused disabled publication',
        )
      })
      expect(delivered).toEqual(['predecessor.example.com', 'candidate.example.com', 'predecessor.example.com'])
      const settled = await store.read(box.id, org)
      if (outcome === 'lost') {
        expect(persistedOutbound(settled)).toEqual(persistedOutbound(original))
        expect(outboundRecord(settled).managed.restoration.candidate.binding.registration_revision).toBe('1')
        await registry.update(org, name, { url: 'https://newer.example.com' })
        await managed.advance(box.id, org, protectedControl)
        expect(delivered).toHaveLength(3)
        expect(
          await primary.query('SELECT kind, revision FROM outbound_proxy_reference WHERE box_id = $1 ORDER BY kind', [
            box.id,
          ]),
        ).toEqual([
          { kind: 'committed', revision: 1 },
          { kind: 'pending', revision: 1 },
          { kind: 'retained', revision: 2 },
        ])
        return
      }
      expect(persistedOutbound(settled)).toEqual(snapshot.snapshot)
      expect(persistedOutbound(settled).revision).not.toBe(persistedOutbound(original).revision)
      expect(outboundRecord(settled).managed.binding.registration_revision).toBe('1')
      expect(
        await primary.query('SELECT kind, revision FROM outbound_proxy_reference WHERE box_id = $1', [box.id]),
      ).toEqual([{ kind: 'committed', revision: 1 }])
    },
  )

  it('reserves a fresh restoration before dispatch after an actual PostgreSQL publication failure', async () => {
    onApply = async (next) => {
      const record = outboundRecord(await new OutboundPolicyStore(primary).read(box.id, org))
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
    expect(persistedOutbound(await store.read(box.id, org))).toEqual(restored.candidate)
    expect((await coordinator.status(box.id, org)).application_state).toBe('confirmed')
  })

  it('retains the fresh restoration intent when its HTTP application fails', async () => {
    onApply = async () => {
      if (writes.length === 2) throw new Error('controlled peer refused restoration')
    }
    await refuseDisabledPublication(async () => {
      await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow()
    })
    expect(writes).toHaveLength(2)
    const durable = await store.read(box.id, org)
    expect(persistedOutbound(durable).revision).toBe('initial')
    expect(live).toEqual(writes[0].candidate)
    expect(outboundRecord(durable).pending).toEqual({
      expected: live.revision,
      candidate: writes[1].candidate,
      runnerId,
    })
    expect(writes[1].candidate.revision).not.toBe(live.revision)
    expect((await coordinator.status(box.id, org)).application_state).toBe('pending')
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
    expect(persistedOutbound(await store.read(box.id, org))).toEqual(newer)
  })

  it('does not restore blindly when the database is unavailable after application', async () => {
    onApply = async () => {
      proxy.rejectAfterCut = true
      proxy.arm('before')
    }
    await expect(coordinator.replace(box.id, org, candidate.policy)).rejects.toThrow()
    expect(writes).toHaveLength(1)
    const durable = await new OutboundPolicyStore(primary).read(box.id, org)
    expect(outboundRecord(durable).pending?.candidate).toEqual(live)
    expect(persistedOutbound(durable).revision).toBe('initial')
  }, 15000)
})
