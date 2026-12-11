/// <reference lib="es2024.promise" />
/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { billingAdmission } from '../box/services/billing-admission'
import { createProxyMiddleware } from 'http-proxy-middleware'
import type { IncomingMessage } from 'http'
import { EventEmitter, once } from 'node:events'
import { createServer, request } from 'node:http'
import { connect, createServer as createTcpServer, type AddressInfo, type Socket } from 'node:net'
import { context, SpanStatusCode, trace } from '@opentelemetry/api'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import { BasicTracerProvider, InMemorySpanExporter, SimpleSpanProcessor } from '@opentelemetry/sdk-trace-base'
import { BoxliteWsProxyService } from './boxlite-ws-proxy.service'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { AttachTicketService } from '../box/services/attach-ticket.service'
import { ApiKeyStrategy } from '../auth/api-key.strategy'
import {
  apiKeyValidationCacheKey,
  generateApiKeyHash,
  SET_API_KEY_VALIDATION_IF_ORGANIZATION_ACTIVE,
} from '../common/utils/api-key'
import {
  organizationAccessLocalCache,
  organizationMembershipCacheKey,
} from '../organization/services/organization-access-cache.service'
import { BoxReadinessError } from '../box/errors/box-readiness.error'
import { AttachAuditSession } from './attach-audit-session'
import { NotFoundException } from '@nestjs/common'
import { OrganizationService } from '../organization/services/organization.service'

const jwtTenant = '34924b60-2fd2-4ae2-ac1d-c934a5d55cc6'

jest.mock('http-proxy-middleware', () => ({
  createProxyMiddleware: jest.fn(() => ({
    upgrade: jest.fn(),
  })),
}))
jest.mock('uuid', () => ({
  v4: jest.fn(() => 'mock-uuid'),
  validate: jest.fn(() => true),
}))

function fakeRedis() {
  const values = new Map<string, string>()
  const generations = new Map<string, number>()
  return {
    values,
    set: async (key: string, value: string) => (values.set(key, value), 'OK'),
    setex: async (key: string, _seconds: number, value: string) => (values.set(key, value), 'OK'),
    get: async (key: string) => generations.get(key)?.toString() ?? values.get(key) ?? null,
    getdel: async (key: string) => {
      const value = values.get(key) ?? null
      values.delete(key)
      return value
    },
    eval: async (script: string, _keyCount: number, firstKey: string, secondKey: string, ...args: string[]) => {
      if (script === SET_API_KEY_VALIDATION_IF_ORGANIZATION_ACTIVE) {
        // KEYS: [validation, orgBlocked, revoked, userChanged?, legacy?];
        // ARGV: [payload, ttl, legacyPayload?].
        const [revokedKey, userChangedKey, legacyKey, value, , legacyValue] = args
        if (values.has(secondKey) || values.has(revokedKey)) return 0
        if (userChangedKey && values.has(userChangedKey)) return 2
        values.set(firstKey, value)
        if (legacyKey && legacyValue !== undefined) values.set(legacyKey, legacyValue)
        return 1
      }
      if (args.length === 0) {
        generations.set(firstKey, (generations.get(firstKey) ?? 0) + 1)
        values.delete(secondKey)
        return 1
      }
      const [expectedGeneration, value] = args
      if ((generations.get(firstKey) ?? 0).toString() !== expectedGeneration) return 0
      values.set(secondKey, value)
      return 1
    },
  }
}

/** The socket surface `upgrade()` uses; `destroy()` marks it gone as Node does. */
function fakeSocket() {
  const socket = new EventEmitter() as EventEmitter & {
    destroyed: boolean
    write: jest.Mock
    end: jest.Mock
    destroy: jest.Mock
  }
  socket.destroyed = false
  socket.write = jest.fn()
  socket.end = jest.fn((_body, done) => done())
  socket.destroy = jest.fn(() => {
    socket.destroyed = true
    socket.emit('close')
  })
  return socket
}

function expectRefusal(socket: { end: jest.Mock; write: jest.Mock }, status: number, code: string): void {
  const wire = String(socket.end.mock.calls[0]?.[0] ?? socket.write.mock.calls[0]?.[0] ?? '')
  const [headers, body] = wire.split('\r\n\r\n')
  expect(headers.startsWith(`HTTP/1.1 ${status} `)).toBe(true)
  expect(headers).toContain('Content-Type: application/json')
  expect(headers).toContain(`X-BoxLite-Error-Code: ${code}`)
  expect(JSON.parse(body)).toMatchObject({ message: expect.any(String), code })
}

// The proxy's spans go through the global OTel API, so a spec-local provider
// captures them for the early-return assertions below.
const spanExporter = new InMemorySpanExporter()

