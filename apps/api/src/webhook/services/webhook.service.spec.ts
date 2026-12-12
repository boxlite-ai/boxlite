/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { ExecutionContext, INestApplication } from '@nestjs/common'
import { DocumentBuilder, SwaggerModule } from '@nestjs/swagger'
import { Test } from '@nestjs/testing'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../../box/constants/box.constants'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { TypedConfigService } from '../../config/typed-config.service'
import { OrganizationService } from '../../organization/services/organization.service'
import { OrganizationUserService } from '../../organization/services/organization-user.service'
import { SystemRole } from '../../user/enums/system-role.enum'
import { WebhookController } from '../controllers/webhook.controller'
import { BoxStateUpdatedWebhookDto } from '../dto/webhook-event-payloads.dto'
import { WebhookService } from './webhook.service'

describe('organization webhooks', () => {
  const organization = { id: 'baf4af52-fb4a-420d-96d1-d24092cc01ab', name: 'Example' }
  const application = { uid: organization.id, name: organization.name }
  const provider = 'https://svix.invalid'
  const portal = { token: 'portal-token', url: 'https://portal.invalid/' }
  const apiFetch = globalThis.fetch
  const svixFetch = jest.fn()
  const findOne = jest.fn((id: string) => (id?.toLowerCase() === organization.id ? organization : null))
  let app: INestApplication
  let service: WebhookService
  let baseUrl: string
  let member: boolean
  let role: SystemRole

  beforeAll(async () => {
    const module = await Test.createTestingModule({
      controllers: [WebhookController],
      providers: [
        WebhookService,
        { provide: OrganizationService, useValue: { findOne } },
        { provide: OrganizationUserService, useValue: { findOneCached: () => (member ? { role: 'member' } : null) } },
        { provide: getRedisConnectionToken(), useValue: { get: () => null, eval: () => 0 } },
        {
          provide: TypedConfigService,
          useValue: { get: (key: string) => (key === 'webhook.serverUrl' ? provider : 'test-token') },
        },
      ],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate(context: ExecutionContext) {
          context.switchToHttp().getRequest().user = { userId: 'member', role }
          return true
        },
      })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    app = module.createNestApplication()
    await app.listen(0, '127.0.0.1')
    service = app.get(WebhookService)
    baseUrl = (await app.getUrl()) + '/webhooks/organizations/'
  })

  beforeEach(() => {
    member = true
    role = SystemRole.USER
    findOne.mockClear()
    svixFetch.mockReset().mockImplementation(async () => Response.json(portal))
    jest.spyOn(globalThis, 'fetch').mockImplementation(svixFetch)
  })

  afterEach(() => jest.restoreAllMocks())
  afterAll(async () => app?.close())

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

  it('preserves the organization path parameter for generated clients', () => {
    const { paths } = SwaggerModule.createDocument(app, new DocumentBuilder().build())
    for (const [method, path] of [
      ['post', 'app-portal-access'],
      ['post', 'send'],
      ['get', 'messages/{messageId}/attempts'],
      ['get', 'initialization-status'],
      ['post', 'initialize'],
    ] as const) {
      const operation = paths['/webhooks/organizations/{organizationId}/' + path][method]
      expect(operation.parameters).toContainEqual(
        expect.objectContaining({ name: 'organizationId', in: 'path', required: true, schema: { type: 'string' } }),
      )
    }
  })

  it('lets a member open the portal on first use with the authorized organization UID', async () => {
    const response = await apiFetch(baseUrl + organization.id.toUpperCase() + '/app-portal-access', { method: 'POST' })
    expect(await response.json()).toEqual(portal)
    expect(svixFetch).toHaveBeenCalledTimes(1)
    expect(svixRequest()).toEqual({
      method: 'POST',
      url: provider + '/api/v1/auth/app-portal-access/' + organization.id,
      body: { application },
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
    member = false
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
    const response = await apiFetch(baseUrl + organization.id + '/app-portal-access', { method: 'POST' })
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

  it('does not provision or send when Svix is disabled', async () => {
    const disabled = new WebhookService({ get: () => undefined } as never, { findOne } as never)
    await disabled.onModuleInit()
    expect(disabled.isEnabled()).toBe(false)
    await disabled.sendWebhook(organization.id, 'box.created', {})
    expect(findOne).not.toHaveBeenCalled()
    expect(svixFetch).not.toHaveBeenCalled()
  })
})
