/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { INestApplication } from '@nestjs/common'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { Test } from '@nestjs/testing'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { SecretServerClient } from '../box/services/secret-server-client'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { OrganizationService } from '../organization/services/organization.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { BoxliteSecretController } from './boxlite-secret.controller'

describe('POST /api/v1/secrets', () => {
  let app: INestApplication
  let permissions: string[]
  const store = { createOrganizationSecret: jest.fn() }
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
            organizationId: 'org-a',
            apiKey: { organizationId: 'org-a', permissions },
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
})
