/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

jest.mock('uuid', () => ({ v4: jest.fn(() => 'mock-uuid'), validate: jest.fn(() => true) }))

import { ValidationPipe, type INestApplication } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import type { AddressInfo } from 'net'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { Context } from '../common/context/context'
import { OrganizationMemberRole } from '../organization/enums/organization-member-role.enum'
import { OrganizationResourcePermission as Permission } from '../organization/enums/organization-resource-permission.enum'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { OrganizationService } from '../organization/services/organization.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { SystemRole } from '../user/enums/system-role.enum'
import { ApiKeyController } from './api-key.controller'
import { ApiKeyService } from './api-key.service'
import { ApiKeysApi } from '@boxlite-ai/api-client'

describe('API key authorization', () => {
  const webhook = Permission.WRITE_WEBHOOKS
  const explicit = [webhook, Permission.READ_PROXIES, Permission.WRITE_PROXIES, Permission.DELETE_PROXIES]
  const defaults = Object.values(Permission).filter((scope) => !explicit.includes(scope))
  let app: INestApplication
  let principal: Record<string, unknown>
  let organizationPermissions: Permission[]
  let membership: { role: OrganizationMemberRole; assignedRoles: { permissions: Permission[] }[] }
  const createApiKey = jest.fn(async (_org: string, _user: string, name: string, permissions: Permission[]) => ({
    apiKey: { name, permissions, createdAt: new Date(), keyPrefix: 'blk_test', keySuffix: '123' },
    value: 'test-key',
  }))
  const deleteApiKey = jest.fn(async () => undefined)

  beforeAll(async () => {
    const moduleRef = await Test.createTestingModule({
      controllers: [ApiKeyController],
      providers: [
        OrganizationResourceActionGuard,
        { provide: ApiKeyService, useValue: { createApiKey, deleteApiKey } },
        {
          provide: OrganizationService,
          useValue: { findOne: async (id: string) => ({ id, appHostingPermissions: organizationPermissions }) },
        },
        {
          provide: OrganizationUserService,
          useValue: {
            findOneCached: async (organizationId: string) => (organizationId === 'org-1' ? membership : null),
            findOne: async (organizationId: string) => (organizationId === 'org-1' ? membership : null),
          },
        },
        { provide: getRedisConnectionToken(), useValue: { get: async () => null, set: async () => 'OK' } },
      ],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate: (context: any) => {
          context.switchToHttp().getRequest().user = { ...principal }
          return true
        },
      })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    app = moduleRef.createNestApplication()
    app.useGlobalPipes(new ValidationPipe({ transform: true }))
    await app.listen(0)
  })

  afterAll(async () => app?.close())

  beforeEach(() => {
    jest.clearAllMocks()
    organizationPermissions = [Permission.READ_APPS, Permission.WRITE_APPS, Permission.DELETE_APPS]
    membership = { role: OrganizationMemberRole.OWNER, assignedRoles: [] }
    principal = {
      userId: 'owner-1',
      organizationId: 'org-1',
      role: SystemRole.USER,
      apiKey: {
        organizationId: 'org-1',
        name: 'calling-key',
        keyHash: 'a'.repeat(64),
        permissions: [Permission.WRITE_BOXES],
      },
    }
  })

  async function create(permissions?: Permission[] | null, proxyPermissions?: Permission[] | null) {
    const address = app.getHttpServer().address() as AddressInfo
    return fetch(`http://127.0.0.1:${address.port}/api-keys`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ name: 'delegated-key', permissions, proxyPermissions }),
    })
  }

  it('caps both explicit and default grants at the current organization permissions', async () => {
    delete principal.apiKey
    organizationPermissions = []
    expect((await create([Permission.WRITE_BOXES, Permission.READ_APPS])).status).toBe(403)
    expect(createApiKey).not.toHaveBeenCalled()
    expect((await create()).status).toBe(201)
    expect(createApiKey.mock.calls[0][3]).toEqual(defaults.filter((scope) => !scope.endsWith(':apps')))
    organizationPermissions = [Permission.READ_APPS]
    expect((await create([Permission.READ_APPS])).status).toBe(201)
    expect((await create([Permission.WRITE_APPS])).status).toBe(403)
  })

  it.each([SystemRole.USER, SystemRole.ADMIN])(
    'requires an owner session to grant webhook access as %s',
    async (role) => {
      principal.role = role
      delete principal.apiKey
      membership = { role: OrganizationMemberRole.MEMBER, assignedRoles: [{ permissions: [webhook] }] }
      expect((await create([webhook])).status).toBe(403)
      expect(createApiKey).not.toHaveBeenCalled()

      membership = { role: OrganizationMemberRole.OWNER, assignedRoles: [] }
      expect((await create([webhook])).status).toBe(201)
      expect(createApiKey.mock.calls[0][3]).toEqual([webhook])
    },
  )

  it.each([SystemRole.USER, SystemRole.ADMIN])('refuses webhook re-delegation by a %s key', async (role) => {
    principal.role = role
    principal.apiKey = { organizationId: 'org-1', permissions: [webhook, Permission.WRITE_BOXES] }
    expect((await create([Permission.WRITE_BOXES, webhook])).status).toBe(403)
    expect(createApiKey).not.toHaveBeenCalled()
  })

  it('preserves an empty request from an owner session', async () => {
    delete principal.apiKey
    expect((await create([])).status).toBe(201)
    expect(createApiKey.mock.calls[0][3]).toEqual([])
  })

  it('excludes webhook management from implicit owner grants', async () => {
    delete principal.apiKey

    expect((await create()).status).toBe(201)
    expect(createApiKey).toHaveBeenCalledWith(
      'org-1',
      'owner-1',
      'delegated-key',
      defaults,
      Context.user({ userId: 'owner-1', authMethod: 'jwt' }),
      undefined,
      undefined,
      undefined,
    )
  })

  it('excludes webhook management from implicit grants by a full-permission key', async () => {
    principal.apiKey = { organizationId: 'org-1', keyHash: 'b'.repeat(64), permissions: Object.values(Permission) }

    expect((await create()).status).toBe(201)
    expect(createApiKey).toHaveBeenCalledWith(
      'org-1',
      'owner-1',
      'delegated-key',
      defaults,
      Context.user({ userId: 'owner-1', authMethod: 'api_key' }),
      undefined,
      undefined,
      { keyHash: 'b'.repeat(64) },
    )
  })

  it('does not let an existing restricted key obtain all permissions by omission', async () => {
    expect((await create()).status).toBe(403)
    expect(createApiKey).not.toHaveBeenCalled()
  })

  it('does not let a restricted JWT member obtain all permissions by omission', async () => {
    delete principal.apiKey
    membership = { role: OrganizationMemberRole.MEMBER, assignedRoles: [{ permissions: [Permission.WRITE_APPS] }] }

    expect((await create()).status).toBe(403)
    expect(createApiKey).not.toHaveBeenCalled()
  })

  it('rejects null permissions instead of treating them as omitted', async () => {
    delete principal.apiKey

    expect((await create(null)).status).toBe(400)
    expect(createApiKey).not.toHaveBeenCalled()
  })

  it('preserves explicit SDK permissions and defaults an omitted SDK field over HTTP', async () => {
    delete principal.apiKey
    const address = app.getHttpServer().address() as AddressInfo
    const client = new ApiKeysApi(undefined, `http://127.0.0.1:${address.port}`)

    await client.createApiKey({ name: 'explicit-client-key', permissions: [Permission.READ_APPS] })
    expect(createApiKey).toHaveBeenLastCalledWith(
      'org-1',
      'owner-1',
      'explicit-client-key',
      [Permission.READ_APPS],
      Context.user({ userId: 'owner-1', authMethod: 'jwt' }),
      undefined,
      undefined,
      undefined,
    )
    await client.createApiKey({ name: 'default-client-key' })
    expect(createApiKey).toHaveBeenLastCalledWith(
      'org-1',
      'owner-1',
      'default-client-key',
      defaults,
      Context.user({ userId: 'owner-1', authMethod: 'jwt' }),
      undefined,
      undefined,
      undefined,
    )
  })

  it('preserves explicit webhook access over the SDK HTTP boundary', async () => {
    delete principal.apiKey
    const address = app.getHttpServer().address() as AddressInfo
    const client = new ApiKeysApi(undefined, `http://127.0.0.1:${address.port}`)
    const response = await client.createApiKey({ name: 'portal', permissions: ['write:webhooks'] })
    expect(response.data.permissions).toEqual([webhook])
    expect(createApiKey.mock.calls[0][3]).toEqual([webhook])
  })

  it.each([SystemRole.USER, SystemRole.ADMIN])(
    'refuses scope expansion by a %s key before persistence',
    async (role) => {
      principal.role = role

      expect((await create([Permission.DELETE_BOXES])).status).toBe(403)
      expect(createApiKey).not.toHaveBeenCalled()
    },
  )

  it('refuses expansion by an empty key', async () => {
    principal.apiKey = { organizationId: 'org-1', permissions: [] }

    expect((await create([Permission.WRITE_BOXES])).status).toBe(403)
    expect(createApiKey).not.toHaveBeenCalled()
  })

  it('refuses expansion by a legacy key with no permissions array', async () => {
    principal.apiKey = { organizationId: 'org-1' }

    expect((await create([Permission.WRITE_BOXES])).status).toBe(403)
    expect(createApiKey).not.toHaveBeenCalled()
  })

  it.each([{ permissions: [] }, { permissions: [Permission.WRITE_BOXES] }])(
    'allows a permission subset $permissions',
    async ({ permissions }) => {
      expect((await create(permissions)).status).toBe(201)
      expect(createApiKey).toHaveBeenCalledWith(
        'org-1',
        'owner-1',
        'delegated-key',
        permissions,
        Context.user({ userId: 'owner-1', authMethod: 'api_key' }),
        undefined,
        undefined,
        { keyHash: 'a'.repeat(64) },
      )
    },
  )

  it('preserves owner JWT grants', async () => {
    delete principal.apiKey

    expect((await create([Permission.DELETE_BOXES])).status).toBe(201)
  })

  it('still bounds a member by assigned role permissions', async () => {
    membership.role = OrganizationMemberRole.MEMBER

    expect((await create([Permission.WRITE_BOXES])).status).toBe(403)
    expect(createApiKey).not.toHaveBeenCalled()
  })

  it('allows a member grant only when both the key and assigned role hold it', async () => {
    membership = {
      role: OrganizationMemberRole.MEMBER,
      assignedRoles: [{ permissions: [Permission.WRITE_BOXES] }],
    }

    expect((await create([Permission.WRITE_BOXES])).status).toBe(201)
  })

  it('checks proxy delegation and keeps the existing permissions response stable', async () => {
    const permissions = [Permission.WRITE_BOXES]
    const proxyPermissions = [Permission.WRITE_PROXIES, Permission.READ_PROXIES]
    expect((await create(permissions, proxyPermissions)).status).toBe(403)
    expect(createApiKey).not.toHaveBeenCalled()

    principal.apiKey = { organizationId: 'org-1', permissions: [...permissions, ...proxyPermissions] }
    const response = await create(permissions, proxyPermissions)
    expect(response.status).toBe(201)
    expect(await response.json()).toMatchObject({ permissions, proxyPermissions })
    expect(createApiKey.mock.calls[0][3]).toEqual([...permissions, ...proxyPermissions])
    expect(await (await create(permissions)).json()).not.toHaveProperty('proxyPermissions')
  })

  it('rejects null and permissions from the wrong field', async () => {
    expect((await create([], null)).status).toBe(400)
    expect((await create([], [Permission.WRITE_BOXES])).status).toBe(400)
    expect((await create([Permission.WRITE_PROXIES])).status).toBe(400)
    expect((await create([Permission.READ_PROXIES])).status).toBe(400)
    expect(createApiKey).not.toHaveBeenCalled()
  })

  describe.each(['/api-keys/target-key', '/api-keys/owner-1/target-key'])('revocation through %s', (path) => {
    async function revoke(target = path) {
      const address = app.getHttpServer().address() as AddressInfo
      return fetch(`http://127.0.0.1:${address.port}${target}`, { method: 'DELETE' })
    }

    it.each([SystemRole.USER, SystemRole.ADMIN])(
      'refuses read-only, empty, legacy and box-only %s keys before deletion',
      async (role) => {
        principal.role = role
        for (const permissions of [undefined, [], [Permission.READ_MEMBERS], [Permission.WRITE_BOXES]]) {
          principal.apiKey = { organizationId: 'org-1', permissions }

          expect((await revoke()).status).toBe(403)
          expect(deleteApiKey).not.toHaveBeenCalled()
        }
      },
    )

    it.each([SystemRole.USER, SystemRole.ADMIN])('allows a member-write %s key', async (role) => {
      principal.role = role
      principal.apiKey = { organizationId: 'org-1', permissions: [Permission.WRITE_MEMBERS] }

      expect((await revoke()).status).toBe(204)
      expect(deleteApiKey).toHaveBeenCalledWith('org-1', 'owner-1', 'target-key')
    })

    it('requires member write even to revoke the calling key', async () => {
      const selfPath = path.replace('target-key', 'calling-key')
      principal.apiKey = { organizationId: 'org-1', name: 'calling-key', permissions: [Permission.READ_MEMBERS] }

      expect((await revoke(selfPath)).status).toBe(403)
      expect(deleteApiKey).not.toHaveBeenCalled()

      principal.apiKey = { organizationId: 'org-1', name: 'calling-key', permissions: [Permission.WRITE_MEMBERS] }
      expect((await revoke(selfPath)).status).toBe(204)
      expect(deleteApiKey).toHaveBeenCalledWith('org-1', 'owner-1', 'calling-key')
    })

    it.each([OrganizationMemberRole.OWNER, OrganizationMemberRole.MEMBER])(
      'preserves %s JWT revocation of their own keys',
      async (role) => {
        membership.role = role
        delete principal.apiKey

        expect((await revoke()).status).toBe(204)
        expect(deleteApiKey).toHaveBeenCalledWith('org-1', 'owner-1', 'target-key')
      },
    )

    it('preserves member key revocation within their own account when scoped', async () => {
      membership.role = OrganizationMemberRole.MEMBER
      principal.apiKey = { organizationId: 'org-1', permissions: [Permission.WRITE_MEMBERS] }

      expect((await revoke()).status).toBe(204)
      expect(deleteApiKey).toHaveBeenCalledWith('org-1', 'owner-1', 'target-key')
    })

    it('refuses a key without membership in its organization', async () => {
      principal.organizationId = 'org-2'
      principal.apiKey = { organizationId: 'org-2', permissions: [Permission.WRITE_MEMBERS] }

      expect((await revoke()).status).toBe(403)
      expect(deleteApiKey).not.toHaveBeenCalled()
    })

    it('refuses a read-only owner key deleting another user key', async () => {
      principal.apiKey = { organizationId: 'org-1', permissions: [Permission.READ_MEMBERS] }

      expect((await revoke('/api-keys/other-user/target-key')).status).toBe(403)
      expect(deleteApiKey).not.toHaveBeenCalled()
    })

    it.each([false, true])('retains member target-user isolation (JWT: %s)', async (jwt) => {
      membership.role = OrganizationMemberRole.MEMBER
      principal.apiKey = { organizationId: 'org-1', permissions: [Permission.WRITE_MEMBERS] }
      if (jwt) delete principal.apiKey

      expect((await revoke('/api-keys/other-user/target-key')).status).toBe(403)
      expect(deleteApiKey).not.toHaveBeenCalled()
    })

    it.each([false, true])('allows owner revocation of another user key (JWT: %s)', async (jwt) => {
      principal.apiKey = { organizationId: 'org-1', permissions: [Permission.WRITE_MEMBERS] }
      if (jwt) delete principal.apiKey

      expect((await revoke('/api-keys/other-user/target-key')).status).toBe(204)
      expect(deleteApiKey).toHaveBeenCalledWith('org-1', 'other-user', 'target-key')
    })
  })
})
