import { createSign, generateKeyPairSync, randomUUID } from 'node:crypto'
import { createServer, type Server } from 'node:http'
import type { AddressInfo } from 'node:net'
import {
  ConflictException,
  NotFoundException,
  ServiceUnavailableException,
  UnauthorizedException,
  type INestApplication,
} from '@nestjs/common'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { PassportModule } from '@nestjs/passport'
import { Test } from '@nestjs/testing'
import { ApiKeyStrategy } from '../auth/api-key.strategy'
import { JwtStrategy } from '../auth/jwt.strategy'
import { OrganizationMemberRole } from '../organization/enums/organization-member-role.enum'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { OrganizationService } from '../organization/services/organization.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { SystemRole } from '../user/enums/system-role.enum'
import { BoxService } from '../box/services/box.service'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { BoxUsageService } from '../usage/services/box-usage.service'
import { BoxStateWaiterService } from '../box/services/box-state-waiter.service'
import { CheckpointRecoverService } from '../box/services/checkpoint-recover.service'
import { CommerceBoxLimitService } from './commerce-box-limit.service'
import { BoxliteBoxController } from './boxlite-box.controller'
import { BoxliteConfigController } from './boxlite-config.controller'
import type { ReplayResponse } from './box-request-replay.service'
import { RequestReplayInterceptor } from './request-replay.interceptor'
import { noEffect } from '../common/replay-no-effect'
import { replayIdentity } from './request-replay-policy'
import type { Request } from 'express'

describe('hosted outbound request validation before replay', () => {
  it.each([
    ['/api/v1/:prefix/boxes/:boxId/network/outbound', 'if-match'],
    ['/api/v1/:prefix/boxes/:boxId/network/outbound', 'x-boxlite-outbound-revision'],
  ])('rejects %s with %s before computing a replay identity', (path, header) => {
    const request = { method: 'PUT', route: { path }, headers: { [header]: 'fixture' } } as unknown as Request
    expect(() => replayIdentity(request)).toThrow(expect.objectContaining({ status: 400 }))
  })

  it.each(['/api/v1/boxes', '/api/v1/boxes/:boxId/start', '/api/v1/boxes/:boxId/stop'])(
    'keeps the existing replay identity for %s',
    (path) => {
      const identity = (source?: string) =>
        replayIdentity({
          method: 'POST',
          route: { path },
          headers: source ? { 'x-boxlite-source': source } : {},
        } as unknown as Request)
      expect(identity('sdk')).toEqual(identity())
      expect(identity('dashboard')).toEqual(identity())
    },
  )
})

