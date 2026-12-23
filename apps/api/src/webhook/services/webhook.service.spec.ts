/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { INestApplication } from '@nestjs/common'
import { ConfigService } from '@nestjs/config'
import { DocumentBuilder, SwaggerModule } from '@nestjs/swagger'
import { Test } from '@nestjs/testing'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import passport from 'passport'
import { Strategy } from 'passport-http-bearer'
import { ApiKeyStrategy } from '../../auth/api-key.strategy'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../../box/constants/box.constants'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { ConfigController } from '../../config/config.controller'
import { LegalVersionService } from '../../config/legal-version.service'
import { OidcMetadataService } from '../../config/oidc-metadata.service'
import { TypedConfigService } from '../../config/typed-config.service'
import { OrganizationService } from '../../organization/services/organization.service'
import { OrganizationUserService } from '../../organization/services/organization-user.service'
import { SystemRole } from '../../user/enums/system-role.enum'
import { WebhookCallbackController } from '../controllers/webhook-callback.controller'
import { WebhookCallbackService } from './webhook-callback.service'
import { WebhookController } from '../controllers/webhook.controller'
import { BoxStateUpdatedWebhookDto } from '../dto/webhook-event-payloads.dto'
import { WebhookService } from './webhook.service'

describe('organization webhooks', () => {
  const organization = { id: 'baf4af52-fb4a-420d-96d1-d24092cc01ab', name: 'Example' }
  const application = { uid: organization.id, name: organization.name }
  const provider = 'https://svix.invalid'
  const portal = { token: 'portal-token', url: 'https://portal.invalid/' }
  const session = 'eyJ0eXAiOiJKV1QifQ.eyJzdWIiOiJ1c2VyIn0.signature'
  const fetchHttp = globalThis.fetch
  const apiFetch = (url: string, init?: RequestInit) =>
    fetchHttp(url, { headers: { authorization: 'Bearer ' + session }, ...init })
  const keyScopes: Record<string, string[]> = {
    empty: [],
    volumes: ['read:volumes'],
    webhooks: ['write:webhooks'],
    foreign: ['write:webhooks'],
    admin: [],
  }
  const svixFetch = jest.fn()
  const callback = { status: 'active', url: 'https://example.com/test' }
  const callbacks = {
    get: jest.fn(async () => callback),
    save: jest.fn(async () => callback),
    remove: jest.fn(),
    test: jest.fn(),
    result: jest.fn(),
    secret: jest.fn(),
    messages: jest.fn(async () => []),
  }
  const adminHeaders = { authorization: 'Bearer admin' }
  const findOne = jest.fn((id: string) => (id?.toLowerCase() === organization.id ? organization : null))
  let app: INestApplication
  let service: WebhookService
  let baseUrl: string
  let member: 'owner' | 'member' | null
  let role: SystemRole

  async function createApp(authToken?: string) {
    const config = new ConfigService({
      webhook: { authToken, serverUrl: provider },
      version: 'test',
      environment: 'test',
      oidc: { issuer: 'https://id.invalid', clientId: 'test', audience: 'test' },
      proxy: { templateUrl: 'https://proxy.invalid' },
      dashboardUrl: 'https://dashboard.invalid',
      maintananceMode: false,
    })
    const redis = { get: () => null, eval: () => 1 }
    const membership = () => (member ? { role: member } : null)
    const keys = {
      getApiKeyByValue: async (token: string) => ({
        organizationId: token === 'foreign' || token === 'admin' ? 'other-org' : organization.id,
        userId: token,
        name: token,
        permissions: keyScopes[token],
      }),
      updateLastUsedAt: async () => undefined,
    }
    const users = { findOne: async (id: string) => ({ id, role: id === 'admin' ? SystemRole.ADMIN : SystemRole.USER }) }
    const module = await Test.createTestingModule({
      controllers: [WebhookController, WebhookCallbackController, ConfigController],
      providers: [
        WebhookService,
        { provide: WebhookCallbackService, useValue: callbacks },
        LegalVersionService,
        { provide: OrganizationService, useValue: { findOne } },
        { provide: OrganizationUserService, useValue: { findOneCached: membership, findOne: membership } },
        { provide: getRedisConnectionToken(), useValue: redis },
        {
          provide: ApiKeyStrategy,
          useFactory: () =>
            new ApiKeyStrategy(
              redis as never,
              keys as never,
              users as never,
              new TypedConfigService(config),
              {} as never,
              {} as never,
            ),
        },
        { provide: TypedConfigService, useValue: new TypedConfigService(config) },
        { provide: OidcMetadataService, useValue: { getEndSessionState: () => 'present' } },
      ],
    })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    const server = module.createNestApplication()
    await server.listen(0, '127.0.0.1')
    return server
  }

  beforeAll(async () => {
    passport.use('jwt', new Strategy((token, done) => done(null, token === session && { userId: 'user', role })))
    app = await createApp('test-token')
    service = app.get(WebhookService)
    baseUrl = (await app.getUrl()) + '/webhooks/organizations/'
  })

  beforeEach(() => {
    member = 'owner'
    role = SystemRole.USER
    findOne.mockClear()
    for (const operation of Object.values(callbacks)) operation.mockClear()
    svixFetch.mockReset().mockImplementation(async () => Response.json(portal))
    jest.spyOn(globalThis, 'fetch').mockImplementation(svixFetch)
  })

  afterEach(() => jest.restoreAllMocks())
  afterAll(async () => {
    passport.unuse('jwt')
    await app?.close()
  })

  function svixRequest(index = 0) {
    const [url, init] = svixFetch.mock.calls[index]
    return { url: String(url), method: init.method, body: JSON.parse(init.body) }
  }

  it('documents the two optional attribution fields without changing required state fields', () => {
    const { components } = SwaggerModule.createDocument(app, new DocumentBuilder().build(), {
      extraModels: [BoxStateUpdatedWebhookDto],
    })
    const schema = components.schemas.BoxStateUpdatedWebhook
    if (!('properties' in schema)) throw new Error('Missing Box state webhook properties')
    expect(schema.properties.reason).toMatchObject({ type: 'string' })
    expect(schema.properties.actorKind).toMatchObject({ type: 'string', enum: ['user', 'admin', 'platform'] })
    expect(schema.required?.sort()).toEqual([
      'event',
      'id',
      'newState',
      'oldState',
      'organizationId',
      'timestamp',
      'updatedAt',
    ])
  })

  it('preserves positional path arguments for generated clients', () => {
    const { paths } = SwaggerModule.createDocument(app, new DocumentBuilder().build())
    for (const [method, path] of [
      ['post', 'app-portal-access'],
      ['post', 'send'],
      ['get', 'messages/{messageId}/attempts'],
      ['get', 'initialization-status'],
      ['post', 'initialize'],
      ['get', 'callback/tests/{testId}'],
    ] as const) {
      const operation = paths['/webhooks/organizations/{organizationId}/' + path][method]
      const params = operation.parameters.filter((param) => 'in' in param && param.in === 'path')
      const names = ['organizationId', ...Array.from(path.matchAll(/{(\w+)}/g), (match) => match[1])]
      expect(params).toMatchObject(names.map((name) => ({ name, required: true, schema: { type: 'string' } })))
    }
  })

  it('exposes webhook availability without publishing the Svix token or provider URL', async () => {
    const config = await (await apiFetch((await app.getUrl()) + '/config')).json()
    expect(config).toMatchObject({ webhooksEnabled: true })
    expect(JSON.stringify(config)).not.toContain('test-token')
    expect(JSON.stringify(config)).not.toContain(provider)
    expect(svixFetch).not.toHaveBeenCalled()
  })

  it('treats a whitespace-only Svix token as unconfigured at startup', () => {
    jest.replaceProperty(process, 'env', { ...process.env, SVIX_AUTH_TOKEN: '   ' })
    jest.isolateModules(() => {
      const { configuration } = require('../../config/configuration') as typeof import('../../config/configuration')
      expect(configuration.webhook.authToken).toBeFalsy()
    })
  })

  it.each([
    ['member session', 'member', session, 403],
    ['admin session without ownership', 'member', session, 403, SystemRole.ADMIN],
    ['owner session', 'owner', session, 201],
    ['admin owner session', 'owner', session, 201, SystemRole.ADMIN],
    ['member key without permissions', 'member', 'empty', 403],
    ['owner key without permissions', 'owner', 'empty', 403],
    ['volume reader', 'owner', 'volumes', 403],
    ['explicit webhook key', 'owner', 'webhooks', 201],
    ['key for another organization', 'owner', 'foreign', 403],
    ['key after member removal', null, 'webhooks', 403],
    ['system administrator key', null, 'admin', 201],
  ] as const)(
    'checks the callback API and compatibility access for %s',
    async (_name, membership, token, status, systemRole = SystemRole.USER) => {
      member = membership
      role = systemRole
      const headers = { authorization: 'Bearer ' + token }
      const url = baseUrl + organization.id
      const allowed = status === 201
      for (const [method, suffix, success] of [
        ['GET', '', 200],
        ['PUT', '', 200],
        ['DELETE', '', 204],
        ['POST', '/test', 202],
        ['GET', '/tests/' + organization.id, 200],
        ['GET', '/signing-secret', 200],
        ['GET', '/messages', 200],
      ] as const) {
        const response = await apiFetch(url + '/callback' + suffix, {
          method,
          headers: { ...headers, 'content-type': 'application/json' },
          body: method === 'PUT' ? JSON.stringify({ url: callback.url }) : undefined,
        })
        expect(response.status).toBe(allowed ? success : 403)
        if (allowed && (method === 'GET' || method === 'PUT'))
          expect(response.headers.get('cache-control')).toBe('no-store')
      }
      for (const operation of Object.values(callbacks)) expect(operation).toHaveBeenCalledTimes(allowed ? 1 : 0)
      const response = await apiFetch(url + '/app-portal-access', { method: 'POST', headers })
      svixFetch.mockResolvedValueOnce(
        Response.json({
          ...application,
          id: 'app_existing',
          createdAt: '2026-01-01T00:00:00Z',
          updatedAt: '2026-02-01T00:00:00Z',
        }),
      )
      const legacy = await apiFetch(url + '/initialization-status', { headers })
      expect(response.status).toBe(token === 'admin' ? 201 : 403)
      expect(legacy.status).toBe(allowed ? 200 : 403)
      expect(svixFetch).toHaveBeenCalledTimes(token === 'admin' ? 2 : allowed ? 1 : 0)
    },
  )

  it('rejects an unauthenticated portal request', async () => {
    expect((await fetchHttp(baseUrl + organization.id + '/app-portal-access', { method: 'POST' })).status).toBe(401)
    expect(svixFetch).not.toHaveBeenCalled()
  })

  it.each([session, 'webhooks'])(
    'does not issue portal credentials for an organization credential %s',
    async (token) => {
      const response = await apiFetch(baseUrl + organization.id + '/app-portal-access', {
        method: 'POST',
        headers: { authorization: 'Bearer ' + token },
      })
      expect(response.status).toBe(403)
      expect(svixFetch).not.toHaveBeenCalled()
    },
  )

  it('gives a system administrator key only the selected portal capabilities with the default expiry', async () => {
    const response = await apiFetch(baseUrl + organization.id.toUpperCase() + '/app-portal-access', {
      method: 'POST',
      headers: adminHeaders,
    })
    expect(await response.json()).toEqual(portal)
    expect(svixFetch).toHaveBeenCalledTimes(1)
    expect(svixRequest()).toEqual({
      method: 'POST',
      url: provider + '/api/v1/auth/app-portal-access/' + organization.id,
      body: { application, capabilities: ['ViewBase', 'ManageEndpoint', 'CreateAttempts'] },
    })
  })

  it('sends the first event before any portal visit and reuses the same application UID', async () => {
    const payload = { id: 'box-1' }
    await service.sendWebhook(organization.id, 'box.created', payload, 'event-1')
    await service.sendWebhook(organization.id, 'box.state.updated', payload, 'event-2')
    expect(svixFetch).toHaveBeenCalledTimes(2)
    expect(svixRequest()).toEqual({
      method: 'POST',
      url: provider + '/api/v1/app/' + organization.id + '/msg',
      body: { application, eventType: 'box.created', payload, eventId: 'event-1' },
    })
    expect(svixRequest(1).body).toEqual({ application, eventType: 'box.state.updated', payload, eventId: 'event-2' })
  })

  it('resolves the real application ID and timestamps for existing SDK clients', async () => {
    const times = { createdAt: '2026-01-01T00:00:00.000Z', updatedAt: '2026-02-01T00:00:00.000Z' }
    svixFetch.mockResolvedValueOnce(Response.json({ ...application, ...times, id: 'app_existing' }))
    const response = await apiFetch(baseUrl + organization.id + '/initialization-status')
    expect(response.status).toBe(200)
    expect(await response.json()).toEqual({
      organizationId: organization.id,
      svixApplicationId: 'app_existing',
      lastError: null,
      retryCount: 0,
      ...times,
    })
    expect(svixRequest()).toEqual({
      method: 'POST',
      url: provider + '/api/v1/app?get_if_exists=true',
      body: application,
    })
  })

  it('uses the UID as the application name if the organization name contains only control characters', async () => {
    findOne.mockReturnValueOnce({ ...organization, name: '\t\n' })
    await service.sendWebhook(organization.id, 'box.created', {})
    expect(svixRequest().body.application).toEqual({ uid: organization.id, name: organization.id })
  })

  it('keeps the admin initialization call idempotent for older clients', async () => {
    role = SystemRole.ADMIN
    for (let attempt = 0; attempt < 2; attempt++) {
      svixFetch.mockResolvedValueOnce(Response.json({ ...application, id: 'app_existing' }))
      const response = await apiFetch(baseUrl + organization.id + '/initialize', { method: 'POST' })
      expect(response.status).toBe(201)
      expect(svixRequest(attempt)).toEqual({
        method: 'POST',
        url: provider + '/api/v1/app?get_if_exists=true',
        body: application,
      })
    }
  })

  it('keeps manual sends and initialization admin-only and denies portal access to nonmembers', async () => {
    expect((await apiFetch(baseUrl + organization.id + '/send', { method: 'POST' })).status).toBe(403)
    expect((await apiFetch(baseUrl + organization.id + '/initialize', { method: 'POST' })).status).toBe(403)
    member = null
    expect((await apiFetch(baseUrl + organization.id + '/app-portal-access', { method: 'POST' })).status).toBe(403)
    expect(svixFetch).not.toHaveBeenCalled()
  })

  it('skips unassigned pool boxes, unowned volumes and deleted organizations', async () => {
    for (const id of [BOX_WARM_POOL_UNASSIGNED_ORGANIZATION, undefined, 'missing']) {
      await service.sendWebhook(id, 'box.created', {})
    }
    expect(findOne).toHaveBeenCalledTimes(1)
    expect(findOne).toHaveBeenCalledWith('missing', true)
    expect(svixFetch).not.toHaveBeenCalled()
  })

  it('opens the portal if a concurrent request created the same application first', async () => {
    svixFetch.mockResolvedValueOnce(Response.json({}, { status: 409 }))
    const response = await apiFetch(baseUrl + organization.id + '/app-portal-access', {
      method: 'POST',
      headers: adminHeaders,
    })
    expect(await response.json()).toEqual(portal)
    expect(svixFetch).toHaveBeenCalledTimes(2)
    expect(svixRequest(1)).toEqual(svixRequest())
  })

  it('retries a concurrent application creation conflict only once', async () => {
    svixFetch.mockImplementation(async () => Response.json({}, { status: 409 }))
    await expect(service.sendWebhook(organization.id, 'box.created', {}, 'event-1')).rejects.toMatchObject({
      code: 409,
    })
    expect(svixFetch).toHaveBeenCalledTimes(2)
    expect(svixRequest(1)).toEqual(svixRequest())
  })

  it('propagates provider errors without retrying unrelated client failures', async () => {
    svixFetch.mockResolvedValueOnce(Response.json({}, { status: 403 }))
    await expect(service.sendWebhook(organization.id, 'box.created', {})).rejects.toMatchObject({ code: 403 })
    expect(svixFetch).toHaveBeenCalledTimes(1)
  })

  describe('without a Svix token', () => {
    let disabled: INestApplication
    let url: string

    beforeAll(async () => {
      disabled = await createApp()
      url = await disabled.getUrl()
    })
    afterAll(async () => disabled?.close())

    it('reports that webhooks are off and skips event delivery', async () => {
      const webhooks = disabled.get(WebhookService)
      expect(webhooks.isEnabled()).toBe(false)
      expect(() => webhooks.getCallbackClient()).toThrow('Webhooks are disabled on this deployment.')
      await webhooks.sendWebhook(organization.id, 'box.created', {})
      expect(findOne).not.toHaveBeenCalled()
      expect(await (await apiFetch(url + '/config')).json()).toMatchObject({ webhooksEnabled: false })
      expect(svixFetch).not.toHaveBeenCalled()
    })

    it('rejects unauthorized callers before resolving disabled deployment status', async () => {
      member = 'member'
      const path = url + '/webhooks/organizations/' + organization.id
      expect((await apiFetch(path + '/callback')).status).toBe(403)
      expect((await apiFetch(path + '/app-portal-access', { method: 'POST' })).status).toBe(403)
      expect((await apiFetch(path + '/initialization-status')).status).toBe(403)
      expect(svixFetch).not.toHaveBeenCalled()
    })

    it('reports the unavailable portal to a system administrator key', async () => {
      const path = url + '/webhooks/organizations/' + organization.id
      const response = await apiFetch(path + '/app-portal-access', { method: 'POST', headers: adminHeaders })
      expect(response.status).toBe(503)
      expect(await response.json()).toMatchObject({ code: 'webhooks_disabled' })
      expect((await apiFetch(path + '/initialization-status')).status).toBe(404)
      expect(svixFetch).not.toHaveBeenCalled()
    })

    it.each([
      ['POST', '/initialize'],
      ['GET', '/messages/msg_1/attempts'],
    ])('reports unavailable for admin %s %s without Svix', async (method, endpoint) => {
      role = SystemRole.ADMIN
      const path = url + '/webhooks/organizations/' + organization.id
      expect((await apiFetch(path + endpoint, { method })).status).toBe(503)
      expect(svixFetch).not.toHaveBeenCalled()
    })
  })
})
