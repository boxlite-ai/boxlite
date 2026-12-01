/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { INestApplication } from '@nestjs/common'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { Test } from '@nestjs/testing'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { OrgSecretRetirementService } from '../box/services/org-secret-retirement.service'
import { SecretServerClient } from '../box/services/secret-server-client'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { OrganizationService } from '../organization/services/organization.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { BoxliteSecretController } from './boxlite-secret.controller'

describe('/api/v1/secrets', () => {
  let app: INestApplication
  let permissions: string[]
  const store = { createOrganizationSecret: jest.fn(), listOrganizationSecrets: jest.fn() }
  const retirements = { remove: jest.fn() }
  let organizationId: string
  const input = {
    name: 'openai',
    value: 'synthetic',
    hosts: ['upstream.example'],
    headers: { Authorization: 'Bearer {value}' },
  }
  beforeAll(async () => {
    const module = await Test.createTestingModule({
      controllers: [BoxliteSecretController],
      providers: [
        { provide: OrgSecretRetirementService, useValue: retirements },
        { provide: SecretServerClient, useValue: store },
        {
          provide: OrganizationService,
          useValue: { findOne: async (id: string) => ({ id }), assertOrganizationIsNotSuspended: jest.fn() },
        },
        { provide: OrganizationUserService, useValue: { findOneCached: async () => ({ role: 'owner' }) } },
        { provide: getRedisConnectionToken(), useValue: { get: async () => null, set: async () => 'OK' } },
      ],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate(ctx) {
          ctx.switchToHttp().getRequest().user = {
            userId: 'creator',
            role: 'user',
            organizationId,
            apiKey: { organizationId, permissions },
          }
          return true
        },
      })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    app = module.createNestApplication()
    app.setGlobalPrefix('api')
    await app.listen(0, '127.0.0.1')
  })
  beforeEach(() => {
    organizationId = 'org-a'
    jest.clearAllMocks()
  })
  afterAll(async () => app?.close())
  async function create(body: unknown) {
    return fetch((await app.getUrl()) + '/api/v1/secrets', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(body),
    })
  }
  it('derives the organization and creator from identity and enforces the key scope', async () => {
    permissions = ['write:boxes']
    expect((await create(input)).status).toBe(403)
    expect(store.createOrganizationSecret).not.toHaveBeenCalled()
    permissions = ['write:secrets']
    expect((await create({ ...input, organization_id: 'org-b' })).status).toBe(400)
    expect(store.createOrganizationSecret).not.toHaveBeenCalled()
    const identity = { id: '1dd00103-6203-450a-86cc-ab12456eca34', name: input.name }
    store.createOrganizationSecret.mockResolvedValue(identity)
    const response = await create(input)
    expect(response.status).toBe(201)
    expect(await response.json()).toEqual(identity)
    expect(store.createOrganizationSecret).toHaveBeenCalledWith('org-a', 'creator', input)
  })

  it('paginates secret identities and binds the token to the authenticated organization', async () => {
    const url = (await app.getUrl()) + '/api/v1/secrets'
    permissions = ['write:secrets']
    expect((await fetch(url)).status).toBe(403)
    expect(store.listOrganizationSecrets).not.toHaveBeenCalled()
    permissions = ['read:secrets']
    const one = { id: '10000000-0000-4000-8000-000000000001', name: 'first' }
    const two = { id: '20000000-0000-4000-8000-000000000002', name: 'second' }
    store.listOrganizationSecrets.mockResolvedValueOnce([one, two]).mockResolvedValueOnce([two])
    const first = await fetch(url + '?pageSize=1')
    expect(first.status).toBe(200)
    expect(first.headers.get('cache-control')).toBe('no-store')
    const page = await first.json()
    expect(page).toEqual({ secrets: [one], next_page_token: expect.any(String) })
    const next = url + '?pageSize=1&pageToken=' + encodeURIComponent(page.next_page_token)
    expect(await (await fetch(next)).json()).toEqual({ secrets: [two] })
    expect(store.listOrganizationSecrets.mock.calls).toEqual([
      ['org-a', undefined, 2],
      ['org-a', one.id, 2],
    ])
    organizationId = 'org-b'
    expect((await fetch(next)).status).toBe(400)
    for (const query of ['pageSize=0', 'pageSize=1001', 'pageToken=x', 'organization_id=org-a']) {
      expect((await fetch(url + '?' + query)).status).toBe(400)
    }
    expect(store.listOrganizationSecrets).toHaveBeenCalledTimes(2)
  })

  it('requires write permission and a UUID for deletion', async () => {
    const url = (await app.getUrl()) + '/api/v1/secrets/'
    const id = '1dd00103-6203-450a-86cc-ab12456eca34'
    permissions = ['read:secrets']
    expect((await fetch(url + id, { method: 'DELETE' })).status).toBe(403)
    permissions = ['write:secrets']
    expect((await fetch(url + 'openai', { method: 'DELETE' })).status).toBe(400)
    expect(retirements.remove).not.toHaveBeenCalled()
    const response = await fetch(url + id, { method: 'DELETE' })
    expect(response.status).toBe(204)
    expect(await response.text()).toBe('')
    expect(retirements.remove).toHaveBeenCalledWith('org-a', id)
  })
})