// HTTP exercises the production Passport strategies and organization guards.
// Credential, membership, Redis and Box persistence are controlled fixtures.
describe('outbound policy HTTP authorization', () => {
  let app: INestApplication
  let jwks: Server
  let issuer: string
  let getPolicy: jest.Mock
  let getStatus: jest.Mock
  let setPolicy: jest.Mock
  let setCompletePolicy: jest.Mock
  const replaySession = jest.fn()
  const keys = generateKeyPairSync('rsa', { modulusLength: 2048 })
  const organizationId = 'org-1'
  const audience = 'outbound-authorization-test'
  const completeSnapshot = {
    revision: 'complete-a',
    admission: 'extended_ipv4',
    policy: { mode: 'enabled', allow_net: ['example.com:443'], deny_net: [] },
  }
  const legacySnapshot = {
    revision: 'rev-a',
    policy_type: 'legacy',
    admission: 'legacy',
    policy: { mode: 'enabled', allow_net: [], deny_net: [] },
  }

  function jwt(userId: string, expired = false): string {
    const encode = (value: unknown) => Buffer.from(JSON.stringify(value)).toString('base64url')
    const unsigned = [
      encode({ alg: 'RS256', kid: 'outbound-auth-test' }),
      encode({
        sub: userId,
        email: `${userId}@example.test`,
        iss: issuer,
        aud: audience,
        exp: Math.floor(Date.now() / 1000) + (expired ? -60 : 600),
      }),
    ].join('.')
    return `${unsigned}.${createSign('RSA-SHA256').update(unsigned).sign(keys.privateKey).toString('base64url')}`
  }

  beforeAll(async () => {
    jwks = createServer((_request, response) => {
      response.setHeader('content-type', 'application/json')
      response.end(
        JSON.stringify({
          keys: [{ ...keys.publicKey.export({ format: 'jwk' }), kid: 'outbound-auth-test', alg: 'RS256', use: 'sig' }],
        }),
      )
    })
    await new Promise<void>((resolve) => jwks.listen(0, '127.0.0.1', resolve))
    issuer = `http://127.0.0.1:${(jwks.address() as AddressInfo).port}`
    const cache = new Map<string, string>()
    const redis = {
      get: async (key: string) => cache.get(key) ?? null,
      set: async (key: string, value: string) => {
        cache.set(key, value)
        return 'OK'
      },
      setex: async (key: string, _ttl: number, value: string) => {
        cache.set(key, value)
        return 'OK'
      },
    }
    const users = {
      findOne: async (id: string) => ({
        id,
        role: SystemRole.USER,
        name: id,
        email: `${id}@example.test`,
        emailVerified: true,
      }),
    }
    const config = { get: (key: string) => (key === 'proxy.apiKey' ? 'outbound-machine-key' : 30) }
    const apiKeys = {
      getApiKeyByValue: async (token: string) => {
        if (
          !['outbound-write-key', 'outbound-read-key', 'outbound-expired-key', 'outbound-outsider-key'].includes(token)
        )
          throw new UnauthorizedException()
        return {
          organizationId,
          userId: token === 'outbound-outsider-key' ? 'outsider' : 'owner',
          name: token,
          permissions: token === 'outbound-read-key' ? [] : [OrganizationResourcePermission.WRITE_BOXES],
          expiresAt: token === 'outbound-expired-key' ? new Date(0) : undefined,
        }
      },
      updateLastUsedAt: jest.fn().mockResolvedValue(undefined),
    }
    getPolicy = jest.fn().mockResolvedValue(legacySnapshot)
    setCompletePolicy = jest.fn().mockResolvedValue(completeSnapshot)
    getStatus = jest.fn().mockResolvedValue({ application_state: 'pending', pending_revision: 'rev-b' })
    setPolicy = jest.fn().mockResolvedValue({
      outboundEnabled: false,
      outboundAllowNet: null,
      outboundControl: { version: 1, revision: 'rev-b' },
    })
    const moduleRef = await Test.createTestingModule({
      imports: [PassportModule.register({ session: false })],
      controllers: [BoxliteBoxController, BoxliteConfigController],
      providers: [
        {
          provide: BoxService,
          useValue: {
            getOutboundNetwork: getPolicy,
            getOutboundStatus: getStatus,
            setOutboundNetwork: setPolicy,
            setCompleteOutboundNetwork: setCompletePolicy,
          },
        },
        { provide: BoxStateWaiterService, useValue: {} },
        { provide: CheckpointRecoverService, useValue: {} },
        { provide: CommerceBoxLimitService, useValue: {} },
        { provide: BoxUsageService, useValue: {} },
        { provide: getRedisConnectionToken(), useValue: redis },
        { provide: OrganizationService, useValue: { findOne: async (id: string) => ({ id }) } },
        {
          provide: OrganizationUserService,
          useValue: {
            findOneCached: async (org: string, userId: string) => {
              if (org !== organizationId || userId === 'outsider') return null
              return {
                organizationId: org,
                userId,
                role: userId === 'owner' ? OrganizationMemberRole.OWNER : OrganizationMemberRole.MEMBER,
                assignedRoles: [
                  { permissions: userId === 'writer' ? [OrganizationResourcePermission.WRITE_BOXES] : [] },
                ],
              }
            },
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
              { issuer, audience, jwksUri: `${issuer}/jwks` },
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
    app = moduleRef.createNestApplication()
    app.setGlobalPrefix('api')
    app.useGlobalInterceptors(new RequestReplayInterceptor({ session: replaySession } as never))
    await app.listen(0, '127.0.0.1')
  })

  afterAll(async () => {
    await app?.close()
    if (jwks?.listening)
      await new Promise<void>((resolve, reject) => jwks.close((error) => (error ? reject(error) : resolve())))
  })
  beforeEach(() => {
    getPolicy.mockClear()
    getStatus.mockClear()
    setPolicy.mockClear()
    setCompletePolicy.mockClear()
    replaySession.mockReset()
  })

  async function request(
    method: 'GET' | 'PUT',
    prefix: string,
    token?: string,
    status = false,
    headers: Record<string, string> = {},
    body: object = { mode: 'disabled' },
    boxId = 'box1',
  ): Promise<Response> {
    return fetch(
      `http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}/api/v1${prefix}/boxes/${encodeURIComponent(boxId)}/network/outbound${status ? '/status' : ''}`,
      {
        method,
        headers: {
          'content-type': 'application/json',
          ...(token ? { authorization: `Bearer ${token}` } : {}),
          ...headers,
        },
        ...(method === 'PUT' ? { body: JSON.stringify(body) } : {}),
      },
    )
  }

  function replacePolicy(prefix: string, token?: string, headers: Record<string, string> = {}) {
    return request('PUT', prefix, token, false, headers)
  }

  function expectNoDispatch(): void {
    expect(getPolicy).not.toHaveBeenCalled()
    expect(getStatus).not.toHaveBeenCalled()
    expect(setPolicy).not.toHaveBeenCalled()
    expect(setCompletePolicy).not.toHaveBeenCalled()
  }

  it('allows read-only organization keys on canonical, explicit and legacy read routes', async () => {
    for (const prefix of ['', '/org-1', '/default']) {
      const response = await request('GET', prefix, 'outbound-read-key')
      expect(response.status).toBe(200)
      expect(response.headers.get('etag')).toBeNull()
      expect(response.headers.get('cache-control')).toBe('private, no-store')
      expect(await response.json()).toEqual(legacySnapshot)
      expect((await request('GET', prefix, 'outbound-read-key', true)).status).toBe(200)
    }
    expect(getPolicy.mock.calls).toEqual(Array.from({ length: 3 }, () => ['box1', organizationId]))
    expect(getStatus.mock.calls).toEqual(getPolicy.mock.calls)
    expect(setPolicy).not.toHaveBeenCalled()
  })

  it('requires organization authentication and returns complete policy on the same route', async () => {
    expect((await request('GET', '/org-1')).status).toBe(401)
    expect((await request('GET', '/org-1', 'outbound-outsider-key')).status).toBe(403)
    expectNoDispatch()

    for (const prefix of ['', '/org-1', '/default']) {
      const typedSnapshot = { ...completeSnapshot, policy_type: 'complete' }
      getPolicy.mockResolvedValueOnce(typedSnapshot)
      const response = await request('GET', prefix, 'outbound-read-key')
      expect(response.status).toBe(200)
      expect(response.headers.get('cache-control')).toBe('private, no-store')
      expect(await response.json()).toEqual(typedSnapshot)
    }
    expect(getPolicy.mock.calls).toEqual(Array.from({ length: 3 }, () => ['box1', organizationId]))
  })

  it('does not return a policy ETag for a pending first create', async () => {
    getPolicy.mockResolvedValueOnce(null)
    const response = await request('GET', '/org-1', 'outbound-read-key')
    expect(response.status).toBe(409)
    expect(response.headers.get('etag')).toBeNull()
    expect(await response.json()).toMatchObject({ error: 'Conflict', code: 'outbound_pending' })
  })

  it('checks organization access before returning private status', async () => {
    expect((await request('GET', '/org-1', undefined, true)).status).toBe(401)
    expect((await request('GET', '/org-1', 'outbound-outsider-key', true)).status).toBe(403)
    expectNoDispatch()
    const response = await request('GET', '/org-1', 'outbound-read-key', true)
    expect(response.status).toBe(200)
    expect(response.headers.get('cache-control')).toBe('private, no-store')
    expect(await response.json()).toEqual({ application_state: 'pending', pending_revision: 'rev-b' })
    expect(getStatus).toHaveBeenCalledWith('box1', organizationId)

    getStatus.mockRejectedValueOnce(new NotFoundException('Box not found in organization'))
    const missing = await request('GET', '/org-1', 'outbound-read-key', true, {}, {}, 'foreign-box')
    expect(missing.status).toBe(404)
    expect(await missing.json()).not.toHaveProperty('persisted')
    expect(getStatus).toHaveBeenLastCalledWith('foreign-box', organizationId)
  })

  it('advertises complete outbound policy through the Cloud config route', async () => {
    const response = await fetch(
      `http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}/api/v1/config`,
    )
    expect(response.status).toBe(200)
    expect(await response.json()).toMatchObject({ capabilities: { complete_outbound_policy_enabled: true } })
  })

  it('requires a scoped writer for complete PUT and preserves explicit empty deny', async () => {
    const policy = { mode: 'enabled', allow_net: ['example.com:443'], deny_net: [] }
    const replace = (key?: string, body: object = policy) =>
      request('PUT', '/org-1', key, false, {}, { policy_version: 2, ...body })
    expect((await replace()).status).toBe(401)
    expect((await replace('outbound-read-key')).status).toBe(403)
    expect((await replace('outbound-outsider-key')).status).toBe(403)
    expect((await replace('outbound-write-key', { ...policy, deny_net: null })).status).toBe(400)
    expectNoDispatch()

    expect((await replace('outbound-write-key', { 'if-match': '"complete-a"' })).status).toBe(400)
    expectNoDispatch()
    const response = await replace('outbound-write-key')
    expect(response.status).toBe(200)
    expect(response.headers.get('cache-control')).toBe('private, no-store')
    expect(await response.json()).toEqual({ ...completeSnapshot, policy_type: 'complete' })
    expect(setCompletePolicy).toHaveBeenCalledWith('box1', policy, organizationId)

    const omitted = { mode: 'enabled', allow_net: [] }
    expect((await replace('outbound-write-key', omitted)).status).toBe(200)
    expect(setCompletePolicy).toHaveBeenLastCalledWith('box1', omitted, organizationId)
    expect(setPolicy).not.toHaveBeenCalled()
  })

  it('allows a scoped write key and preserves the unversioned write body and response', async () => {
    for (const prefix of ['', '/org-1', '/default']) {
      const response = await request('PUT', prefix, 'outbound-write-key')
      expect(response.status).toBe(200)
      expect(response.headers.get('etag') ?? '').not.toMatch(/^"/)
      expect(await response.json()).toEqual({ mode: 'disabled', allow_net: [] })
    }
    expect(setPolicy).toHaveBeenCalledTimes(3)
    expect(setPolicy.mock.calls).toEqual(
      Array.from({ length: 3 }, () => ['box1', { mode: 'disabled', allow_net: [] }, organizationId]),
    )
  })

  it.each([null, '2', 0, 1, 3, true, {}])('rejects explicit policy version %j before dispatch', async (version) => {
    const body = { policy_version: version, mode: 'enabled', allow_net: [] }
    expect((await request('PUT', '/org-1', 'outbound-write-key', false, {}, body)).status).toBe(400)
    expectNoDispatch()
  })

  it.each([
    ['If-Match', '"rev-a"'],
    ['If-Match', ''],
    ['X-Boxlite-Outbound-Revision', 'caller-controlled'],
  ])('rejects %s before replay lookup', async (header, value) => {
    const headers = { [header]: value, 'Idempotency-Key': randomUUID() }
    for (const prefix of ['', '/org-1', '/default']) {
      expect((await request('PUT', prefix, 'outbound-write-key', false, headers)).status).toBe(400)
      const complete = { policy_version: 2, mode: 'enabled', allow_net: [] }
      expect((await request('PUT', prefix, 'outbound-write-key', false, headers, complete)).status).toBe(400)
    }
    expect(replaySession).not.toHaveBeenCalled()
    expectNoDispatch()
  })

  it('replays a successful versioned write and still rejects a forbidden header', async () => {
    let stored: ReplayResponse | undefined
    replaySession.mockImplementation(async () => ({
      response: stored,
      complete: async (outcome: ReplayResponse) => {
        stored = outcome
      },
    }))
    const headers = { 'Idempotency-Key': randomUUID() }
    const body = { policy_version: 2, mode: 'enabled', allow_net: [] }
    const replace = (additionalHeaders?: Record<string, string>) =>
      request('PUT', '/org-1', 'outbound-write-key', false, { ...headers, ...additionalHeaders }, body)
    const original = await replace()
    expect(original.status).toBe(200)
    const replay = await replace()
    expect(replay.status).toBe(200)
    expect(await replay.json()).toEqual(await original.json())
    expect((await replace({ 'If-Match': '"complete-a"' })).status).toBe(400)
    expect(setCompletePolicy).toHaveBeenCalledTimes(1)
    expect(replaySession).toHaveBeenCalledTimes(2)
  })

  it('lets a no-effect busy request retry and fences an uncertain versioned write', async () => {
    const markRetryable = jest.fn()
    const markUnknown = jest.fn()
    replaySession.mockResolvedValue({ markRetryable, markUnknown })
    setCompletePolicy
      .mockRejectedValueOnce(noEffect(new ConflictException({ code: 'outbound_replace_busy' })))
      .mockRejectedValueOnce(new ServiceUnavailableException({ code: 'outbound_pending' }))
    const headers = { 'Idempotency-Key': randomUUID() }
    const body = { policy_version: 2, mode: 'enabled', allow_net: [] }
    const replace = () => request('PUT', '/org-1', 'outbound-write-key', false, headers, body)
    expect((await replace()).status).toBe(409)
    expect(markRetryable).toHaveBeenCalledTimes(1)
    expect(markUnknown).not.toHaveBeenCalled()
    expect((await replace()).status).toBe(503)
    expect(markRetryable).toHaveBeenCalledTimes(1)
    expect(markUnknown).toHaveBeenCalledTimes(1)
    expect(setCompletePolicy).toHaveBeenCalledTimes(2)
  })

  it('enforces the actual permission policy for signed JWT owners, writers and read-only members', async () => {
    for (const user of ['owner', 'writer']) expect((await request('PUT', '/org-1', jwt(user))).status).toBe(200)
    expect((await request('GET', '/org-1', jwt('reader'))).status).toBe(200)
    expect((await request('PUT', '/org-1', jwt('reader'))).status).toBe(403)
    expect(setPolicy).toHaveBeenCalledTimes(2)
  })

  it('rejects missing, unknown and expired credentials before applying policy', async () => {
    for (const token of [undefined, 'unknown-key', 'outbound-expired-key', jwt('writer', true)]) {
      expect((await replacePolicy('/org-1', token)).status).toBe(401)
    }
    expect(setPolicy).not.toHaveBeenCalled()
  })

  it('rejects read-only writes, nonmembers and machine credentials at the real guards', async () => {
    for (const token of ['outbound-read-key', 'outbound-outsider-key', 'outbound-machine-key', jwt('outsider')]) {
      expect((await replacePolicy('/org-1', token)).status).toBe(403)
    }
    expect(setPolicy).not.toHaveBeenCalled()
  })

  it('rejects foreign organization routes for scoped keys and signed JWT owners', async () => {
    for (const token of ['outbound-write-key', jwt('owner')]) {
      expect((await replacePolicy('/org-other', token)).status).toBe(403)
    }
    expect(setPolicy).not.toHaveBeenCalled()
  })

  it.each([{ 'x-boxlite-outbound-revision': 'caller-controlled' }, { 'if-match': '*' }] as Record<string, string>[])(
    'rejects unsupported headers %j from an authorized writer',
    async (headers) => {
      expect((await replacePolicy('/org-1', 'outbound-write-key', headers)).status).toBe(400)
      expect(setPolicy).not.toHaveBeenCalled()
    },
  )
})
