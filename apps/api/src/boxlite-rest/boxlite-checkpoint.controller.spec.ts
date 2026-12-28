// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import {
  BadRequestException,
  ConflictException,
  ForbiddenException,
  NotFoundException,
  RequestTimeoutException,
  ServiceUnavailableException,
  UnauthorizedException,
  type INestApplication,
} from '@nestjs/common'
import { AllExceptionsFilter } from '../filters/all-exceptions.filter'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { PassportModule } from '@nestjs/passport'
import { Test } from '@nestjs/testing'
import type { AddressInfo } from 'node:net'
import { randomUUID } from 'node:crypto'
import { ApiKeyStrategy } from '../auth/api-key.strategy'
import { ProxyRegistryStore } from '../box/outbound-proxy/proxy-registry.store'
import { BoxliteOutboundProxyController } from './boxlite-outbound-proxy.controller'
import { JwtStrategy } from '../auth/jwt.strategy'
import { CheckpointService } from '../box/services/checkpoint.service'
import { CheckpointRecoverService } from '../box/services/checkpoint-recover.service'
import { BoxStateWaiterService } from '../box/services/box-state-waiter.service'
import { BoxState } from '../box/enums/box-state.enum'
import { OrganizationMemberRole } from '../organization/enums/organization-member-role.enum'
import { OrganizationResourcePermission as Permission } from '../organization/enums/organization-resource-permission.enum'
import { OrganizationService } from '../organization/services/organization.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { SystemRole } from '../user/enums/system-role.enum'
import { BoxliteCheckpointController } from './boxlite-checkpoint.controller'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { BoxUsageService } from '../usage/services/box-usage.service'
import { CommerceBoxLimitService } from './commerce-box-limit.service'
import { BoxliteBoxController } from './boxlite-box.controller'
import { BoxService } from '../box/services/box.service'
import { BoxController } from '../box/controllers/box.controller'
import { AttachTicketService } from '../box/services/attach-ticket.service'
import { RunnerService } from '../box/services/runner.service'
import { BoxAutoResumeService } from '../box/services/box-auto-resume.service'
import { TunnelService } from '../box/services/tunnel.service'
import { BoxliteProxyController } from './boxlite-proxy.controller'
import { RunnerProxyAgents } from './runner-proxy-agents'
import { MetricsInterceptor } from '../interceptors/metrics.interceptor'
import { McpDelegation, MCP_DELEGATION_HEADER } from '../auth/mcp-delegation'
import { billingAdmission } from '../box/services/billing-admission'
import { RequestReplayInterceptor } from './request-replay.interceptor'

jest.mock('http-proxy-middleware', () => ({ createProxyMiddleware: jest.fn(), fixRequestBody: jest.fn() }))