describe('BoxliteWsProxyService', () => {
  beforeEach(() => {
    organizationAccessLocalCache.clear()
  })

  beforeAll(() => {
    trace.setGlobalTracerProvider(new BasicTracerProvider({ spanProcessors: [new SimpleSpanProcessor(spanExporter)] }))
    context.setGlobalContextManager(new AsyncLocalStorageContextManager())
  })

  beforeEach(() => {
    jest.clearAllMocks()
    spanExporter.reset()
  })

  function authRequest(token: string, url = '/api/v1/org-1/boxes/public-box/executions/exec-1/attach') {
    return {
      method: 'GET',
      url,
      headers: {
        upgrade: 'websocket',
        connection: 'Upgrade',
        authorization: `Bearer ${token}`,
      },
    } as IncomingMessage
  }

  function buildAuthHarness() {
    const apiKeyService = {
      getApiKeyByValue: jest.fn().mockRejectedValue(new NotFoundException('api key not found')),
      getApiKeyByHash: jest.fn().mockRejectedValue(new NotFoundException('api key not found')),
      updateLastUsedAt: jest.fn().mockResolvedValue(undefined),
    }
    const organizationUserService = {
      findOne: jest.fn(),
    }
    const organizationService = {
      findOne: jest.fn().mockImplementation(async (id) => ({ id, suspended: false })),
      assertOrganizationIsNotSuspended: OrganizationService.prototype.assertOrganizationIsNotSuspended,
    }
    const boxService = {
      findOneByIdOrName: jest.fn().mockResolvedValue({ id: 'box-uuid', runnerId: 'runner-1' }),
      updateLastActivityAt: jest.fn().mockResolvedValue(undefined),
    }
    const runnerService = {
      findOne: jest.fn().mockResolvedValue({ apiUrl: 'http://runner.local', apiKey: 'runner-key' }),
    }
    const autoResume = { ensureReady: jest.fn().mockResolvedValue(undefined) }
    const userService = {
      findOne: jest.fn().mockResolvedValue({ id: 'user-1', role: 'user', email: 'dev@acme.test' }),
    }
    const jwtStrategy = {
      verifyToken: jest.fn(),
    }
    const redis = fakeRedis()
    const attachTickets = new AttachTicketService(redis as never)
    const audit = {
      createLog: jest.fn().mockResolvedValue({ id: 'audit-1' }),
      updateLog: jest.fn().mockResolvedValue({}),
    }
    const apiKeyStrategy = new ApiKeyStrategy(
      redis as never,
      apiKeyService as never,
      userService as never,
      { get: jest.fn().mockReturnValue(undefined) } as never,
      { findByApiKey: jest.fn() } as never,
      { findOneByProxyApiKey: jest.fn() } as never,
    )
    const service = new BoxliteWsProxyService(
      apiKeyStrategy,
      organizationUserService as never,
      organizationService as never,
      boxService as never,
      runnerService as never,
      autoResume as never,
      jwtStrategy as never,
      attachTickets,
      audit as never,
      { http: {}, https: {} } as never,
    )
    Object.assign(service, { apiKeyStrategy, redis })

    return {
      service: service as unknown as {
        authenticate: (req: IncomingMessage, urlTenant?: string) => Promise<{ organization: { id: string } } | null>
      },
      redis,
      apiKeyStrategy,
      apiKeyService,
      organizationUserService,
      organizationService,
      boxService,
      runnerService,
      autoResume,
      userService,
      jwtStrategy,
      attachTickets,
      audit,
    }
  }

  it('rewrites public box ids to internal box ids before proxying attach upgrades to the runner', () => {
    new BoxliteWsProxyService(
      {} as never,
      {} as never,
      {} as never,
      {} as never,
      {} as never,
      {} as never,
      {} as never,
      {} as never,
      {} as never,
      { http: {}, https: {} } as never,
    )

    const proxyOptions = jest.mocked(createProxyMiddleware).mock.calls[0][0]
    const pathRewrite = proxyOptions.pathRewrite as (path: string, req: unknown) => string
    const req = { __boxliteRunnerBoxId: 'box-uuid' }

    expect(pathRewrite('/api/v1/boxes/public-box/executions/exec-1/attach', req)).toBe(
      '/v1/boxes/box-uuid/executions/exec-1/attach',
    )
    expect(pathRewrite('/api/v1/default/boxes/public-box/executions/exec-1/attach?x=1', req)).toBe(
      '/v1/boxes/box-uuid/executions/exec-1/attach?x=1',
    )
  })

  it.each(['', 'not-a-uuid', '9521e865-87b5-4ad9-8ed7-818ee4f182d4'])(
    'rejects any replay key %p before authentication, tickets, or guest effects',
    async (key) => {
      const harness = buildAuthHarness()
      const req = authRequest('blk_live_test')
      req.headers['idempotency-key'] = key
      const socket = fakeSocket()
      const proxyHandler = jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value
      const consume = jest.spyOn(harness.attachTickets, 'consume')

      await (harness.service as unknown as BoxliteWsProxyService).upgrade(req, socket as never, Buffer.alloc(0))

      expectRefusal(socket, 400, 'invalid_argument')
      expect(socket.destroy).toHaveBeenCalled()
      expect(harness.apiKeyService.getApiKeyByValue).not.toHaveBeenCalled()
      expect(consume).not.toHaveBeenCalled()
      expect(harness.boxService.findOneByIdOrName).not.toHaveBeenCalled()
      expect(harness.autoResume.ensureReady).not.toHaveBeenCalled()
      expect(harness.audit.createLog).not.toHaveBeenCalled()
      expect(proxyHandler.upgrade).not.toHaveBeenCalled()
    },
  )

  it('rejects an authenticated attach before upgrade, reports only the path and closes the handshake', async () => {
    const h = buildAuthHarness()
    h.apiKeyService.getApiKeyByValue.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'user-1',
      expiresAt: null,
      permissions: [OrganizationResourcePermission.WRITE_BOXES],
    })
    h.organizationUserService.findOne.mockResolvedValue({ organizationId: 'org-1', userId: 'user-1' })
    h.boxService.findOneByIdOrName.mockResolvedValue(null)
    const socket = fakeSocket()
    billingAdmission.replace(['org-1'])
    try {
      const path = '/api/v1/org-1/boxes/public-box/executions/exec-1/attach'
      await (h.service as unknown as BoxliteWsProxyService).upgrade(
        authRequest('blk_live_test', path + '?query=private'),
        socket as never,
        Buffer.alloc(0),
      )
      expect(h.boxService.findOneByIdOrName).not.toHaveBeenCalled()
      const [headers, body] = socket.end.mock.calls[0][0].toString().split('\r\n\r\n')
      expect(headers).toContain('403 Forbidden')
      expect(headers).toContain('X-BoxLite-Error-Code: insufficient_balance')
      expect(JSON.parse(body)).toMatchObject({
        code: 'insufficient_balance',
        message: 'Insufficient balance. Top up your organization to continue.',
        path,
      })
      expect(h.boxService.updateLastActivityAt).not.toHaveBeenCalled()
      expect(h.autoResume.ensureReady).not.toHaveBeenCalled()
    } finally {
      billingAdmission.replace([])
    }
  })

  it.each(['pending', 'rejected'])('refuses a %s Box before WebSocket runner effects', async (creationAdmission) => {
    const harness = buildAuthHarness()
    harness.apiKeyService.getApiKeyByValue.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'user-1',
      expiresAt: null,
      permissions: [OrganizationResourcePermission.WRITE_BOXES],
    })
    harness.organizationUserService.findOne.mockResolvedValue({ organizationId: 'org-1', userId: 'user-1' })
    harness.boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-uuid',
      runnerId: 'runner-1',
      autoResume: true,
      creationAdmission,
    })
    const socket = fakeSocket()
    const proxyHandler = jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value

    await (harness.service as unknown as BoxliteWsProxyService).upgrade(
      authRequest('blk_live_test'),
      socket as never,
      Buffer.alloc(0),
    )

    expectRefusal(socket, 409, 'invalid_state')
    expect(harness.autoResume.ensureReady).not.toHaveBeenCalled()
    expect(harness.audit.createLog).not.toHaveBeenCalled()
    expect(proxyHandler.upgrade).not.toHaveBeenCalled()
    // The refusal ends its spans with the actual cause, ahead of the socket
    // close handler's generic "closed during handshake" fallback.
    const finished = spanExporter.getFinishedSpans()
    expect(finished.map((span) => span.name)).toEqual(expect.arrayContaining(['box.exec.ws_lookup', 'box.exec.ws']))
    const lookup = finished.find((span) => span.name === 'box.exec.ws_lookup')
    expect(lookup?.status.code).toBe(SpanStatusCode.ERROR)
    expect(lookup?.status.message).toBe('box not commercially admitted')
    const root = finished.find((span) => span.name === 'box.exec.ws')
    expect(root?.status.code).toBe(SpanStatusCode.ERROR)
    expect(root?.status.message).toBe('box not commercially admitted')
  })

  it('does not upgrade the websocket when strict AutoResume fails', async () => {
    const harness = buildAuthHarness()
    const { service, apiKeyService, organizationUserService, autoResume } = harness
    apiKeyService.getApiKeyByValue.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'user-1',
      expiresAt: null,
      permissions: [OrganizationResourcePermission.WRITE_BOXES],
    })
    organizationUserService.findOne.mockResolvedValue({ organizationId: 'org-1', userId: 'user-1' })
    harness.boxService.findOneByIdOrName.mockResolvedValue({
      id: 'box-uuid',
      runnerId: 'runner-1',
      autoResume: true,
    })
    autoResume.ensureReady.mockRejectedValue(new Error('start failed'))
    const socket = fakeSocket()
    const proxyHandler = jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value

    await (service as unknown as BoxliteWsProxyService).upgrade(
      authRequest('blk_live_test'),
      socket as never,
      Buffer.alloc(0),
    )

    expect(autoResume.ensureReady).toHaveBeenCalledWith(
      expect.objectContaining({ id: 'box-uuid' }),
      expect.objectContaining({ id: 'org-1' }),
      undefined,
      {
        requestedAt: expect.any(Date),
        monotonicStart: expect.any(Number),
      },
    )
    expect(proxyHandler.upgrade).not.toHaveBeenCalled()
    expect(socket.destroy).toHaveBeenCalled()
  })

  it.each([
    ['missing Box', null, 404, 'not_found'],
    [
      '[R097] unassigned Runner',
      { id: 'box-uuid', organizationId: 'org-1', runnerId: null },
      503,
      'upstream_unavailable',
    ],
  ] as const)('refuses %s before recording attach activity', async (_reason, box, status, code) => {
    const h = buildAuthHarness()
    h.apiKeyService.getApiKeyByValue.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'user-1',
      expiresAt: null,
      permissions: [OrganizationResourcePermission.WRITE_BOXES],
    })
    h.organizationUserService.findOne.mockResolvedValue({ organizationId: 'org-1', userId: 'user-1' })
    h.boxService.findOneByIdOrName.mockResolvedValue(box)
    const socket = fakeSocket()
    await (h.service as unknown as BoxliteWsProxyService).upgrade(
      authRequest('blk_live_test'),
      socket as never,
      Buffer.alloc(0),
    )
    expectRefusal(socket, status, code)
    expect(socket.destroy).toHaveBeenCalled()
    expect(h.boxService.updateLastActivityAt).not.toHaveBeenCalled()
    expect(h.runnerService.findOne).not.toHaveBeenCalled()
  })

  it('authenticates API key bearer tokens for websocket attach', async () => {
    const { service, apiKeyService, organizationUserService, jwtStrategy } = buildAuthHarness()
    apiKeyService.getApiKeyByValue.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'user-1',
      expiresAt: null,
      permissions: [OrganizationResourcePermission.WRITE_BOXES],
    })
    organizationUserService.findOne.mockResolvedValue({ organizationId: 'org-1', userId: 'user-1' })

    await expect(service.authenticate(authRequest('blk_live_test'))).resolves.toEqual({
      organization: { id: 'org-1', suspended: false },
      user: { id: 'user-1', role: 'user', email: 'dev@acme.test' },
    })
    expect(organizationUserService.findOne).toHaveBeenCalledWith('org-1', 'user-1')
    expect(jwtStrategy.verifyToken).not.toHaveBeenCalled()
  })

  it('uses the HTTP API key, user, organization and membership caches without PostgreSQL reads', async () => {
    const { service, redis, apiKeyService, userService, organizationService, organizationUserService } =
      buildAuthHarness()
    redis.values.set(
      apiKeyValidationCacheKey(generateApiKeyHash('cached-key')),
      JSON.stringify({
        organizationId: 'org-1',
        userId: 'user-1',
        expiresAt: null,
        permissions: [OrganizationResourcePermission.WRITE_BOXES],
      }),
    )
    redis.values.set(
      'api-key:user:user-1',
      JSON.stringify({ userId: 'user-1', role: 'user', email: 'cached@acme.test' }),
    )
    redis.values.set('organization:org-1', JSON.stringify({ id: 'org-1', suspended: false }))
    redis.values.set(
      organizationMembershipCacheKey('org-1', 'user-1'),
      JSON.stringify({ organizationId: 'org-1', userId: 'user-1', role: 'owner' }),
    )

    await expect(service.authenticate(authRequest('cached-key'))).resolves.toMatchObject({
      organization: { id: 'org-1' },
      user: { id: 'user-1', email: 'cached@acme.test' },
    })

    expect(apiKeyService.getApiKeyByValue).not.toHaveBeenCalled()
    expect(apiKeyService.updateLastUsedAt).not.toHaveBeenCalled()
    expect(userService.findOne).not.toHaveBeenCalled()
    expect(organizationService.findOne).not.toHaveBeenCalled()
    expect(organizationUserService.findOne).not.toHaveBeenCalled()
  })

  it('backfills the shared caches on a miss without updating lastUsedAt or trying machine credentials', async () => {
    const { service, redis, apiKeyService, organizationUserService } = buildAuthHarness()
    apiKeyService.getApiKeyByValue.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'user-1',
      expiresAt: null,
      permissions: [OrganizationResourcePermission.WRITE_BOXES],
    })
    organizationUserService.findOne.mockResolvedValue({ organizationId: 'org-1', userId: 'user-1', role: 'owner' })

    await expect(service.authenticate(authRequest('new-key'))).resolves.toMatchObject({
      organization: { id: 'org-1' },
      user: { id: 'user-1' },
    })
    await expect(service.authenticate(authRequest('new-key'))).resolves.toMatchObject({
      organization: { id: 'org-1' },
    })

    expect(apiKeyService.getApiKeyByValue).toHaveBeenCalledTimes(1)
    expect(apiKeyService.updateLastUsedAt).not.toHaveBeenCalled()
    expect(organizationUserService.findOne).toHaveBeenCalledTimes(1)
    expect(redis.values.has(apiKeyValidationCacheKey(generateApiKeyHash('new-key')))).toBe(true)
    expect(redis.values.has('organization:org-1')).toBe(true)
    expect(redis.values.has(organizationMembershipCacheKey('org-1', 'user-1'))).toBe(true)
  })

  it('authenticates JWT bearer tokens for websocket attach without an API key lookup', async () => {
    const { service, organizationUserService, jwtStrategy, apiKeyService, redis } = buildAuthHarness()
    const redisGet = jest.spyOn(redis, 'get')
    const jwt = 'eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyXzEifQ.signature'
    jwtStrategy.verifyToken.mockResolvedValue({ sub: 'user-1', email: 'dev@acme.test' })
    organizationUserService.findOne.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'user-1',
      role: 'member',
      assignedRoles: [{ permissions: [OrganizationResourcePermission.WRITE_BOXES] }],
    })

    await expect(service.authenticate(authRequest(jwt), jwtTenant)).resolves.toEqual({
      organization: { id: jwtTenant, suspended: false },
      user: { id: 'user-1', role: 'user', email: 'dev@acme.test' },
    })
    expect(jwtStrategy.verifyToken).toHaveBeenCalledWith(jwt)
    expect(organizationUserService.findOne).toHaveBeenCalledWith(jwtTenant, 'user-1')
    // A JWT is never an API key: no Redis read and no PostgreSQL miss before the JWT path.
    expect(redisGet).not.toHaveBeenCalledWith(expect.stringMatching(/^api-key:validation:/))
    expect(apiKeyService.getApiKeyByValue).not.toHaveBeenCalled()
  })

  it('rejects invalid JWT bearer tokens for websocket attach', async () => {
    const { service, organizationUserService, jwtStrategy } = buildAuthHarness()
    const jwt = 'eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyXzEifQ.signature'
    jwtStrategy.verifyToken.mockRejectedValue(
      Object.assign(new Error('bad jwt'), { code: 'ERR_JWS_SIGNATURE_VERIFICATION_FAILED' }),
    )

    await expect(service.authenticate(authRequest(jwt), jwtTenant)).resolves.toBeNull()
    expect(organizationUserService.findOne).not.toHaveBeenCalled()
  })

  it('rejects JWT attach when organization membership has been removed', async () => {
    const { service, organizationUserService, jwtStrategy } = buildAuthHarness()
    const jwt = 'eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyXzEifQ.signature'
    jwtStrategy.verifyToken.mockResolvedValue({ sub: 'user-1', email: 'dev@acme.test' })
    organizationUserService.findOne.mockResolvedValue(null)

    await expect(service.authenticate(authRequest(jwt), jwtTenant)).resolves.toMatchObject({
      status: 403,
      error: { code: 'permission_denied' },
    })
    expect(organizationUserService.findOne).toHaveBeenCalledWith(jwtTenant, 'user-1')
  })

  // GHSA-2qqv-7cwv-mj8h / POL-845: WS upgrades never pass through the Nest
  // resource guard, so authenticate applies the write:boxes gate itself. Attach
  // streams to an execution's stdin, so a permissionless key is refused even
  // though its user is a member.
  it('rejects an API key without write:boxes for websocket attach', async () => {
    const { service, apiKeyService, organizationUserService } = buildAuthHarness()
    apiKeyService.getApiKeyByValue.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'user-1',
      expiresAt: null,
      permissions: [],
    })
    organizationUserService.findOne.mockResolvedValue({ organizationId: 'org-1', userId: 'user-1' })

    await expect(service.authenticate(authRequest('blk_live_test'))).resolves.toMatchObject({ status: 403 })
  })

  it('allows a system admin to attach without write:boxes or org membership', async () => {
    const { service, apiKeyService, organizationUserService, userService } = buildAuthHarness()
    apiKeyService.getApiKeyByValue.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'user-1',
      expiresAt: null,
      permissions: [],
    })
    organizationUserService.findOne.mockResolvedValue(null)
    userService.findOne.mockResolvedValue({ id: 'user-1', role: 'admin', email: 'admin@acme.test' })

    await expect(service.authenticate(authRequest('blk_live_test'))).resolves.toEqual({
      organization: { id: 'org-1', suspended: false },
      user: { id: 'user-1', role: 'admin', email: 'admin@acme.test' },
    })
    // Admin is not org-scoped — mirrors OrganizationAccessGuard, which skips membership.
    expect(organizationUserService.findOne).not.toHaveBeenCalled()
  })

  function seedCachedAdministrator(redis: ReturnType<typeof fakeRedis>) {
    redis.values.set(
      apiKeyValidationCacheKey(generateApiKeyHash('cached-admin')),
      JSON.stringify({ organizationId: 'org-1', userId: 'user-1', expiresAt: null, permissions: [] }),
    )
    redis.values.set(
      'api-key:user:user-1',
      JSON.stringify({ userId: 'user-1', role: 'admin', email: 'admin@acme.test' }),
    )
    redis.values.set('organization:org-1', JSON.stringify({ id: 'org-1', suspended: false }))
  }

  it('refuses a cached administrator that PostgreSQL no longer lists as one', async () => {
    const { service, redis, userService, organizationUserService } = buildAuthHarness()
    seedCachedAdministrator(redis)
    userService.findOne.mockResolvedValue({ id: 'user-1', role: 'user', email: 'demoted@acme.test' })
    organizationUserService.findOne.mockResolvedValue(null)

    await expect(service.authenticate(authRequest('cached-admin'))).resolves.toMatchObject({ status: 403 })
    expect(userService.findOne).toHaveBeenCalledWith('user-1')
  })

  it('refuses a cached administrator whose user row is gone', async () => {
    const { service, redis, userService } = buildAuthHarness()
    seedCachedAdministrator(redis)
    userService.findOne.mockResolvedValue(null)

    await expect(service.authenticate(authRequest('cached-admin'))).resolves.toBeNull()
  })

  it('continues a demoted administrator as an ordinary member with the live role', async () => {
    const { service, redis, userService, organizationUserService, jwtStrategy } = buildAuthHarness()
    seedCachedAdministrator(redis)
    const jwt = 'eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyXzEifQ.signature'
    jwtStrategy.verifyToken.mockResolvedValue({ sub: 'user_1', email: 'admin@acme.test' })
    // JWTs carry no role; the cached user does, and it still says administrator.
    redis.values.set(
      'api-key:user:user_1',
      JSON.stringify({ userId: 'user_1', role: 'admin', email: 'admin@acme.test' }),
    )
    userService.findOne.mockResolvedValue({ id: 'user_1', role: 'user', email: 'demoted@acme.test' })
    organizationUserService.findOne.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'user_1',
      role: 'owner',
      assignedRoles: [],
    })

    await expect(service.authenticate(authRequest(jwt), jwtTenant)).resolves.toMatchObject({
      user: { id: 'user_1', role: 'user', email: 'demoted@acme.test' },
    })
    expect(organizationUserService.findOne).toHaveBeenCalledWith(jwtTenant, 'user_1')
  })

  it('rejects a JWT member whose roles lack write:boxes for websocket attach', async () => {
    const { service, organizationUserService, jwtStrategy } = buildAuthHarness()
    const jwt = 'eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyXzEifQ.signature'
    jwtStrategy.verifyToken.mockResolvedValue({ sub: 'user-1', email: 'dev@acme.test' })
    organizationUserService.findOne.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'user-1',
      role: 'member',
      assignedRoles: [],
    })

    await expect(service.authenticate(authRequest(jwt), jwtTenant)).resolves.toMatchObject({
      status: 403,
      error: { code: 'permission_denied' },
    })
  })

  it('allows an org owner over JWT without an explicit box permission', async () => {
    const { service, organizationUserService, jwtStrategy } = buildAuthHarness()
    const jwt = 'eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyXzEifQ.signature'
    jwtStrategy.verifyToken.mockResolvedValue({ sub: 'user-1', email: 'dev@acme.test' })
    organizationUserService.findOne.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'user-1',
      role: 'owner',
      assignedRoles: [],
    })

    await expect(service.authenticate(authRequest(jwt), jwtTenant)).resolves.toEqual({
      organization: { id: jwtTenant, suspended: false },
      user: { id: 'user-1', role: 'user', email: 'dev@acme.test' },
    })
  })

  // The system role decides the admin exemption, so a credential whose user can
  // no longer be resolved is refused before any membership or permission check.
  it('rejects an API key whose user no longer exists', async () => {
    const { service, apiKeyService, organizationUserService, userService } = buildAuthHarness()
    apiKeyService.getApiKeyByValue.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'user-1',
      expiresAt: null,
      permissions: [OrganizationResourcePermission.WRITE_BOXES],
    })
    userService.findOne.mockResolvedValue(null)

    await expect(service.authenticate(authRequest('blk_live_test'))).resolves.toBeNull()
    expect(organizationUserService.findOne).not.toHaveBeenCalled()
  })

  it('rejects a JWT whose user no longer exists', async () => {
    const { service, organizationUserService, jwtStrategy, userService } = buildAuthHarness()
    jwtStrategy.verifyToken.mockResolvedValue({ sub: 'user-1', email: 'dev@acme.test' })
    userService.findOne.mockResolvedValue(null)

    await expect(
      service.authenticate(authRequest('eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyXzEifQ.signature'), jwtTenant),
    ).resolves.toBeNull()
    expect(organizationUserService.findOne).not.toHaveBeenCalled()
  })

  describe('the client socket', () => {
    const proxyHandlerOf = () => jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value

    const admitWriteKey = (harness: ReturnType<typeof buildAuthHarness>) => {
      harness.apiKeyService.getApiKeyByValue.mockResolvedValue({
        organizationId: 'org-1',
        userId: 'user-1',
        expiresAt: null,
        permissions: [OrganizationResourcePermission.WRITE_BOXES],
      })
      harness.organizationUserService.findOne.mockResolvedValue({ organizationId: 'org-1', userId: 'user-1' })
    }

    /** A Box whose resume stays pending until `resolve()`; `ensureReady` is its 30 s budget. */
    const resumingBox = (harness: ReturnType<typeof buildAuthHarness>) => {
      harness.boxService.findOneByIdOrName.mockResolvedValue({
        id: 'box-uuid',
        runnerId: 'runner-1',
        autoResume: true,
      })
      const resume = Promise.withResolvers<void>()
      harness.autoResume.ensureReady.mockImplementation(() => resume.promise)
      return resume
    }

    async function expectUpgradeRefusal(
      h: ReturnType<typeof buildAuthHarness>,
      status: number,
      code: string,
      req = authRequest('valid'),
    ) {
      const socket = fakeSocket()
      await (h.service as unknown as BoxliteWsProxyService).upgrade(req, socket as never, Buffer.alloc(0))
      expectRefusal(socket, status, code)
    }

    it.each([
      ['engine_unavailable', 503],
      ['internal', 500],
    ] as const)('[R086] forwards the failed Box cause %s', async (code, status) => {
      const h = buildAuthHarness()
      admitWriteKey(h)
      resumingBox(h)
      h.autoResume.ensureReady.mockRejectedValue(new BoxReadinessError({ failureCode: code }, 'box-uuid'))
      await expectUpgradeRefusal(h, status, code)
      expect(proxyHandlerOf().upgrade).not.toHaveBeenCalled()
    })
    it.each([true, false])('[R086] forwards the failed Box recoverable flag %s on the wire', async (recoverable) => {
      const h = buildAuthHarness()
      admitWriteKey(h)
      resumingBox(h)
      h.autoResume.ensureReady.mockRejectedValue(
        new BoxReadinessError({ failureCode: 'resource_exhausted', recoverable }, 'box-uuid'),
      )
      const socket = fakeSocket()
      await (h.service as unknown as BoxliteWsProxyService).upgrade(
        authRequest('valid'),
        socket as never,
        Buffer.alloc(0),
      )

      expectRefusal(socket, 429, 'resource_exhausted')
      const wire = String(socket.end.mock.calls[0][0])
      expect(JSON.parse(wire.split('\r\n\r\n')[1])).toMatchObject({ recoverable, boxId: 'box-uuid' })
    })

    it('[R087] refuses suspended organizations before looking up the Box', async () => {
      const h = buildAuthHarness()
      admitWriteKey(h)
      h.organizationService.findOne.mockResolvedValue({ id: 'org-1', suspended: true })
      await expectUpgradeRefusal(h, 403, 'permission_denied')
      expect(h.boxService.findOneByIdOrName).not.toHaveBeenCalled()
    })

    it('[R092] answers internal when the proxy fails before forwarding', async () => {
      const h = buildAuthHarness()
      admitWriteKey(h)
      proxyHandlerOf().upgrade.mockImplementationOnce(() => {
        throw new Error('corrupt proxy')
      })
      await expectUpgradeRefusal(h, 500, 'internal')
    })

    it('[R098] answers internal for a missing Runner record', async () => {
      const h = buildAuthHarness()
      admitWriteKey(h)
      h.runnerService.findOne.mockResolvedValue(null)
      await expectUpgradeRefusal(h, 500, 'internal')
    })

    it('[R112] identifies a database failure during the live administrator check', async () => {
      const h = buildAuthHarness()
      seedCachedAdministrator(h.redis)
      h.userService.findOne.mockRejectedValue(Object.assign(new Error('database unavailable'), { code: '57P01' }))
      await expectUpgradeRefusal(h, 503, 'database_error', authRequest('cached-admin'))
    })

    it('[R113] answers internal when audit session creation fails', async () => {
      const h = buildAuthHarness()
      admitWriteKey(h)
      const audit = jest.spyOn(AttachAuditSession, 'start').mockImplementationOnce(() => {
        throw new Error('audit')
      })
      try {
        await expectUpgradeRefusal(h, 500, 'internal')
      } finally {
        audit.mockRestore()
      }
    })

    it.each([
      ['malformed path', { url: '/api/v1/boxes/box/executions/exec/attac' }],
      ['wrong method', { method: 'POST' }],
      ['wrong Upgrade header', { headers: { upgrade: 'h2c' } }],
    ])('[R108] rejects %s before authentication', async (_reason, invalid) => {
      const h = buildAuthHarness()
      admitWriteKey(h)
      await expectUpgradeRefusal(h, 400, 'invalid_argument', Object.assign(authRequest('valid'), invalid))
      expect(h.apiKeyService.getApiKeyByValue).not.toHaveBeenCalled()
    })

    it('[R114] rejects a malformed JWT tenant before querying the organization', async () => {
      const h = buildAuthHarness()
      h.jwtStrategy.verifyToken.mockResolvedValue({ sub: 'user-1' })
      await expectUpgradeRefusal(
        h,
        400,
        'invalid_argument',
        authRequest('eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyXzEifQ.signature'),
      )
      expect(h.organizationService.findOne).not.toHaveBeenCalled()
    })

    it.each([
      ['verification outage', 503, 'upstream_unavailable'],
      ['dangling organization', 500, 'internal'],
    ] as const)('[R095] distinguishes %s from an invalid bearer', async (fault, status, code) => {
      const h = buildAuthHarness()
      admitWriteKey(h)
      if (fault === 'verification outage')
        h.userService.findOne.mockRejectedValue(
          Object.assign(new Error('connection refused'), { code: 'ECONNREFUSED' }),
        )
      else h.organizationService.findOne.mockResolvedValue(null)
      await expectUpgradeRefusal(h, status, code)
      expect(h.boxService.findOneByIdOrName).not.toHaveBeenCalled()
    })

    it('[R095] reports a JWT verification timeout as a dependency outage', async () => {
      const h = buildAuthHarness()
      h.jwtStrategy.verifyToken.mockRejectedValue(
        Object.assign(new Error('JWKS timed out'), { code: 'ERR_JWKS_TIMEOUT' }),
      )
      const req = authRequest(
        'eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyXzEifQ.signature',
        `/api/v1/${jwtTenant}/boxes/public-box/executions/exec-1/attach`,
      )
      await expectUpgradeRefusal(h, 503, 'upstream_unavailable', req)
      expect(h.organizationService.findOne).not.toHaveBeenCalled()
    })

    it('[R095] names the database when a credential lookup cannot reach it', async () => {
      const h = buildAuthHarness()
      const refused = Promise.reject(
        Object.assign(new Error('connection refused'), { code: 'ECONNREFUSED', dependency: 'postgres' }),
      )
      h.apiKeyService.getApiKeyByValue.mockImplementation(() => refused)
      await expectUpgradeRefusal(h, 503, 'database_error')
      expect(h.organizationService.findOne).not.toHaveBeenCalled()
    })

    /** The API's side of a real attach upgrade, routed as `main.ts` routes it. */
    async function openUpgrade(harness: ReturnType<typeof buildAuthHarness>) {
      const server = createServer()
      const upgrades: Promise<void>[] = []
      server.on('upgrade', (req: IncomingMessage, socket: Socket, head: Buffer) => {
        upgrades.push((harness.service as unknown as BoxliteWsProxyService).upgrade(req, socket, head))
      })
      server.listen(0, '127.0.0.1')
      await once(server, 'listening')
      const client = connect((server.address() as AddressInfo).port, '127.0.0.1')
      await once(client, 'connect')
      const upgraded = once(server, 'upgrade') as Promise<[IncomingMessage, Socket, Buffer]>
      client.write(
        'GET /api/v1/org-1/boxes/public-box/executions/exec-1/attach HTTP/1.1\r\n' +
          'Host: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n' +
          'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n' +
          'Authorization: Bearer blk_live_test\r\n\r\n',
      )
      const [, socket] = await upgraded
      return {
        socket,
        upgrades,
        reset: () => client.resetAndDestroy(),
        close: () => {
          client.destroy()
          server.close()
        },
      }
    }

    // `events.once` adds an `error` listener of its own; this waits for the production
    // handler's effect alone, so an unhandled `error` still fails the test.
    const whenClosed = (socket: Socket) => {
      const { promise, resolve } = Promise.withResolvers<void>()
      socket.once('close', resolve)
      return promise
    }

    it('survives a client reset while authentication is pending', async () => {
      const harness = buildAuthHarness()
      const key = Promise.withResolvers<null>()
      harness.apiKeyService.getApiKeyByValue.mockImplementation(() => key.promise)
      const proxyHandler = proxyHandlerOf()
      const { socket, upgrades, reset, close } = await openUpgrade(harness)
      try {
        reset()
        await whenClosed(socket)
        key.resolve(null)
        await upgrades[0]

        expect(proxyHandler.upgrade).not.toHaveBeenCalled()
        expect(harness.audit.createLog).not.toHaveBeenCalled()
      } finally {
        close()
      }
    })

    it('survives a client reset while the Box resumes', async () => {
      const harness = buildAuthHarness()
      admitWriteKey(harness)
      const resume = resumingBox(harness)
      const proxyHandler = proxyHandlerOf()
      const { socket, upgrades, reset, close } = await openUpgrade(harness)
      try {
        await new Promise<void>((resolve) => setImmediate(resolve))
        reset()
        await whenClosed(socket)
        resume.resolve()
        await upgrades[0]

        expect(harness.autoResume.ensureReady).toHaveBeenCalledTimes(1)
        expect(harness.runnerService.findOne).not.toHaveBeenCalled()
        expect(harness.audit.createLog).not.toHaveBeenCalled()
        expect(proxyHandler.upgrade).not.toHaveBeenCalled()
      } finally {
        close()
      }
    })

    it('answers 504 when the handshake reaches 120 s before the runner request', async () => {
      jest.useFakeTimers()
      try {
        const harness = buildAuthHarness()
        admitWriteKey(harness)
        const resume = resumingBox(harness)
        const socket = fakeSocket()
        const proxyHandler = proxyHandlerOf()

        const pending = (harness.service as unknown as BoxliteWsProxyService).upgrade(
          authRequest('blk_live_test'),
          socket as never,
          Buffer.alloc(0),
        )
        await jest.advanceTimersByTimeAsync(119_999)
        expect(socket.end).not.toHaveBeenCalled()

        await jest.advanceTimersByTimeAsync(1)
        expectRefusal(socket, 504, 'timeout')
        expect(socket.destroy).toHaveBeenCalled()
        resume.resolve()
        await pending
        expect(proxyHandler.upgrade).not.toHaveBeenCalled()
        expect(harness.audit.createLog).not.toHaveBeenCalled()
      } finally {
        jest.useRealTimers()
      }
    })

    describe('once the runner request is sent', () => {
      const fakeProxyReq = () => {
        const proxyReq = Object.assign(new EventEmitter(), {
          destroyed: false,
          setHeader: jest.fn(),
          removeHeader: jest.fn(),
        })
        return Object.assign(proxyReq, {
          destroy: jest.fn((_error?: Error) => {
            proxyReq.destroyed = true
          }),
        })
      }

      /** What httpxy does once it installed its socket handler: emit `proxyReqWs`. */
      async function handOff(harness: ReturnType<typeof buildAuthHarness>) {
        admitWriteKey(harness)
        const socket = fakeSocket()
        const req = authRequest('blk_live_test')
        const proxyReqWs = jest.mocked(createProxyMiddleware).mock.calls[0][0].on?.proxyReqWs
        if (!proxyReqWs) throw new Error('the proxy has no proxyReqWs hook')
        await (harness.service as unknown as BoxliteWsProxyService).upgrade(req, socket as never, Buffer.alloc(0))
        return { socket, req, proxyReqWs }
      }

      // Only the deadline is faked; Node's networking keeps its own scheduling.
      const fakeSetTimeoutOnly = () =>
        jest.useFakeTimers({
          doNotFake: ['nextTick', 'queueMicrotask', 'setImmediate', 'hrtime', 'performance', 'Date'],
        })

      /**
       * A real runner leg: the `ClientRequest` httpxy would open toward `port`, with
       * httpxy's persistent `error` handler, which outlives the handshake's own.
       */
      async function requestRunner(harness: ReturnType<typeof buildAuthHarness>, port: number) {
        const { socket, req, proxyReqWs } = await handOff(harness)
        const proxyReq = request({
          host: '127.0.0.1',
          port,
          path: '/v1/boxes/box-uuid/executions/exec-1/attach',
          headers: { connection: 'Upgrade', upgrade: 'websocket' },
        })
        const errors: Error[] = []
        proxyReq.on('error', (error) => errors.push(error))
        proxyReqWs(proxyReq, req, socket as never, {} as never, Buffer.alloc(0))
        proxyReq.end()
        return { socket, proxyReq, errors }
      }

      it('[R088] answers 504 and destroys the runner request when the runner never answers', async () => {
        jest.useFakeTimers()
        try {
          const { socket, req, proxyReqWs } = await handOff(buildAuthHarness())
          const proxyReq = fakeProxyReq()
          proxyReqWs(proxyReq as never, req, socket as never, {} as never, Buffer.alloc(0))
          await jest.advanceTimersByTimeAsync(120_000)

          expectRefusal(socket, 504, 'timeout')
          expect(socket.destroy).toHaveBeenCalled()
          expect(proxyReq.destroy).toHaveBeenCalledWith(expect.any(Error))
        } finally {
          jest.useRealTimers()
        }
      })

      it('drops the deadline once the runner answers 101', async () => {
        jest.useFakeTimers()
        try {
          const { socket, req, proxyReqWs } = await handOff(buildAuthHarness())
          const proxyReq = fakeProxyReq()
          proxyReqWs(proxyReq as never, req, socket as never, {} as never, Buffer.alloc(0))
          proxyReq.emit('upgrade', undefined, fakeSocket(), Buffer.alloc(0))
          await jest.advanceTimersByTimeAsync(120_000)

          expect(socket.end).not.toHaveBeenCalled()
          expect(socket.destroy).not.toHaveBeenCalled()
          expect(proxyReq.destroy).not.toHaveBeenCalled()
        } finally {
          jest.useRealTimers()
        }
      })

      it('[R111] rejects a reused runner socket that has not upgraded after 10 seconds', async () => {
        jest.useFakeTimers()
        try {
          const { socket, req, proxyReqWs } = await handOff(buildAuthHarness())
          const proxyReq = fakeProxyReq()
          proxyReqWs(proxyReq as never, req, socket as never, {} as never, Buffer.alloc(0))
          Object.assign(proxyReq, { reusedSocket: true })
          proxyReq.emit('socket', new EventEmitter())
          await jest.advanceTimersByTimeAsync(10_000)

          expect(proxyReq.destroy).toHaveBeenCalledTimes(1)
          expect(proxyReq.destroy.mock.calls[0][0]?.message).toBe('runner websocket handshake timed out')
          expectRefusal(socket, 504, 'timeout')
          expect(socket.destroy).toHaveBeenCalled()
        } finally {
          jest.useRealTimers()
        }
      })

      it('[R105] answers a Runner connection timeout before closing', async () => {
        const { socket, req, proxyReqWs } = await handOff(buildAuthHarness())
        const proxyReq = fakeProxyReq()
        proxyReqWs(proxyReq as never, req, socket as never, {} as never, Buffer.alloc(0))
        proxyReq.emit('error', Object.assign(new Error('connect ETIMEDOUT'), { code: 'ETIMEDOUT' }))
        expectRefusal(socket, 504, 'timeout')
      })

      it('preserves or defaults Retry-After on transient 503 Runner attach refusals', async () => {
        const upstream = await handOff(buildAuthHarness())
        const upstreamReq = fakeProxyReq()
        upstream.proxyReqWs(upstreamReq as never, upstream.req, upstream.socket as never, {} as never, Buffer.alloc(0))
        upstreamReq.emit('response', {
          statusCode: 503,
          headers: { 'x-boxlite-error-code': 'upstream_unavailable', 'retry-after': '12' },
          resume: jest.fn(),
        })
        expectRefusal(upstream.socket, 503, 'upstream_unavailable')
        expect(String(upstream.socket.end.mock.calls[0]?.[0])).toContain('Retry-After: 12')

        const fallback = await handOff(buildAuthHarness())
        const fallbackReq = fakeProxyReq()
        fallback.proxyReqWs(fallbackReq as never, fallback.req, fallback.socket as never, {} as never, Buffer.alloc(0))
        fallbackReq.emit('response', {
          statusCode: 503,
          headers: { 'x-boxlite-error-code': 'upstream_unavailable' },
          resume: jest.fn(),
        })
        expectRefusal(fallback.socket, 503, 'upstream_unavailable')
        expect(String(fallback.socket.end.mock.calls[0]?.[0])).toContain('Retry-After: 5')
      })

      it('leaves a fresh runner socket to the client-facing handshake deadline', async () => {
        jest.useFakeTimers()
        try {
          const { socket, req, proxyReqWs } = await handOff(buildAuthHarness())
          const proxyReq = fakeProxyReq()
          proxyReqWs(proxyReq as never, req, socket as never, {} as never, Buffer.alloc(0))
          Object.assign(proxyReq, { reusedSocket: false })
          proxyReq.emit('socket', new EventEmitter())
          await jest.advanceTimersByTimeAsync(10_000)

          expect(proxyReq.destroy).not.toHaveBeenCalled()
          proxyReq.emit('upgrade', undefined, fakeSocket(), Buffer.alloc(0))
          await jest.advanceTimersByTimeAsync(120_000)
          expect(proxyReq.destroy).not.toHaveBeenCalled()
        } finally {
          jest.useRealTimers()
        }
      })

      it('closes a real runner connection and completes the audit when the runner stalls', async () => {
        fakeSetTimeoutOnly()
        const runner = createTcpServer()
        runner.listen(0, '127.0.0.1')
        await once(runner, 'listening')
        try {
          const harness = buildAuthHarness()
          const { socket, errors } = await requestRunner(harness, (runner.address() as AddressInfo).port)
          const [runnerSocket] = await once(runner, 'connection')
          runnerSocket.resume()
          const runnerClosed = whenClosed(runnerSocket)

          await jest.advanceTimersByTimeAsync(120_000)
          await runnerClosed

          expectRefusal(socket, 504, 'timeout')
          expect(errors.map((error) => error.message)).toEqual(['attach handshake timed out'])
          expect(harness.audit.updateLog).toHaveBeenCalledWith('audit-1', { statusCode: 0 }, 5000)
        } finally {
          runner.close()
          jest.useRealTimers()
        }
      })

      it('keeps a real runner connection past the deadline once the runner answers 101', async () => {
        fakeSetTimeoutOnly()
        const runner = createTcpServer()
        runner.listen(0, '127.0.0.1')
        await once(runner, 'listening')
        // After the upgrade Node marks the request destroyed, so only its two sockets end the connection.
        const sockets: Socket[] = []
        try {
          const { socket, proxyReq } = await requestRunner(buildAuthHarness(), (runner.address() as AddressInfo).port)
          const [runnerSocket] = await once(runner, 'connection')
          sockets.push(runnerSocket)
          runnerSocket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n')
          const [, connection] = await once(proxyReq, 'upgrade')
          sockets.push(connection)

          await jest.advanceTimersByTimeAsync(120_000)

          expect(socket.end).not.toHaveBeenCalled()
          expect(connection.destroyed).toBe(false)
        } finally {
          sockets.forEach((socket) => socket.destroy())
          runner.close()
          jest.useRealTimers()
        }
      })
    })
  })

  describe('one-time attach tickets', () => {
    const attachUrl = (ticket: string, execId = 'exec-1') =>
      `/api/v1/org-1/boxes/public-box/executions/${execId}/attach?ticket=${ticket}&stdin=1`

    async function upgradeWithTicket(harness: ReturnType<typeof buildAuthHarness>, url: string) {
      const socket = fakeSocket()
      const req = { url, method: 'GET', headers: { upgrade: 'websocket', connection: 'Upgrade' } } as IncomingMessage
      await (harness.service as unknown as BoxliteWsProxyService).upgrade(req, socket as never, Buffer.alloc(0))
      return { req, socket }
    }

    function ticketHarness() {
      const harness = buildAuthHarness()
      harness.organizationUserService.findOne.mockResolvedValue({
        organizationId: 'org-1',
        userId: 'user-1',
        role: 'owner',
        assignedRoles: [],
      })
      return harness
    }

    const grant = { userId: 'user-1', organizationId: 'org-1', boxId: 'box-uuid', execId: 'exec-1' }

    it('checks a ticket for its exact Box ID before lookup and preserves ticket scope for a Box name', async () => {
      const harness = ticketHarness()
      billingAdmission.replace([grant.organizationId])
      try {
        const ticket = await harness.attachTickets.issue(grant)
        const url = `/api/v1/org-1/boxes/${grant.boxId}/executions/${grant.execId}/attach?ticket=${ticket}`
        const denied = await upgradeWithTicket(harness, url)
        expect(harness.boxService.findOneByIdOrName).not.toHaveBeenCalled()
        expect(denied.socket.end.mock.calls[0][0].toString()).toContain('403 Forbidden')

        const other = await harness.attachTickets.issue({ ...grant, boxId: 'another-box' })
        const wrongBox = await upgradeWithTicket(harness, attachUrl(other))
        expectRefusal(wrongBox.socket, 404, 'not_found')
      } finally {
        billingAdmission.replace([])
      }
    })

    it('accepts a ticket in place of a bearer and keeps it out of the runner request', async () => {
      const harness = ticketHarness()
      const proxyHandler = jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value
      const ticket = await harness.attachTickets.issue(grant)

      const { req, socket } = await upgradeWithTicket(harness, attachUrl(ticket))

      expect(socket.end).not.toHaveBeenCalled()
      expect(proxyHandler.upgrade).toHaveBeenCalledTimes(1)
      expect(req.url).toBe('/api/v1/org-1/boxes/public-box/executions/exec-1/attach?stdin=1')
      expect(harness.organizationUserService.findOne).toHaveBeenCalledWith('org-1', 'user-1')
    })

    it('[R108] rejects a malformed ticket without consuming it', async () => {
      const harness = ticketHarness()
      const consume = jest.spyOn(harness.attachTickets, 'consume')
      const { socket } = await upgradeWithTicket(harness, attachUrl('malformed'))
      expectRefusal(socket, 400, 'invalid_argument')
      expect(consume).not.toHaveBeenCalled()
    })

    it('refuses a ticket the second time', async () => {
      const harness = ticketHarness()
      const proxyHandler = jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value
      const ticket = await harness.attachTickets.issue(grant)

      await upgradeWithTicket(harness, attachUrl(ticket))
      const { socket } = await upgradeWithTicket(harness, attachUrl(ticket))

      expect(proxyHandler.upgrade).toHaveBeenCalledTimes(1)
      expectRefusal(socket, 401, 'unauthenticated')
    })

    it.each([
      ['another execution', { ...grant, execId: 'exec-2' }],
      ['another box', { ...grant, boxId: 'other-box' }],
      ['another organization', { ...grant, organizationId: 'org-2' }],
    ])('refuses a ticket issued for %s', async (_case, issuedFor) => {
      const harness = ticketHarness()
      const proxyHandler = jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value
      const ticket = await harness.attachTickets.issue(issuedFor)

      const { socket } = await upgradeWithTicket(harness, attachUrl(ticket))

      expect(proxyHandler.upgrade).not.toHaveBeenCalled()
      expectRefusal(socket, 404, 'not_found')
    })

    it('[R094] refuses a ticket whose user no longer has write:boxes', async () => {
      const harness = buildAuthHarness()
      harness.organizationUserService.findOne.mockResolvedValue({
        organizationId: 'org-1',
        userId: 'user-1',
        role: 'member',
        assignedRoles: [],
      })
      const proxyHandler = jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value
      const ticket = await harness.attachTickets.issue(grant)

      const { socket } = await upgradeWithTicket(harness, attachUrl(ticket))

      expect(proxyHandler.upgrade).not.toHaveBeenCalled()
      expectRefusal(socket, 403, 'permission_denied')
    })

    // The issue route resolves a prefix-less or `default` URL to the caller's
    // org, so the attach URL may carry no org to compare the grant with.
    it.each([
      ['no prefix', '/api/v1/boxes/public-box/executions/exec-1/attach'],
      ['the legacy default prefix', '/api/v1/default/boxes/public-box/executions/exec-1/attach'],
    ])('accepts a ticket on an attach url with %s', async (_case, path) => {
      const harness = ticketHarness()
      const proxyHandler = jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value
      const ticket = await harness.attachTickets.issue(grant)

      const { socket } = await upgradeWithTicket(harness, `${path}?ticket=${ticket}`)

      expect(socket.end).not.toHaveBeenCalled()
      expect(proxyHandler.upgrade).toHaveBeenCalledTimes(1)
      expect(harness.boxService.findOneByIdOrName).toHaveBeenCalledWith('public-box', 'org-1')
    })

    it('keeps the ticket out of the log when the upgrade fails after authentication', async () => {
      const harness = ticketHarness()
      harness.boxService.findOneByIdOrName.mockRejectedValue(new Error('box not found'))
      const service = harness.service as unknown as BoxliteWsProxyService
      const warn = jest.spyOn((service as unknown as { logger: { warn: (m: string) => void } }).logger, 'warn')
      const ticket = await harness.attachTickets.issue(grant)

      const { socket } = await upgradeWithTicket(harness, attachUrl(ticket))

      expectRefusal(socket, 500, 'internal')
      expect(warn).toHaveBeenCalled()
      expect(warn.mock.calls.flat().join(' ')).not.toContain(ticket)
    })

    // A ticket bought with an API key carries that key's authority, not the
    // user's interactive one: the key's permissions decide, and a key revoked
    // or expired since is no longer good for the attach.
    describe('issued with an API key', () => {
      const keyGrant = { ...grant, apiKeyHash: 'key-hash-1' }
      const apiKey = (overrides: Record<string, unknown> = {}) => ({
        organizationId: 'org-1',
        userId: 'user-1',
        expiresAt: null,
        permissions: [OrganizationResourcePermission.WRITE_BOXES],
        ...overrides,
      })

      it('reuses the validation cache when consuming a key-bound ticket', async () => {
        const harness = buildAuthHarness()
        harness.organizationUserService.findOne.mockResolvedValue({
          organizationId: 'org-1',
          userId: 'user-1',
          role: 'owner',
        })
        harness.redis.values.set(apiKeyValidationCacheKey('key-hash-1'), JSON.stringify(apiKey()))
        const proxyHandler = jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value
        const ticket = await harness.attachTickets.issue(keyGrant)

        const { socket } = await upgradeWithTicket(harness, attachUrl(ticket))

        expect(socket.end).not.toHaveBeenCalled()
        expect(proxyHandler.upgrade).toHaveBeenCalledTimes(1)
        expect(harness.apiKeyService.getApiKeyByHash).not.toHaveBeenCalled()
      })

      it("accepts it when the key has write:boxes though the user's role does not", async () => {
        const harness = buildAuthHarness()
        harness.organizationUserService.findOne.mockResolvedValue({
          organizationId: 'org-1',
          userId: 'user-1',
          role: 'member',
          assignedRoles: [],
        })
        harness.apiKeyService.getApiKeyByHash.mockResolvedValue(apiKey())
        const proxyHandler = jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value
        const ticket = await harness.attachTickets.issue(keyGrant)

        const { socket } = await upgradeWithTicket(harness, attachUrl(ticket))

        expect(socket.end).not.toHaveBeenCalled()
        expect(proxyHandler.upgrade).toHaveBeenCalledTimes(1)
        expect(harness.apiKeyService.getApiKeyByHash).toHaveBeenCalledWith('key-hash-1')
      })

      it.each([
        ['has been revoked', () => Promise.reject(new NotFoundException('api key not found'))],
        ['has expired', () => Promise.resolve(apiKey({ expiresAt: new Date(Date.now() - 1000) }))],
        ['lacks write:boxes', () => Promise.resolve(apiKey({ permissions: [] }))],
        ['belongs to another user', () => Promise.resolve(apiKey({ userId: 'user-2' }))],
        ['belongs to another organization', () => Promise.resolve(apiKey({ organizationId: 'org-2' }))],
      ])('refuses it when the key %s, even for an owner', async (_case, lookup) => {
        const harness = ticketHarness()
        harness.apiKeyService.getApiKeyByHash.mockImplementation(lookup)
        const proxyHandler = jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value
        const ticket = await harness.attachTickets.issue(keyGrant)

        const { socket } = await upgradeWithTicket(harness, attachUrl(ticket))

        expect(proxyHandler.upgrade).not.toHaveBeenCalled()
        if (_case === 'lacks write:boxes') expectRefusal(socket, 403, 'permission_denied')
        else expectRefusal(socket, 401, 'unauthenticated')
      })
    })

    it('refuses a ticket whose user has left the organization', async () => {
      const harness = buildAuthHarness()
      harness.organizationUserService.findOne.mockResolvedValue(null)
      const proxyHandler = jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value
      const ticket = await harness.attachTickets.issue(grant)

      const { socket } = await upgradeWithTicket(harness, attachUrl(ticket))

      expect(proxyHandler.upgrade).not.toHaveBeenCalled()
      expectRefusal(socket, 403, 'permission_denied')
    })
  })
})
