import { execFileSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { Agent, createServer, Server } from 'node:https'
import type { ServerResponse } from 'node:http'
import { AddressInfo } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import axios from 'axios'
import { ConflictException } from '@nestjs/common'
import { Runner } from '../entities/runner.entity'
import { Box } from '../entities/box.entity'
import { RunnerService } from '../services/runner.service'
import { ProtectedBootstrapService } from '../services/protected-bootstrap.service'
import { OutboundCommitUnknown } from '../stores/outbound-policy.store'
import { RunnerAdapterV0 } from './runnerAdapter.v0'
import { ProtectedBootKey } from './protected-runner'

const runnerId = '8137cc0d-5d3f-43b8-aa32-b9304740269e'

describe('Protected Runner TLS and placement', () => {
  const directory = mkdtempSync(join(tmpdir(), 'runner-tls-'))
  const createClient = axios.create.bind(axios)
  let server: Server
  let endpoint: string
  let trusted: Buffer
  let untrusted: Buffer
  let deploymentCA: Buffer
  let otherKey: Buffer
  let trustedKey: Buffer
  let healthCalls: number
  let volumeRestarts: boolean
  let managedDiagnostic: unknown
  let prepareResets: number
  let holdPreparation: ((response: ServerResponse) => void) | undefined
  const prepareProofs: Array<{ body: string; authorization: string | string[] | undefined }> = []
  const received: { path: string; body: any }[] = []
  const boxId = '597da250-c3f6-4276-a0c2-25657a8fdeda'
  const bootPath = `/v1/boxes/${boxId}/network/outbound/bootstrap`
  const createCert = (name: string) => {
    const crt = join(directory, `${name}.crt`)
    const key = join(directory, `${name}.key`)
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
        `/CN=${name}`,
        '-addext',
        'basicConstraints=critical,CA:TRUE',
        '-addext',
        `subjectAltName=DNS:${name}`,
        '-keyout',
        key,
        '-out',
        crt,
      ],
      { stdio: 'ignore' },
    )
    return { cert: readFileSync(crt), key: readFileSync(key) }
  }
  const bootstrapStub = () => ({
    armManagedAttempt: jest.fn(async (): Promise<number | undefined> => undefined),
    reserve: jest.fn(),
    prepared: jest.fn(),
    settle: jest.fn(),
    beginRetirement: jest.fn(async (_box: string, _key: ProtectedBootKey, epoch?: string) => epoch),
  })
  const adapter = async (runner: Runner, bootstrap = bootstrapStub()) => {
    const instance = new RunnerAdapterV0(bootstrap as unknown as ProtectedBootstrapService)
    await instance.init(runner)
    return instance
  }
  const record = (overrides: Partial<Runner> = {}) =>
    ({
      id: runnerId,
      apiUrl: endpoint,
      apiVersion: '0',
      apiKey: 'test-bearer',
      availabilityScore: 1,
      ...overrides,
    }) as Runner
  beforeAll(async () => {
    const materials = createCert('localhost')
    trusted = materials.cert
    trustedKey = materials.key
    const other = createCert('another.test')
    untrusted = other.cert
    otherKey = other.key
    server = createServer(materials, (request, response) => {
      response.setHeader('Content-Type', 'application/json')
      if (request.url === '/') {
        healthCalls++
        response.end('{"status":"ok"}')
      } else if (
        request.url === '/v1/outbound-proxy/bootstrap' &&
        request.headers.authorization === 'Bearer test-bearer' &&
        request.headers['x-boxlite-runner-id'] === runnerId
      ) {
        response.end(
          JSON.stringify({
            runner_id: runnerId,
            version: 1,
            operations: [
              'prepare',
              'start',
              'receipt',
              'retire',
              'release-gate',
              'seal-gate',
              'managed-route',
              'nonblocking-epoch-control',
              ...(volumeRestarts ? ['restart-volumes'] : []),
            ],
          }),
        )
      } else if (
        request.method === 'POST' &&
        request.headers.authorization === 'Bearer test-bearer' &&
        (request.url === `/v1/boxes/${boxId}/network/outbound/managed-route` ||
          ['', '/prepare', '/receipt', '/retire', '/release-gate', '/seal-gate'].some(
            (suffix) => request.url === bootPath + suffix,
          ))
      ) {
        let incoming = ''
        request.setEncoding('utf8')
        request.on('data', (chunk) => {
          incoming += chunk
        })
        request.on('end', () => {
          const body = JSON.parse(incoming)
          received.push({ path: request.url!, body })
          if (request.url === `${bootPath}/prepare`) {
            prepareProofs.push({ body: incoming, authorization: request.headers['x-boxlite-bootstrap-key'] })
            if (holdPreparation) {
              holdPreparation(response)
              return
            }
            if (prepareResets > 0) {
              prepareResets--
              response.destroy()
              return
            }
          }
          if (request.url?.endsWith('/managed-route')) {
            const route = {
              binding: null,
              snapshot: { revision: 'live-revision', policy: { mode: 'enabled', allow_net: [] } },
              diagnostic: 'synthetic-private-field',
            }
            response.end(
              JSON.stringify({
                box_id: boxId,
                receipt: {
                  runner_id: runnerId,
                  epoch: 'fixture-epoch',
                  durable: route,
                  installed: route,
                  proxy_diagnostic: managedDiagnostic,
                  pending_attempt: null,
                  unbind_settlement: 'unbind-attempt',
                  rollback: null,
                  retired_attempt: null,
                },
              }),
            )
            return
          }
          const seal = request.url === `${bootPath}/seal-gate`
          const gate = seal || request.url === `${bootPath}/release-gate`
          const boot = {
            key: request.url === bootPath || gate ? body.key : body,
            epoch: 'fixture-epoch',
            outcome: request.url?.endsWith('/retire') ? 'retired' : 'confirmed',
            ...(body.recovery_generation ? { nativeId: 'prepared-box', generation: body.recovery_generation } : {}),
          }
          response.end(
            JSON.stringify(
              request.url === `${bootPath}/prepare`
                ? { box_id: boxId, native_id: 'prepared-box' }
                : {
                    box_id: boxId,
                    ...(gate ? { native_id: 'prepared-box' } : {}),
                    receipt: gate
                      ? {
                          boot,
                          generation: 'fixture-generation',
                          sealed: seal,
                          closed: seal,
                        }
                      : boot,
                  },
            ),
          )
        })
      } else {
        response.writeHead(404).end()
      }
    })
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    endpoint = `https://localhost:${(server.address() as AddressInfo).port}`
  })

  beforeEach(() => {
    healthCalls = 0
    volumeRestarts = false
    managedDiagnostic = undefined
    prepareResets = 0
    holdPreparation = undefined
    prepareProofs.length = 0
    received.length = 0
    deploymentCA = trusted
    server.setSecureContext({ key: trustedKey, cert: trusted })
    // Supply the test CA at the transport boundary as the host trust store would.
    jest.spyOn(axios, 'create').mockImplementation((config) =>
      createClient({
        ...config,
        httpsAgent: new Agent({ ...config?.httpsAgent?.options, ca: deploymentCA }),
      }),
    )
  })

  afterEach(() => jest.restoreAllMocks())

  afterAll(async () => {
    server?.closeAllConnections()
    if (server) await new Promise<void>((resolve) => server.close(() => resolve()))
    rmSync(directory, { recursive: true, force: true })
  })

  it('probes a normally trusted V0 HTTPS endpoint without proxy enrollment', async () => {
    const runner = await adapter(record())
    await expect(runner.healthCheck()).resolves.toBeUndefined()
    await expect(runner.supportsProtectedBootstrap()).resolves.toBe(true)
  })

  it('reconciles a lost reservation reply using the original fingerprints before dispatch', async () => {
    const bootstrap = bootstrapStub()
    bootstrap.reserve.mockRejectedValueOnce(new OutboundCommitUnknown(new Error('lost commit reply')))
    const runner = await adapter(record(), bootstrap)
    const box = { id: boxId, runnerId, mem: 1, outboundEnabled: true } as Box
    const key: ProtectedBootKey = {
      runner_id: runnerId,
      attempt_id: 'fixture-attempt',
      registration_id: 'fixture-registration',
      registration_revision: '3',
      policy: { revision: 'fixture-policy', policy: { mode: 'enabled', allow_net: [] } },
    }

    await expect(
      runner.createProtectedBox(box, 'alpine', key, async () => ({
        scheme: 'https',
        host: 'provider.example.com',
        port: 443,
      })),
    ).resolves.toMatchObject({ outcome: 'confirmed' })
    expect(bootstrap.reserve).toHaveBeenCalledTimes(2)
    expect(bootstrap.reserve.mock.calls[1]).toEqual(bootstrap.reserve.mock.calls[0])
    expect(received.map(({ path }) => path)).toEqual([`${bootPath}/prepare`, bootPath])
  })

  it.each([new ConflictException('Box requested stop'), new Error('activity update failed')])(
    'retires a confirmed Runner launch when settlement fails with %s',
    async (failure) => {
      const bootstrap = bootstrapStub()
      bootstrap.settle.mockRejectedValueOnce(failure).mockRejectedValueOnce(failure)
      const runner = await adapter(record(), bootstrap)
      const box = { id: boxId, runnerId, mem: 1, outboundEnabled: true } as Box
      const key: ProtectedBootKey = {
        runner_id: runnerId,
        attempt_id: 'fixture-attempt',
        registration_id: 'fixture-registration',
        registration_revision: '3',
        policy: { revision: 'fixture-policy', policy: { mode: 'enabled', allow_net: [] } },
      }

      await expect(
        runner.createProtectedBox(box, 'alpine', key, async () => ({
          scheme: 'https',
          host: 'provider.example.com',
          port: 443,
        })),
      ).rejects.toThrow(failure.message)
      expect(received.map(({ path }) => path)).toEqual([
        `${bootPath}/prepare`,
        bootPath,
        `${bootPath}/receipt`,
        `${bootPath}/retire`,
      ])
      expect(bootstrap.settle).toHaveBeenCalledTimes(3)
    },
  )

  it('retires the original reservation when its recovery transaction fails before commit', async () => {
    const bootstrap = bootstrapStub()
    bootstrap.reserve
      .mockRejectedValueOnce(new OutboundCommitUnknown(new Error('lost commit reply')))
      .mockRejectedValueOnce(new Error('reservation read failed'))
    const runner = await adapter(record(), bootstrap)
    const box = { id: boxId, runnerId, mem: 1, outboundEnabled: true } as Box
    const key: ProtectedBootKey = {
      runner_id: runnerId,
      attempt_id: 'fixture-attempt',
      registration_id: 'fixture-registration',
      registration_revision: '3',
      policy: { revision: 'fixture-policy', policy: { mode: 'enabled', allow_net: [] } },
    }

    await expect(
      runner.createProtectedBox(box, 'alpine', key, async () => ({
        scheme: 'https',
        host: 'provider.example.com',
        port: 443,
      })),
    ).rejects.toThrow('reservation read failed')
    expect(received.map(({ path }) => path)).toEqual([`${bootPath}/retire`])
    expect(bootstrap.beginRetirement).toHaveBeenCalledWith(box.id, key, undefined, true)
  })

  it('distinguishes volume-backed restarts from the existing protected boot operations', async () => {
    const runner = await adapter(record())
    await expect(runner.supportsProtectedBootstrap(true)).resolves.toBe(true)
    await expect(runner.supportsProtectedBootstrap(true, true)).resolves.toBe(false)
    volumeRestarts = true
    await expect(runner.supportsProtectedBootstrap(true, true)).resolves.toBe(true)
  })

  it('rejects TLS outside the deployment trust store', async () => {
    deploymentCA = untrusted
    const bad = await adapter(record())
    await expect(bad.healthCheck()).rejects.toThrow()
    await expect(bad.supportsProtectedBootstrap()).resolves.toBe(false)
    expect(healthCalls).toBe(0)
  })

  it('rejects a trusted certificate whose SAN does not match the registered endpoint', async () => {
    server.setSecureContext({ key: otherKey, cert: untrusted })
    deploymentCA = untrusted
    const wrongName = await adapter(record())
    await expect(wrongName.healthCheck()).rejects.toThrow()
    await expect(wrongName.supportsProtectedBootstrap()).resolves.toBe(false)
    expect(healthCalls).toBe(0)
  })

  it('selects the HTTPS V0 even when over ten higher scoring Runners are ineligible', async () => {
    const best = record()
    const higher = Array.from({ length: 12 }, (_, i) =>
      record({ id: `v2-${i}`, apiVersion: '2', availabilityScore: 100 + i }),
    )
    const anotherV0 = record({ id: 'wrong-runner-id', availabilityScore: 201 })
    const factory = {
      create: jest.fn(async (runner: Runner) =>
        runner.apiVersion === '2' ? { protectedBootstrapCapability: async () => 'unverified' } : adapter(runner),
      ),
    }
    const service = new RunnerService(
      { find: jest.fn().mockResolvedValue([...higher, anotherV0, best]) } as any,
      factory as any,
      {} as any,
      {} as any,
      { getOrThrow: () => 1 } as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
    )
    await expect(service.getRandomAvailableRunner({ requiresProtectedProxyBootstrap: true })).resolves.toBe(best)
    expect(factory.create).toHaveBeenCalledTimes(higher.length + 2)
    expect(factory.create).toHaveBeenCalledWith(best)
    expect(factory.create).toHaveBeenCalledWith(higher[0])
  })

  it.each([
    ['runner_proxy_tls_unsupported', ['0', '2']],
    ['runner_proxy_unsupported', ['2']],
  ])('refuses an incompatible placement with %s', async (code, versions) => {
    const runners = versions.map((apiVersion) => record({ apiVersion, apiUrl: 'http://localhost:8080' }))
    const create = jest.fn(async () => ({ protectedBootstrapCapability: async () => 'unverified' }))
    const service = new RunnerService(
      { find: jest.fn().mockResolvedValue(runners) } as any,
      { create } as any,
      {} as any,
      {} as any,
      { getOrThrow: () => 1 } as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
    )

    await expect(service.getRandomAvailableRunner({ requiresProtectedProxyBootstrap: true })).rejects.toMatchObject({
      status: 503,
      response: { code: 'outbound_create_rejected' },
      diagnostic: code,
    })
    expect(create).toHaveBeenCalledTimes(1)
    expect(create).toHaveBeenCalledWith(runners.find(({ apiVersion }) => apiVersion === '2'))
  })

  it('keeps the generic capacity error if any candidate is inconclusive', async () => {
    const service = Object.create(RunnerService.prototype) as RunnerService
    Object.assign(service, {
      runnerRepository: { find: async () => [record({ apiVersion: '2' }), record({ id: 'wrong-runner-id' })] },
      runnerAdapterFactory: {
        create: async (runner: Runner) =>
          runner.apiVersion === '2' ? { protectedBootstrapCapability: async () => 'unverified' } : adapter(runner),
      },
      configService: { getOrThrow: () => 1 },
    })
    await expect(service.getRandomAvailableRunner({ requiresProtectedProxyBootstrap: true })).rejects.toMatchObject({
      status: 400,
      response: 'No available runners',
    })
  })

  it('admits a freshly capable V2 Runner without an inbound API endpoint', async () => {
    const runner = record({ apiVersion: '2', apiUrl: null, proxyUrl: null })
    const service = Object.create(RunnerService.prototype) as RunnerService
    Object.assign(service, {
      runnerRepository: { find: async () => [runner] },
      runnerAdapterFactory: { create: async () => ({ protectedBootstrapCapability: async () => 'supported' }) },
      configService: { getOrThrow: () => 1 },
    })
    await expect(service.getRandomAvailableRunner({ requiresProtectedProxyBootstrap: true })).resolves.toBe(runner)
  })

  it.each([
    [undefined, undefined],
    [{ code: 'proxy_timeout' }, undefined],
    ['future_error', undefined],
    ['proxy_timeout', 'proxy_timeout'],
  ])('decodes optional Runner diagnostic %p independently of installed evidence', async (wire, expected) => {
    managedDiagnostic = wire
    const chosen = await adapter(record())
    const receipt = await chosen.managedOutbound(boxId, 'fixture-epoch', { operation: 'inspect' })
    expect(receipt.installed).toEqual(receipt.durable)
    expect(receipt.installed?.snapshot.revision).toBe('live-revision')
    if (expected) expect(receipt.proxy_diagnostic).toBe(expected)
    else expect(receipt).not.toHaveProperty('proxy_diagnostic')
  })

  it('only loads the credential after the selected Runner proves bootstrap capability', async () => {
    const box = { id: boxId, runnerId, mem: 1, outboundEnabled: true } as Box
    const key: ProtectedBootKey = {
      runner_id: runnerId,
      attempt_id: 'fixture-attempt',
      registration_id: 'fixture-registration',
      registration_revision: '3',
      policy: { revision: 'fixture-policy', policy: { mode: 'enabled', allow_net: [] } },
    }
    const loadRoute = jest.fn(async () => ({
      scheme: 'https' as const,
      host: 'provider.example.com',
      port: 443,
      credential: { username: 'fixture-user', password: 'fixture-proxy-secret' },
    }))
    const other = await adapter(record({ id: 'wrong-runner-id' }))
    await expect(other.createProtectedBox(box, 'alpine', key, loadRoute)).rejects.toThrow()
    expect(loadRoute).not.toHaveBeenCalled()
    expect(received).toHaveLength(0)

    const chosen = await adapter(record())
    await expect(chosen.createProtectedBox(box, 'alpine', key, loadRoute)).resolves.toEqual({
      key,
      epoch: 'fixture-epoch',
      outcome: 'confirmed',
    })
    expect(loadRoute).toHaveBeenCalledTimes(1)
    expect(received).toHaveLength(2)
    expect(received[0].body).toMatchObject({
      key,
      configuration: { id: boxId, skipStart: true, outboundEnabled: false },
    })
    expect(JSON.stringify(received[0].body)).not.toContain('fixture-proxy-secret')
    expect(received[1].body).toMatchObject({ key, credential: { password: 'fixture-proxy-secret' } })
    await expect(chosen.readProtectedBoot(boxId, key, 'fixture-epoch')).resolves.toMatchObject({ outcome: 'confirmed' })
    await expect(chosen.readProtectedBoot(boxId, key, 'different-epoch')).rejects.toThrow(
      'exact protected bootstrap evidence',
    )
    await expect(chosen.retireProtectedBoot(boxId, key, 'different-epoch')).rejects.toThrow(
      'exact protected bootstrap evidence',
    )
    await expect(chosen.retireProtectedBoot(boxId, key, 'fixture-epoch')).resolves.toEqual({
      key,
      epoch: 'fixture-epoch',
      outcome: 'retired',
    })
  })

  it('requires exact epoch, generation and gate state in the Runner receipt', async () => {
    const chosen = await adapter(record())
    const key: ProtectedBootKey = {
      runner_id: runnerId,
      attempt_id: 'fixture-attempt',
      registration_id: 'fixture-registration',
      registration_revision: '3',
      policy: { revision: 'fixture-policy', policy: { mode: 'enabled', allow_net: [] } },
    }
    expect(await chosen.supportsProtectedBootstrap(true)).toBe(true)
    await expect(
      chosen.changeProtectedBootGate(boxId, key, 'fixture-epoch', 'fixture-generation', 'seal'),
    ).resolves.toBe('prepared-box')
    await expect(
      chosen.changeProtectedBootGate(boxId, key, 'fixture-epoch', 'different-generation', 'release'),
    ).rejects.toThrow('exact protected recovery gate change')
    await expect(
      chosen.changeProtectedBootGate(boxId, key, 'different-epoch', 'fixture-generation', 'seal'),
    ).rejects.toThrow('exact protected bootstrap evidence')
  })

  it.each([1, 5])('limits exact preparation replay after %d resets', async (resets) => {
    prepareResets = resets
    const bootstrap = bootstrapStub()
    const chosen = await adapter(record(), bootstrap)
    const box = { id: boxId, runnerId, mem: 1 } as Box
    const key: ProtectedBootKey = {
      runner_id: runnerId,
      attempt_id: 'fixture-prepare-attempt',
      registration_id: 'fixture-registration',
      registration_revision: '1',
      policy: { revision: 'fixture-policy', policy: { mode: 'enabled', allow_net: [] } },
    }
    const launch = chosen.startProtectedBox(boxId, key, 'fixture-generation', false, undefined, {
      box,
      image: 'alpine',
      metadata: {},
      nested: false,
    })
    if (resets === 1) {
      await expect(launch).resolves.toMatchObject({ key, nativeId: 'prepared-box', outcome: 'confirmed' })
      expect(received.map(({ path }) => path)).toEqual([`${bootPath}/prepare`, `${bootPath}/prepare`, bootPath])
      expect(bootstrap.prepared).toHaveBeenCalledTimes(1)
      expect(prepareProofs).toHaveLength(2)
    } else {
      await expect(launch).rejects.toThrow('Protected Runner bootstrap outcome is unconfirmed')
      expect(received.every(({ path }) => path === `${bootPath}/prepare`)).toBe(true)
      expect(bootstrap.prepared).not.toHaveBeenCalled()
      expect(prepareProofs).toHaveLength(4)
    }
    expect(bootstrap.armManagedAttempt).toHaveBeenCalledTimes(1)
    expect(prepareProofs.every((proof) => proof.body === prepareProofs[0].body)).toBe(true)
    expect(prepareProofs.every((proof) => proof.authorization === prepareProofs[0].authorization)).toBe(true)
  })

  it('sends no preparation after the exact attempt has expired', async () => {
    const bootstrap = bootstrapStub()
    bootstrap.armManagedAttempt.mockResolvedValue(Date.now() - 1)
    const chosen = await adapter(record(), bootstrap)
    const box = { id: boxId, runnerId, mem: 1 } as Box
    const key: ProtectedBootKey = {
      runner_id: runnerId,
      attempt_id: 'expired-prepare-attempt',
      registration_id: 'fixture-registration',
      registration_revision: '1',
      policy: { revision: 'fixture-policy', policy: { mode: 'enabled', allow_net: [] } },
    }
    await expect(
      chosen.startProtectedBox(boxId, key, 'fixture-generation', false, undefined, {
        box,
        image: 'alpine',
        metadata: {},
        nested: false,
      }),
    ).rejects.toThrow('Protected Runner bootstrap outcome is unconfirmed')
    expect(received).toHaveLength(0)
    expect(bootstrap.prepared).not.toHaveBeenCalled()
    expect(bootstrap.beginRetirement).toHaveBeenCalledWith(boxId, key, undefined, true)
  })

  it.each([200, 422])('settles one held preparation with HTTP %d', async (status) => {
    const bootstrap = bootstrapStub()
    bootstrap.armManagedAttempt.mockResolvedValue(Date.now() + 30_000)
    const chosen = await adapter(record(), bootstrap)
    const box = { id: boxId, runnerId, mem: 1 } as Box
    const key: ProtectedBootKey = {
      runner_id: runnerId,
      attempt_id: 'fixture-held-prepare',
      registration_id: 'fixture-registration',
      registration_revision: '1',
      policy: { revision: 'fixture-policy', policy: { mode: 'enabled', allow_net: [] } },
    }
    const held = new Promise<ServerResponse>((resolve) => {
      holdPreparation = resolve
    })
    const launch = chosen.startProtectedBox(boxId, key, 'fixture-generation', false, undefined, {
      box,
      image: 'alpine',
      metadata: {},
      nested: false,
    })
    const response = await Promise.race([
      held,
      launch.then(() => {
        throw new Error('prepare was never held')
      }),
    ])
    expect(bootstrap.prepared).not.toHaveBeenCalled()
    response.writeHead(status).end(JSON.stringify({ box_id: boxId, native_id: 'prepared-box' }))

    if (status === 200) {
      await expect(launch).resolves.toMatchObject({ key, nativeId: 'prepared-box', outcome: 'confirmed' })
      expect(bootstrap.prepared).toHaveBeenCalledWith(boxId, key, 'prepared-box')
      expect(received.map(({ path }) => path)).toEqual([`${bootPath}/prepare`, bootPath])
    } else {
      await expect(launch).rejects.toThrow('Protected Runner bootstrap outcome is unconfirmed')
      expect(bootstrap.beginRetirement).toHaveBeenCalledWith(boxId, key, undefined, true)
      expect(received.map(({ path }) => path)).toEqual([`${bootPath}/prepare`])
    }
    expect(prepareProofs).toHaveLength(1)
  })

  it('arms the managed attempt and sends only its proxy reference over V0 HTTPS', async () => {
    const bootstrap = bootstrapStub()
    const chosen = await adapter(record(), bootstrap)
    const box = { id: boxId, runnerId, mem: 1, outboundEnabled: true } as Box
    const key: ProtectedBootKey = {
      runner_id: runnerId,
      attempt_id: 'fixture-attempt',
      registration_id: 'fixture-registration',
      registration_revision: '3',
      policy: { revision: 'fixture-policy', policy: { mode: 'enabled', allow_net: [] } },
    }
    bootstrap.armManagedAttempt.mockImplementationOnce(async () => {
      expect(received).toHaveLength(0)
      return undefined
    })
    const generation = 'fixture-generation'
    await expect(
      chosen.startProtectedBox(boxId, key, generation, undefined, undefined, {
        box,
        image: 'alpine',
        metadata: {},
        nested: false,
      }),
    ).resolves.toMatchObject({ nativeId: 'prepared-box', generation })
    expect(received.map(({ path }) => path)).toEqual([`${bootPath}/prepare`, bootPath])
    expect(received[1].body).toEqual({ key, recovery_generation: generation })
  })

  it('requests nonblocking Runner leases on every epoch control call', async () => {
    const chosen = await adapter(record())
    const key: ProtectedBootKey = {
      runner_id: runnerId,
      attempt_id: 'fixture-attempt',
      registration_id: 'fixture-registration',
      registration_revision: '3',
      policy: { revision: 'fixture-policy', policy: { mode: 'enabled', allow_net: [] } },
    }
    await chosen.changeProtectedBootGate(boxId, key, 'fixture-epoch', 'fixture-generation', 'release')
    await chosen.changeProtectedBootGate(boxId, key, 'fixture-epoch', 'fixture-generation', 'seal')
    await chosen.managedOutbound(boxId, 'fixture-epoch', { operation: 'inspect' })
    expect(received.map(({ body }) => body.lease_mode)).toEqual(['try', 'try', 'try'])
  })

  it('uses V0 HTTPS for managed route readback and verifies scope', async () => {
    const chosen = await adapter(record())
    const receipt = await chosen.managedOutbound(boxId, 'fixture-epoch', { operation: 'inspect' })
    expect(receipt.durable.binding).toBeNull()
    expect(receipt.unbind_settlement).toBe('unbind-attempt')
    expect(JSON.stringify(receipt)).not.toContain('synthetic-private-field')
    await expect(chosen.managedOutbound(boxId, 'stale-epoch', { operation: 'inspect' })).rejects.toThrow(
      'exact managed outbound evidence',
    )
  })
})
