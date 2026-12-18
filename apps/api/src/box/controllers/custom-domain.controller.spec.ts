/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { INestApplication } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { randomUUID } from 'node:crypto'
import passport from 'passport'
import { McpDelegation, MCP_DELEGATION_HEADER } from '../../auth/mcp-delegation'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { OrganizationService } from '../../organization/services/organization.service'
import { OrganizationUserService } from '../../organization/services/organization-user.service'
import { SystemRole } from '../../user/enums/system-role.enum'
import { CustomDomainService } from '../services/custom-domain.service'
import { CustomDomainController } from './custom-domain.controller'

describe('Custom domain HTTP permissions', () => {
  const org = randomUUID()
  const id = randomUUID()
  const delegation = new McpDelegation()
  let app: INestApplication
  let url: string
  let appEnabled = true
  const domains = {
    list: jest.fn(),
    create: jest.fn(),
    get: jest.fn(),
    verify: jest.fn(),
    prepare: jest.fn(),
    advance: jest.fn(),
    delete: jest.fn(),
  }
  beforeAll(async () => {
    // Exercise CombinedAuthGuard's real delegation strategy. No fallback credentials are configured.
    for (const strategy of ['api-key', 'jwt']) {
      passport.use(strategy, {
        authenticate() {
          this.fail()
        },
      } as passport.Strategy)
    }
    const mod = await Test.createTestingModule({
      controllers: [CustomDomainController],
      providers: [
        { provide: CustomDomainService, useValue: domains },
        {
          provide: OrganizationService,
          useValue: {
            findOne: async () => ({ id: org, appHostingPermissions: appEnabled ? ['write:apps', 'read:apps'] : [] }),
          },
        },
        {
          provide: OrganizationUserService,
          useValue: {
            findOneCached: async (_org: string, user: string) =>
              user === 'outsider'
                ? null
                : {
                    role: 'member',
                    assignedRoles: [{ permissions: [user] }],
                  },
          },
        },
        { provide: getRedisConnectionToken(), useValue: {} },
      ],
    })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    app = mod.createNestApplication()
    await app.listen(0, '127.0.0.1')
    url = (await app.getUrl()) + '/organizations/' + org + '/custom-domains'
  })
  afterAll(async () => {
    await app?.close()
    passport.unuse('api-key')
    passport.unuse('jwt')
  })
  beforeEach(() => {
    jest.clearAllMocks()
  })

  async function request(permission: string, method: string, path: string) {
    const nonce = delegation.issue({ userId: permission, role: SystemRole.USER, email: 'member@example.test' })
    const res = await fetch(url + path, { method, headers: { [MCP_DELEGATION_HEADER]: nonce } })
    await res.text()
    return res.status
  }

  it('rejects missing credentials, nonmembers, readers and machine identities before dispatch', async () => {
    expect((await fetch(url)).status).toBe(401)
    expect(await request('outsider', 'GET', '')).toBe(403)
    expect(await request('read:boxes', 'GET', '')).toBe(403)
    const nonce = delegation.issue({ role: 'proxy' })
    expect((await fetch(url, { headers: { [MCP_DELEGATION_HEADER]: nonce } })).status).toBe(403)
    expect(domains.list).not.toHaveBeenCalled()
  })

  it('rejects malformed configuration IDs before service dispatch', async () => {
    expect(await request('write:apps', 'GET', '/not-a-uuid')).toBe(400)
    expect(domains.get).not.toHaveBeenCalled()
  })

  it.each([
    ['GET', '', 200],
    ['POST', '', 201],
    ['GET', '/' + id, 200],
    ['POST', '/' + id + '/verify', 202],
    ['POST', '/' + id + '/prepare', 202],
    ['POST', '/' + id + '/advance', 202],
    ['DELETE', '/' + id, 204],
  ] as const)('%s %s accepts either writer and denies read-only access', async (method, path, success) => {
    expect(await request('read:apps', method, path)).toBe(403)
    expect(await request('write:boxes', method, path)).toBe(success)
    expect(await request('write:apps', method, path)).toBe(success)
    if (path.endsWith('/verify')) expect(domains.verify).toHaveBeenCalledWith(org, id)
    if (method === 'DELETE') {
      expect(domains.delete).toHaveBeenCalledWith(org, id, { app: false, box: true })
      expect(domains.delete).toHaveBeenCalledWith(org, id, { app: true, box: false })
    }
  })
  it('honors organization restrictions on App writes', async () => {
    appEnabled = false
    try {
      expect(await request('write:apps', 'POST', '')).toBe(403)
      expect(await request('write:boxes', 'POST', '')).toBe(201)
    } finally {
      appEnabled = true
    }
  })
})