// Real HTTP, Passport API-key validation and organization permission guards;
// credential storage, membership, Redis and checkpoint persistence are fixtures.
describe('Hosted Box and Checkpoint REST authentication and request admission', () => {
  let app: INestApplication
  const organizationId = 'checkpoint-org'
  const secondOrg = 'second-member-org'
  const capture = jest.fn()
  const proxies = { list: jest.fn(), get: jest.fn(), create: jest.fn(), update: jest.fn(), remove: jest.fn() }
  const checkpoints = { create: jest.fn(), list: jest.fn(), get: jest.fn(), remove: jest.fn() }
  const recovery = { createBox: jest.fn() }
  const boxes = {
    setOutboundNetwork: jest.fn(),
    create: jest.fn(),
    findOneByIdOrName: jest.fn(),
    getOrganizationId: jest.fn(),
    start: jest.fn(),
    toBoxDto: jest.fn(),
    assertCommerciallyAdmitted: BoxService.prototype.assertCommerciallyAdmitted,
  }
  const waiter = { waitForStarted: jest.fn() }
  const limits = { resolveMaxCreatedBoxes: jest.fn() }
  const replay = { session: jest.fn() }
  const created = { id: 'target-id', name: 'target', state: BoxState.STARTED, cpu: 4, memory: 8 }
  const record = {
    id: 'checkpoint-id',
    name: 'base',
    sourceBoxId: 'source-id',
    state: 'creating',
    createdAt: new Date('2026-11-06T00:00:00Z'),
    arcPath: 'gs://private/artifact',
    environment: { env: { INTERNAL: 'not-public' } },
    archive: null,
  }

  beforeAll(async () => {
    const entries = new Map<string, string>()
    const redis = {
      duplicate: () => ({ subscribe: jest.fn(), on: jest.fn() }),
      get: async (key: string) => entries.get(key) ?? null,
      set: async (key: string, value: string) => {
        entries.set(key, value)
        return 'OK'
      },
      setex: async (key: string, _ttl: number, value: string) => {
        entries.set(key, value)
        return 'OK'
      },
    }
    const users = {
      findOne: async (id: string) => ({
        id,
        role: SystemRole.USER,
        email: 'fixture@example.test',
        emailVerified: true,
      }),
    }
    const config = { get: (key: string) => (key === 'proxy.apiKey' ? 'checkpoint-proxy-key' : 30) }
    const apiKeys = {
      getApiKeyByValue: async (token: string) => {
        if (
          ![
            'checkpoint-write-key',
            'second-org-write-key',
            'checkpoint-read-key',
            'checkpoint-write-only-key',
            'checkpoint-expired-key',
            'proxy-reader',
            'proxy-writer',
          ].includes(token)
        )
          throw new UnauthorizedException()
        const grants: Record<string, Permission[]> = {
          'checkpoint-read-key': [Permission.READ_IMAGES],
          'proxy-reader': [Permission.READ_PROXIES],
          'proxy-writer': [Permission.WRITE_PROXIES],
        }
        return {
          organizationId: token === 'second-org-write-key' ? secondOrg : organizationId,
          userId: 'owner',
          name: token,
          permissions: grants[token] ?? [Permission.WRITE_BOXES],
          expiresAt: token === 'checkpoint-expired-key' ? new Date(0) : undefined,
        }
      },
      updateLastUsedAt: jest.fn().mockResolvedValue(undefined),
    }
    const membership = async (org: string, userId: string) =>
      [organizationId, secondOrg].includes(org)
        ? { organizationId: org, userId, role: OrganizationMemberRole.OWNER }
        : null
    const module = await Test.createTestingModule({
      imports: [PassportModule.register({ session: false })],
      controllers: [
        BoxliteCheckpointController,
        BoxliteBoxController,
        BoxliteOutboundProxyController,
        BoxliteProxyController,
        BoxController,
      ],
      providers: [
        { provide: ProxyRegistryStore, useValue: proxies },
        { provide: CheckpointService, useValue: checkpoints },
        { provide: CheckpointRecoverService, useValue: recovery },
        { provide: BoxService, useValue: boxes },
        { provide: RunnerService, useValue: {} },
        { provide: BoxAutoResumeService, useValue: {} },
        { provide: TunnelService, useValue: {} },
        RunnerProxyAgents,
        { provide: AttachTicketService, useValue: {} },
        { provide: BoxStateWaiterService, useValue: waiter },
        { provide: CommerceBoxLimitService, useValue: limits },
        { provide: BoxUsageService, useValue: {} },
        { provide: getRedisConnectionToken(), useValue: redis },
        { provide: OrganizationService, useValue: { findOne: async (id: string) => ({ id }) } },
        {
          provide: OrganizationUserService,
          useValue: {
            assertProxyAccess: async (
              actor: { organizationId: string; userId: string; apiKey?: { permissions: Permission[] } },
              permissions: Permission[],
            ) => {
              if (
                actor.userId !== 'owner' ||
                ![organizationId, secondOrg].includes(actor.organizationId) ||
                !permissions.every((permission) => actor.apiKey?.permissions.includes(permission))
              )
                throw new ForbiddenException()
            },
            findOne: membership,
            findOneCached: membership,
          },
        },
        {
          provide: ApiKeyStrategy,
          useFactory: () =>
            new ApiKeyStrategy(
              redis as never,
              apiKeys as never,
              users as never,
              config as never,
              { findByApiKey: async () => null } as never,
              { findOneByProxyApiKey: async () => null } as never,
            ),
        },
        {
          provide: JwtStrategy,
          useFactory: () =>
            new JwtStrategy(
              { issuer: 'http://127.0.0.1:1', audience: 'checkpoint-tests', jwksUri: 'http://127.0.0.1:1/jwks' },
              users as never,
              config as never,
              { recordFirstUse: async () => undefined } as never,
            ),
        },
      ],
    })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    app = module.createNestApplication()
    app.setGlobalPrefix('api')
    app.useGlobalInterceptors(
      new RequestReplayInterceptor(replay as never),
      new MetricsInterceptor(
        { getOrThrow: () => 'test', get: () => undefined } as never,
        { enabled: true, capture } as never,
      ),
    )
    app.useGlobalFilters(new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never))
    await app.listen(0, '127.0.0.1')
  })

  afterAll(async () => {
    await app?.close()
  })
  afterEach(() => billingAdmission.replace([]))
  beforeEach(() => {
    jest.clearAllMocks()
    checkpoints.create.mockResolvedValue(record)
    checkpoints.get.mockResolvedValue(record)
    checkpoints.list.mockResolvedValue({ checkpoints: [record], nextPageToken: undefined })
    recovery.createBox.mockReset().mockResolvedValue({ id: 'target-id' })
    waiter.waitForStarted.mockReset().mockResolvedValue(created)
    limits.resolveMaxCreatedBoxes.mockReset().mockResolvedValue(2)
    replay.session.mockReset().mockResolvedValue({
      heartbeat: async () => undefined,
      complete: async () => undefined,
      markRetryable: async () => undefined,
      markUnknown: async () => undefined,
    })
  })

  function request(path: string, token?: string, body?: unknown, method?: string, headers?: Record<string, string>) {
    return fetch(`http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}/api${path}`, {
      method: method ?? (body === undefined ? 'GET' : 'POST'),
      headers: {
        'content-type': 'application/json',
        ...headers,
        ...(token ? { authorization: `Bearer ${token}` } : {}),
      },
      body: body === undefined ? undefined : JSON.stringify(body),
    })
  }

  describe.each(['/v1/proxies', '/v1/default/proxies'])('%s', (collection) => {
    const registration_id = randomUUID()
    const registration = { name: 'office', url: 'https://proxy.example' }
    const item = { ...registration, registration_id, credential_configured: false }
    const edit = { registration_id, credential: null }

    it.each([
      ['GET', '', undefined, 'list', 200],
      ['GET', '/office', undefined, 'get', 200],
      ['POST', '', registration, 'create', 201],
      ['PATCH', '/office', edit, 'update', 200],
      ['DELETE', `/office?registration_id=${registration_id}`, undefined, 'remove', 204],
    ] as const)('checks %s %s permissions before storage', async (method, suffix, body, operation, status) => {
      const send = (key?: string) => request(collection + suffix, key, body, method)
      const read = method === 'GET'
      const storage = proxies[operation]
      storage.mockResolvedValue(operation === 'list' ? [item] : item)
      expect((await send()).status).toBe(401)
      expect((await send('checkpoint-write-only-key')).status).toBe(403)
      expect((await send(read ? 'proxy-writer' : 'proxy-reader')).status).toBe(403)
      expect(storage).not.toHaveBeenCalled()
      expect((await send(read ? 'proxy-reader' : 'proxy-writer')).status).toBe(status)
      expect(storage).toHaveBeenCalledTimes(1)
      expect(storage.mock.calls[0][0]).toBe(organizationId)
    })

    it.each([
      { kind: 'omitted', credential: undefined },
      { kind: 'null', credential: null },
      { kind: 'provided', credential: { username: 'operator', password: 'fixture' } },
    ])('accepts POST with $kind credential', async ({ credential }) => {
      proxies.create.mockResolvedValue({ ...item, credential_configured: credential != null })
      const response = await request(collection, 'proxy-writer', { ...registration, credential })
      expect(response.status).toBe(201)
      expect(proxies.create.mock.calls[0]).toStrictEqual([organizationId, { ...registration, credential }])
      expect(await response.json()).not.toHaveProperty('credential')
    })
  })

  it.each(['If-Match', 'X-Boxlite-Outbound-Revision'])('rejects outbound %s before replay', async (header) => {
    const put = (headers: Record<string, string>) =>
      request('/v1/boxes/target-id/network/outbound', 'checkpoint-write-key', { mode: 'enabled' }, 'PUT', headers)
    const completed = '550e8400-e29b-41d4-a716-446655440000'
    const saved = { mode: 'enabled', allow_net: [] }
    boxes.setOutboundNetwork.mockResolvedValue({ outboundEnabled: true })
    expect((await put({ 'Idempotency-Key': completed })).status).toBe(200)
    replay.session.mockClear().mockResolvedValue({ response: { status: 200, body: JSON.stringify(saved) } })
    for (const key of [undefined, '550e8400-e29b-41d4-a716-446655440001', completed]) {
      for (const value of ['', '*', 'old', 'old, new']) {
        const response = await put({ ...(key && { 'Idempotency-Key': key }), [header]: value })
        expect(response.status).toBe(400)
      }
    }
    expect(replay.session).not.toHaveBeenCalled()
    expect(await (await put({ 'Idempotency-Key': completed })).json()).toEqual(saved)
    expect(boxes.setOutboundNetwork).toHaveBeenCalledTimes(1)
  })

  it.each([
    ['POST', '/v1/boxes/missing/start', undefined],
    ['POST', '/v1/boxes/missing/exec', { cmd: ['true'] }],
    ['GET', '/v1/boxes/missing/files', undefined],
    ['PUT', '/v1/boxes/missing/files', undefined],
    ['POST', '/v1/checkpoints', { source_box_id: 'missing' }],
    ['POST', '/box/missing/recover', undefined],
  ] as const)('refuses %s %s before resolving the target', async (method, path, body) => {
    billingAdmission.replace([organizationId])
    const missing = new NotFoundException('Box not found')
    boxes.findOneByIdOrName.mockRejectedValue(missing)
    boxes.getOrganizationId.mockRejectedValue(missing)
    checkpoints.create.mockRejectedValue(missing)
    const response = await request(path, 'checkpoint-write-key', body, method)
    expect(response.status).toBe(403)
    expect(await response.json()).toMatchObject({
      code: 'insufficient_balance',
      message: 'Insufficient balance. Top up your organization to continue.',
    })
    expect(boxes.findOneByIdOrName).not.toHaveBeenCalled()
    expect(boxes.getOrganizationId).not.toHaveBeenCalled()
    expect(checkpoints.create).not.toHaveBeenCalled()
  })

  it('admits the same member in a funded organization and keeps Box lookups scoped to it', async () => {
    billingAdmission.replace([organizationId])
    const box = { ...created, organizationId: secondOrg }
    boxes.findOneByIdOrName.mockImplementation(async (id, org) => {
      if (id === box.id && org === secondOrg) return box
      throw new NotFoundException('Box not found')
    })
    boxes.start.mockResolvedValue(box)
    boxes.toBoxDto.mockResolvedValue(box)
    const start = (org: string, id: string, key: string) =>
      request(`/v1/${org}/boxes/${id}/start`, key, undefined, 'POST', { 'Idempotency-Key': randomUUID() })

    for (const id of [box.id, 'missing']) {
      const denied = await start(organizationId, id, 'checkpoint-write-key')
      expect(denied.status).toBe(403)
      expect(await denied.json()).toMatchObject({ code: 'insufficient_balance' })
    }
    expect(boxes.findOneByIdOrName).not.toHaveBeenCalled()
    expect(replay.session).not.toHaveBeenCalled()

    const wrongKey = await start(secondOrg, box.id, 'checkpoint-write-key')
    expect(wrongKey.status).toBe(403)
    expect((await wrongKey.json()).code).not.toBe('insufficient_balance')
    const accepted = await start(secondOrg, box.id, 'second-org-write-key')
    expect(accepted.status).toBe(201)
    expect(await accepted.json()).toMatchObject({ box_id: box.id })
    expect(boxes.findOneByIdOrName).toHaveBeenCalledWith(box.id, secondOrg)
    expect((await start(secondOrg, 'first-org-box', 'second-org-write-key')).status).toBe(404)
  })

  it.each([
    ['/v1/boxes/box/start', {}],
    ['/v1/boxes/box/exec', { cmd: ['true'] }],
    ['/v1/checkpoints', { source_box_id: 'box' }],
  ] as const)('checks the balance before returning a cached success for %s', async (path, body) => {
    replay.session.mockImplementationOnce(async () => {
      billingAdmission.replace([organizationId])
      return { response: { status: 201, body: '{}' } }
    })
    const response = await request(path, 'checkpoint-write-key', body, 'POST', {
      'Idempotency-Key': randomUUID(),
    })
    expect(response.status).toBe(403)
    expect(await response.json()).toMatchObject({ code: 'insufficient_balance' })
    expect(replay.session).toHaveBeenCalledTimes(1)
    expect(boxes.findOneByIdOrName).not.toHaveBeenCalled()
    expect(checkpoints.create).not.toHaveBeenCalled()
  })

  it('refuses parallel Box creation before quota and dispatch and admits it after recovery', async () => {
    billingAdmission.replace([organizationId])
    const send = () => request('/v1/boxes', 'checkpoint-write-key', { image: 'alpine' })
    const responses = await Promise.all(Array.from({ length: 20 }, send))
    for (const response of responses) {
      expect(response.status).toBe(403)
      expect(await response.json()).toMatchObject({
        code: 'insufficient_balance',
        message: 'Insufficient balance. Top up your organization to continue.',
      })
    }
    expect(limits.resolveMaxCreatedBoxes).not.toHaveBeenCalled()
    expect(boxes.create).not.toHaveBeenCalled()
    billingAdmission.replace([])
    boxes.create.mockResolvedValueOnce(created)
    expect((await send()).status).toBe(201)
    expect(limits.resolveMaxCreatedBoxes).toHaveBeenCalledTimes(1)
    expect(boxes.create).toHaveBeenCalledTimes(1)
  })

  it.each([
    ['/v1/checkpoints', 'sdk', 'sdk'],
    ['/v1/default/checkpoints', 'dashboard', 'dashboard'],
    ['/v1/checkpoint-org/checkpoints', 'mcp', 'unattributed'],
    ['/v1/checkpoints', undefined, 'unattributed'],
  ])('records a finished checkpoint request at %s from %s', async (path, label, source) => {
    const headers = label ? { 'X-BoxLite-Source': label } : {}
    capture.mockImplementationOnce(() => new Promise(() => {}))
    const response = await request(path, 'checkpoint-write-key', { source_box_id: 'private-box' }, 'POST', headers)
    expect(response.status).toBe(201)
    expect(capture.mock.calls).toEqual([
      [
        {
          event: 'cloud.api.operation',
          distinctId: 'owner',
          timestamp: expect.any(Date),
          groups: { organization: organizationId },
          properties: {
            'api.operation': 'checkpoint.create',
            'client.source': source,
            'client.family': 'node',
            'http.status_class': '2xx',
            'http.status_code': 201,
            duration_ms: expect.any(Number),
          },
        },
        { users: ['owner'], organizations: [organizationId] },
      ],
    ])
  })

  it.each(['mcp', 'dashboard'] as const)('attributes a request delegated by %s and drops others', async (source) => {
    const nonce = new McpDelegation().issue(
      {
        role: SystemRole.USER,
        userId: 'owner',
        email: 'fixture@example.test',
        organizationId,
      },
      source,
    )
    const response = await request('/v1/checkpoints', undefined, { source_box_id: 'private-box' }, 'POST', {
      [MCP_DELEGATION_HEADER]: nonce,
    })
    expect(response.status).toBe(201)
    expect(capture.mock.calls[0][0].properties['client.source']).toBe(source)
    capture.mockClear()
    expect((await request('/v1/checkpoints', 'checkpoint-read-key', { source_box_id: 'private-box' })).status).toBe(403)
    expect((await request('/v1/checkpoints', 'checkpoint-read-key')).status).toBe(200)
    expect(capture).not.toHaveBeenCalled()
  })

  it('records a rejected restore intent without exporting its selector or validation error', async () => {
    await request('/v1/boxes', 'checkpoint-write-key', { checkpoint_id: 'private', image: 'private-image' })
    const events = capture.mock.calls.filter(([row]) => row.event === 'cloud.api.operation')
    expect(events).toHaveLength(1)
    expect(events[0][0].properties).toEqual({
      'api.operation': 'checkpoint.restore',
      'client.source': 'unattributed',
      'client.family': 'node',
      'http.status_class': '4xx',
      'http.status_code': expect.any(Number),
      duration_ms: expect.any(Number),
    })
  })

  it.each(['pageToken', 'page_token'])('passes the %s pagination cursor to checkpoint storage', async (parameter) => {
    const response = await request(`/v1/checkpoints?${parameter}=next-page`, 'checkpoint-write-key')
    expect(response.status).toBe(200)
    expect(checkpoints.list).toHaveBeenCalledWith(organizationId, 'next-page')
  })

  it('admits scoped capture on canonical, explicit-org and legacy default paths', async () => {
    for (const prefix of ['', `/${organizationId}`, '/default']) {
      const result = await request(`/v1${prefix}/checkpoints`, 'checkpoint-write-key', {
        source_box_id: 'source-id',
        name: 'base',
      })
      expect(result.status).toBe(201)
      expect(await result.json()).toEqual({
        id: record.id,
        name: 'base',
        source_box_id: 'source-id',
        state: 'creating',
        kind: 'disk',
        created_at: record.createdAt.toISOString(),
        size_bytes: 0,
      })
    }
    expect(checkpoints.create.mock.calls).toEqual(
      Array.from({ length: 3 }, () => [organizationId, 'source-id', 'base', 'disk']),
    )
  })

  it('admits explicit disk capture', async () => {
    const result = await request('/v1/checkpoints', 'checkpoint-write-key', {
      source_box_id: 'source-id',
      kind: 'disk',
    })
    expect(result.status).toBe(201)
    expect(await result.json()).toMatchObject({ id: record.id, kind: 'disk' })
    expect(checkpoints.create).toHaveBeenCalledWith(organizationId, 'source-id', undefined, 'disk')
  })

  it('preserves the invalid_state code from a checkpoint source state conflict', async () => {
    const message = 'Checkpoint source must be idle and stopped; stop the Box before creating a checkpoint'
    checkpoints.create.mockRejectedValueOnce(new ConflictException({ message, code: 'invalid_state' }))
    const result = await request('/v1/checkpoints', 'checkpoint-write-key', {
      source_box_id: 'source-id',
      kind: 'disk',
    })
    expect(result.status).toBe(409)
    expect(await result.json()).toMatchObject({ code: 'invalid_state', message })
  })

  it('preserves the checkpoint conflict message with the default conflict code', async () => {
    const message = 'Checkpoint name already exists'
    checkpoints.create.mockRejectedValueOnce(new ConflictException(message))
    const result = await request('/v1/checkpoints', 'checkpoint-write-key', {
      source_box_id: 'source-id',
      name: 'base',
    })
    expect(result.status).toBe(409)
    expect(await result.json()).toMatchObject({ message, code: 'invalid_state' })
  })

  it('passes full capture to the service and preserves its unsupported error', async () => {
    checkpoints.create.mockRejectedValueOnce(
      new BadRequestException({ message: 'Full checkpoints are not supported', code: 'unsupported' }),
    )
    const result = await request('/v1/checkpoints', 'checkpoint-write-key', {
      source_box_id: 'source-id',
      kind: 'full',
    })
    expect(result.status).toBe(400)
    expect(await result.json()).toMatchObject({ code: 'unsupported' })
    expect(checkpoints.create).toHaveBeenCalledWith(organizationId, 'source-id', undefined, 'full')
  })

  it.each([0, 42])(
    'omits a known memory size of %i bytes while creating a full checkpoint',
    async (memorySizeBytes) => {
      checkpoints.create.mockResolvedValueOnce({ ...record, kind: 'full', memorySizeBytes })
      const result = await request('/v1/checkpoints', 'checkpoint-write-key', {
        source_box_id: 'source-id',
        kind: 'full',
      })
      expect(result.status).toBe(201)
      const body = await result.json()
      expect(body).toMatchObject({ kind: 'full', state: 'creating' })
      expect(body).not.toHaveProperty('memory_size_bytes')
    },
  )

  it.each([0, 42])('returns a known memory size of %i bytes for a ready full checkpoint', async (memorySizeBytes) => {
    checkpoints.get.mockResolvedValueOnce({ ...record, kind: 'full', state: 'ready', memorySizeBytes })
    const result = await request('/v1/checkpoints/base', 'checkpoint-read-key')
    expect(result.status).toBe(200)
    expect(await result.json()).toMatchObject({ kind: 'full', state: 'ready', memory_size_bytes: memorySizeBytes })
  })

  it.each([
    ['disk', 42],
    ['full', null],
    ['full', undefined],
  ])('omits memory_size_bytes for a ready %s checkpoint with memorySizeBytes=%p', async (kind, memorySizeBytes) => {
    checkpoints.get.mockResolvedValueOnce({
      ...record,
      kind,
      state: 'ready',
      memorySizeBytes,
      archive: { sizeBytes: 100, memorySizeBytes: 42 },
    })
    const result = await request('/v1/checkpoints/base', 'checkpoint-read-key')
    expect(result.status).toBe(200)
    const body = await result.json()
    expect(body).toMatchObject({ kind, state: 'ready', size_bytes: 100 })
    expect(body).not.toHaveProperty('memory_size_bytes')
  })

  it.each([null, 'bogus', 123])('rejects invalid checkpoint kind %j before calling the service', async (kind) => {
    const result = await request('/v1/checkpoints', 'checkpoint-write-key', { source_box_id: 'source-id', kind })
    expect(result.status).toBe(400)
    expect(await result.json()).not.toHaveProperty('code', 'unsupported')
    expect(checkpoints.create).not.toHaveBeenCalled()
  })

  it('allows reads without exposing the stored environment or object URI', async () => {
    const list = await request('/v1/checkpoints', 'checkpoint-read-key')
    expect(list.status).toBe(200)
    const body = await list.json()
    expect(body.checkpoints[0]).toMatchObject({ id: record.id, source_box_id: 'source-id' })
    expect(JSON.stringify(body)).not.toMatch(/not-public|gs:\/\/private/)
    expect((await request('/v1/checkpoints/base', 'checkpoint-read-key')).status).toBe(200)
    expect(checkpoints.get).toHaveBeenCalledWith(organizationId, 'base')
  })

  it('rejects missing, unknown and expired credentials before persistence', async () => {
    for (const token of [undefined, 'unknown-key', 'checkpoint-expired-key']) {
      expect((await request('/v1/checkpoints', token, { source_box_id: 'source-id' })).status).toBe(401)
    }
    expect(checkpoints.create).not.toHaveBeenCalled()
  })

  it('requires box write permission for capture, even for an owner key', async () => {
    for (const token of ['checkpoint-read-key', 'checkpoint-proxy-key']) {
      expect((await request('/v1/checkpoints', token, { source_box_id: 'source-id' })).status).toBe(403)
    }
    expect(checkpoints.create).not.toHaveBeenCalled()
  })

  it('reuses the existing box write scope without requiring a new read scope', async () => {
    expect((await request('/v1/checkpoints', 'checkpoint-write-only-key', { source_box_id: 'source-id' })).status).toBe(
      201,
    )
  })

  it('rejects a foreign organization before any checkpoint lookup or capture', async () => {
    expect(
      (await request('/v1/other-org/checkpoints', 'checkpoint-write-key', { source_box_id: 'source-id' })).status,
    ).toBe(403)
    expect((await request('/v1/other-org/checkpoints/base', 'checkpoint-read-key')).status).toBe(403)
    expect(checkpoints.create).not.toHaveBeenCalled()
    expect(checkpoints.get).not.toHaveBeenCalled()
  })

  it('rejects unknown fields and invalid capture arguments before persistence', async () => {
    for (const body of [
      {},
      { source_box_id: '' },
      { source_box_id: 'source', cpus: 4 },
      { source_box_id: 'source', name: '../escape' },
      { source_box_id: 'source', name: 42 },
    ]) {
      const result = await request('/v1/checkpoints', 'checkpoint-write-key', body)
      expect(result.status).toBe(400)
      expect(await result.json()).toMatchObject({ code: 'invalid_argument' })
    }
    expect(checkpoints.create).not.toHaveBeenCalled()
  })

  it('creates from a checkpoint on all organization paths and waits for startup', async () => {
    for (const prefix of ['', `/${organizationId}`, '/default']) {
      const result = await request(`/v1${prefix}/boxes`, 'checkpoint-write-key', {
        checkpoint_id: 'base',
        name: 'new-target',
      })
      expect(result.status).toBe(201)
      expect(await result.json()).toMatchObject({ box_id: 'target-id', status: 'running', cpus: 4, memory_mib: 8192 })
    }
    expect(recovery.createBox.mock.calls).toEqual(
      Array.from({ length: 3 }, () => [{ id: organizationId }, 'base', 'new-target', expect.any(Function)]),
    )
    expect(limits.resolveMaxCreatedBoxes).not.toHaveBeenCalled()
    for (const [, , , resolveLimit] of recovery.createBox.mock.calls) {
      await expect(resolveLimit()).resolves.toBe(2)
    }
    expect(limits.resolveMaxCreatedBoxes.mock.calls).toEqual([[organizationId], [organizationId], [organizationId]])
    expect(waiter.waitForStarted).toHaveBeenCalledWith(
      'target-id',
      organizationId,
      30,
      expect.any(Function),
      {
        admitted: true,
        id: 'target-id',
        state: undefined,
        errorReason: undefined,
      },
      undefined,
      'create',
    )
    expect(boxes.create).not.toHaveBeenCalled()
  })

  it('lets the checkpoint path assign a name when none is given', async () => {
    const result = await request('/v1/boxes', 'checkpoint-write-key', { checkpoint_id: 'base' })
    expect(result.status).toBe(201)
    expect(recovery.createBox).toHaveBeenCalledWith({ id: organizationId }, 'base', undefined, expect.any(Function))
    await expect(recovery.createBox.mock.calls[0][3]()).resolves.toBe(2)
  })

  it('keeps ordinary creation on the image path', async () => {
    boxes.create.mockResolvedValue(created)
    const result = await request('/v1/boxes', 'checkpoint-write-key', { image: 'alpine:latest', cpus: 2 })
    expect(result.status).toBe(201)
    expect(boxes.create).toHaveBeenCalledTimes(1)
    expect(recovery.createBox).not.toHaveBeenCalled()
  })

  it.each([
    [{ image: 'other:latest' }, 'checkpoint_id and image are mutually exclusive'],
    [{ rootfs_path: '/srv/rootfs' }, 'rootfs_path is local-only; use image instead'],
    [{ cpus: 2 }, 'remove: cpus'],
    [{ env: { OVERRIDE: 'denied' } }, 'remove: env'],
    [{ advanced: { privileged: false } }, 'remove: advanced'],
    [{ detach: true }, 'remove: detach'],
    [{ cpus: 2, memory_mib: 512 }, 'remove: cpus, memory_mib'],
    [{ box_id: 'target' }, 'property box_id should not exist'],
  ])('rejects checkpoint creation combined with %j without creating anything', async (extra, message) => {
    const result = await request('/v1/boxes', 'checkpoint-write-key', { checkpoint_id: 'base', ...extra })
    expect(result.status).toBe(400)
    expect(JSON.stringify((await result.json()).message)).toContain(message)
    expect(limits.resolveMaxCreatedBoxes).not.toHaveBeenCalled()
    expect(recovery.createBox).not.toHaveBeenCalled()
    expect(boxes.create).not.toHaveBeenCalled()
  })

  it('rejects invalid checkpoint selectors and names before admission', async () => {
    for (const body of [
      { checkpoint_id: '' },
      { checkpoint_id: null },
      { checkpoint_id: 42 },
      { checkpoint_id: 'x'.repeat(129) },
      { checkpoint_id: 'base', name: '../outside' },
      { checkpoint_id: 'base', name: '' },
      { checkpoint_id: 'base', name: 'x'.repeat(129) },
      { checkpoint_id: 'base', name: null },
    ]) {
      expect((await request('/v1/boxes', 'checkpoint-write-key', body)).status).toBe(400)
    }
    expect(recovery.createBox).not.toHaveBeenCalled()
    expect(boxes.create).not.toHaveBeenCalled()
  })

  it.each([
    ['/v1/boxes', false],
    ['/v1/boxes', true],
    [`/v1/${organizationId}/boxes`, false],
    [`/v1/${organizationId}/boxes`, true],
  ] as const)('checks the calling tenant before a foreign checkpoint at %s (keyed=%s)', async (path, keyed) => {
    recovery.createBox.mockRejectedValue(new NotFoundException('Checkpoint not found'))
    const headers = keyed ? { 'Idempotency-Key': randomUUID() } : undefined
    const send = () => request(path, 'checkpoint-write-key', { checkpoint_id: 'foreign' }, 'POST', headers)
    billingAdmission.replace([organizationId])
    const refused = await send()
    expect(refused.status).toBe(403)
    expect(await refused.json()).toMatchObject({
      code: 'insufficient_balance',
      message: 'Insufficient balance. Top up your organization to continue.',
    })
    expect(recovery.createBox).not.toHaveBeenCalled()
    expect(replay.session).not.toHaveBeenCalled()
    billingAdmission.replace([])
    expect((await send()).status).toBe(404)
    expect(recovery.createBox).toHaveBeenCalledWith(
      expect.objectContaining({ id: organizationId }),
      'foreign',
      undefined,
      expect.any(Function),
    )
  })

  it.each([false, true])('checks Box and managed-volume permissions before billing (keyed=%s)', async (keyed) => {
    billingAdmission.replace([organizationId])
    const headers = keyed ? { 'Idempotency-Key': randomUUID() } : undefined
    for (const [path, token, body, status] of [
      ['/v1/boxes', undefined, { checkpoint_id: 'base' }, 401],
      ['/v1/boxes', 'checkpoint-read-key', { checkpoint_id: 'base' }, 403],
      ['/v1/other-org/boxes', 'checkpoint-write-key', { checkpoint_id: 'base' }, 403],
      [
        '/v1/boxes',
        'checkpoint-write-key',
        { image: 'alpine', volumes: [{ managed_volume: 'vol', guest_path: '/data' }] },
        403,
      ],
    ] as const) {
      const response = await request(path, token, body, 'POST', headers)
      expect(response.status).toBe(status)
      expect((await response.json()).code).not.toBe('insufficient_balance')
    }
    expect(recovery.createBox).not.toHaveBeenCalled()
    expect(boxes.create).not.toHaveBeenCalled()
    expect(replay.session).not.toHaveBeenCalled()
  })

  it('enforces credentials, Box write scope and tenant isolation before checkpoint admission', async () => {
    for (const [token, status] of [
      [undefined, 401],
      ['unknown-key', 401],
      ['checkpoint-expired-key', 401],
      ['checkpoint-read-key', 403],
      ['checkpoint-proxy-key', 403],
    ] as const) {
      expect((await request('/v1/boxes', token, { checkpoint_id: 'base' })).status).toBe(status)
    }
    expect((await request('/v1/other-org/boxes', 'checkpoint-write-key', { checkpoint_id: 'base' })).status).toBe(403)
    expect(limits.resolveMaxCreatedBoxes).not.toHaveBeenCalled()
    expect(recovery.createBox).not.toHaveBeenCalled()
  })

  it('no longer routes the import and recovery paths', async () => {
    for (const prefix of ['', `/${organizationId}`]) {
      const result = await request(`/v1${prefix}/boxes/import`, 'checkpoint-write-key', { checkpoint_id: 'base' })
      expect(result.status).toBe(404)
    }
    expect((await request('/v1/boxes/target/recover', 'checkpoint-write-key', { checkpoint_id: 'base' })).status).toBe(
      404,
    )
    expect(recovery.createBox).not.toHaveBeenCalled()
    expect(boxes.create).not.toHaveBeenCalled()
  })

  it.each([
    new RequestTimeoutException({ message: 'Still importing', code: 'import_pending' }),
    new BadRequestException({ message: 'Archive import failed', code: 'checkpoint_import_failed' }),
  ])('preserves a newly admitted Box identity on wait failure: %s', async (error) => {
    waiter.waitForStarted.mockRejectedValue(error)
    const result = await request('/v1/boxes', 'checkpoint-write-key', { checkpoint_id: 'base' })
    expect(result.status).toBe(error.getStatus())
    expect(await result.json()).toMatchObject({ ...(error.getResponse() as object), boxId: 'target-id' })
    expect(recovery.createBox).toHaveBeenCalledTimes(1)
  })

  it('does not attach an identity when admission itself fails', async () => {
    recovery.createBox.mockRejectedValue(new BadRequestException('Checkpoint is not ready'))
    const result = await request('/v1/boxes', 'checkpoint-write-key', { checkpoint_id: 'base' })
    expect(result.status).toBe(400)
    expect(await result.json()).not.toHaveProperty('boxId')
    expect(limits.resolveMaxCreatedBoxes).not.toHaveBeenCalled()
    expect(waiter.waitForStarted).not.toHaveBeenCalled()
  })

  it('surfaces the checkpoint capability gate from admission', async () => {
    recovery.createBox.mockRejectedValue(new ServiceUnavailableException('Checkpoints are not enabled'))
    const result = await request('/v1/boxes', 'checkpoint-write-key', { checkpoint_id: 'base' })
    expect(result.status).toBe(503)
    expect(boxes.create).not.toHaveBeenCalled()
  })

  it('requires Box write scope for deletion and validates force without bypassing tenant guards', async () => {
    expect((await request('/v1/checkpoints/base', 'checkpoint-write-key', undefined, 'DELETE')).status).toBe(204)
    expect(checkpoints.remove).toHaveBeenLastCalledWith(organizationId, 'base', false)
    expect((await request('/v1/checkpoints/base?force=true', 'checkpoint-write-key', undefined, 'DELETE')).status).toBe(
      204,
    )
    expect(checkpoints.remove).toHaveBeenLastCalledWith(organizationId, 'base', true)
    checkpoints.remove.mockClear()
    expect((await request('/v1/checkpoints/base?force=yes', 'checkpoint-write-key', undefined, 'DELETE')).status).toBe(
      400,
    )
    expect((await request('/v1/checkpoints/base', 'checkpoint-read-key', undefined, 'DELETE')).status).toBe(403)
    expect((await request('/v1/other-org/checkpoints/base', 'checkpoint-write-key', undefined, 'DELETE')).status).toBe(
      403,
    )
    expect(checkpoints.remove).not.toHaveBeenCalled()
  })
})
