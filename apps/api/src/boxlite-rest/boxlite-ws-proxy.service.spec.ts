/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { createProxyMiddleware } from 'http-proxy-middleware'
import type { IncomingMessage } from 'http'
import { EventEmitter } from 'node:events'
import { BoxliteWsProxyService } from './boxlite-ws-proxy.service'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { AttachTicketService } from '../box/services/attach-ticket.service'
import { ApiKeyStrategy } from '../auth/api-key.strategy'
import { apiKeyValidationCacheKey, generateApiKeyHash } from '../common/utils/api-key'
import { organizationMembershipCacheKey } from '../organization/services/organization-access-cache.service'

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
    eval: async (_script: string, _keyCount: number, generationKey: string, valueKey: string, ...args: string[]) => {
      if (args.length === 0) {
        generations.set(generationKey, (generations.get(generationKey) ?? 0) + 1)
        values.delete(valueKey)
        return 1
      }
      const [expectedGeneration, value] = args
      if ((generations.get(generationKey) ?? 0).toString() !== expectedGeneration) return 0
      values.set(valueKey, value)
      return 1
    },
  }
}

describe('BoxliteWsProxyService', () => {
  beforeEach(() => {
    jest.clearAllMocks()
  })

  function authRequest(token: string, url = '/api/v1/org-1/boxes/public-box/executions/exec-1/attach') {
    return {
      url,
      headers: {
        authorization: `Bearer ${token}`,
      },
    } as IncomingMessage
  }

  function buildAuthHarness() {
    const apiKeyService = {
      getApiKeyByValue: jest.fn().mockRejectedValue(new Error('api key not found')),
      getApiKeyByHash: jest.fn().mockRejectedValue(new Error('api key not found')),
      updateLastUsedAt: jest.fn().mockResolvedValue(undefined),
    }
    const organizationUserService = {
      findOne: jest.fn(),
    }
    const organizationService = {
      findOne: jest.fn().mockImplementation(async (id) => ({ id, suspended: false })),
    }
    const boxService = {
      findOneByIdOrName: jest.fn().mockResolvedValue({ id: 'box-uuid', runnerId: 'runner-1' }),
      updateLastActivityAt: jest.fn().mockResolvedValue(undefined),
    }
    const runnerService = {
      findProxyTarget: jest.fn().mockResolvedValue({ apiUrl: 'http://runner.local', apiKey: 'runner-key' }),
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

  it('accepts a signed attach grant without repeating user and organization lookups', async () => {
    const harness = buildAuthHarness()
    const tickets = new AttachTicketService(harness.redis as never, { get: () => 'shared-secret' } as never)
    Object.assign(harness.service, { attachTickets: tickets })
    const ticket = await tickets.issue({
      userId: 'user-1',
      organizationId: 'org-1',
      boxId: 'box-uuid',
      execId: 'exec-1',
      userRole: 'user',
    })

    await expect(tickets.consume(ticket)).resolves.toMatchObject({ userRole: 'user' })
    expect((harness.service as any).attachTickets).toBe(tickets)
    expect(
      (harness.service as any).matchAttachPath(
        `/api/v1/org-1/boxes/public-box/executions/exec-1/attach?ticket=${ticket}`,
      ),
    ).toMatchObject({
      boxId: 'public-box',
      execId: 'exec-1',
      tenant: 'org-1',
    })
    const auth = await (harness.service as any).authenticateTicket(
      { url: `/api/v1/org-1/boxes/public-box/executions/exec-1/attach?ticket=${ticket}`, headers: {} },
      { boxId: 'public-box', execId: 'exec-1', tenant: 'org-1' },
    )

    expect(auth.user).toMatchObject({ id: 'user-1', role: 'user', email: '' })
    expect(auth.organization.id).toBe('org-1')
    expect(auth.ticketBoxId).toBe('box-uuid')
    expect(harness.userService.findOne).not.toHaveBeenCalled()
    expect(harness.organizationUserService.findOne).not.toHaveBeenCalled()
    expect(harness.organizationService.findOne).not.toHaveBeenCalled()
  })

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
      const socket = { write: jest.fn(), destroy: jest.fn() }
      const proxyHandler = jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value
      const consume = jest.spyOn(harness.attachTickets, 'consume')

      await (harness.service as unknown as BoxliteWsProxyService).upgrade(req, socket as never, Buffer.alloc(0))

      expect(socket.write).toHaveBeenCalledWith(expect.stringContaining('400 Bad Request'))
      expect(socket.destroy).toHaveBeenCalled()
      expect(harness.apiKeyService.getApiKeyByValue).not.toHaveBeenCalled()
      expect(consume).not.toHaveBeenCalled()
      expect(harness.boxService.findOneByIdOrName).not.toHaveBeenCalled()
      expect(harness.autoResume.ensureReady).not.toHaveBeenCalled()
      expect(harness.audit.createLog).not.toHaveBeenCalled()
      expect(proxyHandler.upgrade).not.toHaveBeenCalled()
    },
  )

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
    const socket = Object.assign(new EventEmitter(), { write: jest.fn(), destroy: jest.fn() })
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

  it('authenticates JWT bearer tokens for websocket attach', async () => {
    const { service, organizationUserService, jwtStrategy } = buildAuthHarness()
    const jwt = 'eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyXzEifQ.signature'
    jwtStrategy.verifyToken.mockResolvedValue({ sub: 'user-1', email: 'dev@acme.test' })
    organizationUserService.findOne.mockResolvedValue({
      organizationId: 'org-1',
      userId: 'user-1',
      role: 'member',
      assignedRoles: [{ permissions: [OrganizationResourcePermission.WRITE_BOXES] }],
    })

    await expect(service.authenticate(authRequest(jwt), 'org-1')).resolves.toEqual({
      organization: { id: 'org-1', suspended: false },
      user: { id: 'user-1', role: 'user', email: 'dev@acme.test' },
    })
    expect(jwtStrategy.verifyToken).toHaveBeenCalledWith(jwt)
    expect(organizationUserService.findOne).toHaveBeenCalledWith('org-1', 'user-1')
  })

  it('rejects invalid JWT bearer tokens for websocket attach', async () => {
    const { service, organizationUserService, jwtStrategy } = buildAuthHarness()
    const jwt = 'eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyXzEifQ.signature'
    jwtStrategy.verifyToken.mockRejectedValue(new Error('bad jwt'))

    await expect(service.authenticate(authRequest(jwt), 'org-1')).resolves.toBeNull()
    expect(organizationUserService.findOne).not.toHaveBeenCalled()
  })

  it('rejects JWT attach when organization membership has been removed', async () => {
    const { service, organizationUserService, jwtStrategy } = buildAuthHarness()
    const jwt = 'eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyXzEifQ.signature'
    jwtStrategy.verifyToken.mockResolvedValue({ sub: 'user-1', email: 'dev@acme.test' })
    organizationUserService.findOne.mockResolvedValue(null)

    await expect(service.authenticate(authRequest(jwt), 'org-1')).resolves.toBeNull()
    expect(organizationUserService.findOne).toHaveBeenCalledWith('org-1', 'user-1')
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

    await expect(service.authenticate(authRequest('blk_live_test'))).resolves.toBeNull()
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

    await expect(service.authenticate(authRequest(jwt), 'org-1')).resolves.toBeNull()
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

    await expect(service.authenticate(authRequest(jwt), 'org-1')).resolves.toEqual({
      organization: { id: 'org-1', suspended: false },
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
      service.authenticate(authRequest('eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyXzEifQ.signature'), 'org-1'),
    ).resolves.toBeNull()
    expect(organizationUserService.findOne).not.toHaveBeenCalled()
  })

  describe('one-time attach tickets', () => {
    const attachUrl = (ticket: string, execId = 'exec-1') =>
      `/api/v1/org-1/boxes/public-box/executions/${execId}/attach?ticket=${ticket}&stdin=1`

    async function upgradeWithTicket(harness: ReturnType<typeof buildAuthHarness>, url: string) {
      const socket = Object.assign(new EventEmitter(), { write: jest.fn(), destroy: jest.fn() })
      const req = { url, headers: {} } as IncomingMessage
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

    it('accepts a ticket in place of a bearer and keeps it out of the runner request', async () => {
      const harness = ticketHarness()
      const proxyHandler = jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value
      const ticket = await harness.attachTickets.issue(grant)

      const { req, socket } = await upgradeWithTicket(harness, attachUrl(ticket))

      expect(socket.write).not.toHaveBeenCalled()
      expect(proxyHandler.upgrade).toHaveBeenCalledTimes(1)
      expect(req.url).toBe('/api/v1/org-1/boxes/public-box/executions/exec-1/attach?stdin=1')
      expect(harness.organizationUserService.findOne).toHaveBeenCalledWith('org-1', 'user-1')
    })

    it('refuses a ticket the second time', async () => {
      const harness = ticketHarness()
      const proxyHandler = jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value
      const ticket = await harness.attachTickets.issue(grant)

      await upgradeWithTicket(harness, attachUrl(ticket))
      const { socket } = await upgradeWithTicket(harness, attachUrl(ticket))

      expect(proxyHandler.upgrade).toHaveBeenCalledTimes(1)
      expect(socket.write).toHaveBeenCalledWith(expect.stringContaining('401'))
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
      expect(socket.write).toHaveBeenCalledWith(expect.stringContaining('401'))
    })

    it('refuses a ticket whose user no longer has write:boxes', async () => {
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
      expect(socket.write).toHaveBeenCalledWith(expect.stringContaining('401'))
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

      expect(socket.write).not.toHaveBeenCalled()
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

      expect(socket.write).toHaveBeenCalledWith(expect.stringContaining('404'))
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

        expect(socket.write).not.toHaveBeenCalled()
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

        expect(socket.write).not.toHaveBeenCalled()
        expect(proxyHandler.upgrade).toHaveBeenCalledTimes(1)
        expect(harness.apiKeyService.getApiKeyByHash).toHaveBeenCalledWith('key-hash-1')
      })

      it.each([
        ['has been revoked', () => Promise.reject(new Error('api key not found'))],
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
        expect(socket.write).toHaveBeenCalledWith(expect.stringContaining('401'))
      })
    })

    it('refuses a ticket whose user has left the organization', async () => {
      const harness = buildAuthHarness()
      harness.organizationUserService.findOne.mockResolvedValue(null)
      const proxyHandler = jest.mocked(createProxyMiddleware).mock.results.at(-1)?.value
      const ticket = await harness.attachTickets.issue(grant)

      const { socket } = await upgradeWithTicket(harness, attachUrl(ticket))

      expect(proxyHandler.upgrade).not.toHaveBeenCalled()
      expect(socket.write).toHaveBeenCalledWith(expect.stringContaining('401'))
    })
  })
})
