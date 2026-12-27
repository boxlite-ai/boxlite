/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { INestApplication } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { ApiKey } from '../../api-key/api-key.entity'
import { McpDelegation, MCP_DELEGATION_HEADER } from '../../auth/mcp-delegation'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { AuthContext } from '../../common/interfaces/auth-context.interface'
import { OrganizationResourcePermission as Permission } from '../../organization/enums/organization-resource-permission.enum'
import { OrganizationService } from '../../organization/services/organization.service'
import { OrganizationUserService } from '../../organization/services/organization-user.service'
import { SystemRole } from '../../user/enums/system-role.enum'
import { BoxService } from '../services/box.service'
import { BoxSecretBindingsController } from './box-secret-bindings.controller'

describe('GET /box/:boxId/secret-bindings', () => {
  const id = 'Box123456789'
  const organizationId = 'org-a'
  const caller = { role: SystemRole.USER, userId: 'user', email: 'user@example.test', organizationId }
  const delegation = new McpDelegation()
  const findOneByIdOrName = jest.fn()
  const findOne = jest.fn()
  const findMembership = jest.fn()
  const findOneCached = jest.fn()
  const inline = {
    name: 'service',
    hosts: ['one.example', 'two.example'],
    headers: { Authorization: 'private-template {value}', 'X-Key': '{value}' },
    value: 'private-value',
    placeholder: 'private-placeholder',
  }
  const saved = {
    name: 'service',
    hosts: ['three.example'],
    headers: { 'X-Service': '{value}' },
    secretId: 'private-reference',
  }
  const box = { id, organizationId, state: 'stopped', secrets: [inline, saved] }
  let app: INestApplication
  let url: string

  beforeAll(async () => {
    const module = await Test.createTestingModule({
      controllers: [BoxSecretBindingsController],
      providers: [
        { provide: BoxService, useValue: { findOneByIdOrName } },
        {
          provide: OrganizationService,
          useValue: {
            findOne,
            assertOrganizationIsNotSuspended: OrganizationService.prototype.assertOrganizationIsNotSuspended,
          },
        },
        { provide: OrganizationUserService, useValue: { findOne: findMembership, findOneCached } },
        { provide: getRedisConnectionToken(), useValue: {} },
      ],
    })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    app = module.createNestApplication()
    await app.listen(0, '127.0.0.1')
    url = await app.getUrl()
  })

  afterAll(async () => app?.close())
  beforeEach(() => {
    jest.clearAllMocks()
    findOne.mockResolvedValue({ id: organizationId })
    const reader = { role: 'member', assignedRoles: [{ permissions: [Permission.READ_SECRETS] }] }
    findMembership.mockResolvedValue(reader)
    findOneCached.mockResolvedValue(reader)
    findOneByIdOrName.mockResolvedValue(box)
  })

  async function read(auth: AuthContext = caller, boxId = id) {
    const response = await fetch(url + '/box/' + boxId + '/secret-bindings', {
      headers: { [MCP_DELEGATION_HEADER]: delegation.issue(auth) },
    })
    const text = await response.text()
    for (const sentinel of [inline.value, inline.placeholder, inline.headers.Authorization, saved.secretId]) {
      expect(text).not.toContain(sentinel)
    }
    return { status: response.status, cache: response.headers.get('cache-control'), body: JSON.parse(text) }
  }

  it('returns only routing fields for each stopped Box binding, including duplicate names', async () => {
    expect(await read()).toEqual({
      status: 200,
      cache: 'private, no-store',
      body: [
        { name: 'service', hosts: ['one.example', 'two.example'], headerNames: ['Authorization', 'X-Key'] },
        { name: 'service', hosts: ['three.example'], headerNames: ['X-Service'] },
      ],
    })
    expect(findOneByIdOrName).toHaveBeenCalledWith(id, organizationId, false, undefined, false, 'id')
  })

  it('distinguishes no bindings from older bindings without routing rules', async () => {
    findOneByIdOrName.mockResolvedValueOnce({ ...box, secrets: [] })
    expect(await read()).toMatchObject({ status: 200, body: [] })
    findOneByIdOrName.mockResolvedValueOnce({
      ...box,
      secrets: [{ name: 'legacy' }, { name: 'empty', hosts: [], headers: {} }],
    })
    expect((await read()).body).toEqual([
      { name: 'legacy', hosts: [], headerNames: [] },
      { name: 'empty', hosts: [], headerNames: [] },
    ])
  })

  it.each([
    { secrets: null },
    { secrets: [null] },
    { secrets: [inline, saved, { name: { value: inline.value } }] },
    { secrets: [inline, saved, { name: 'bad', hosts: [saved] }] },
    { secrets: [inline, saved, { name: 'bad', headers: [inline] }] },
    { secrets: [inline, saved, { name: 'bad', headers: { Authorization: saved } }] },
  ])('fails the entire read safely for malformed stored data %#', async (stored) => {
    findOneByIdOrName.mockResolvedValueOnce({ ...box, ...stored })
    const result = await read()
    expect(result.status).toBe(503)
    expect(JSON.stringify(result.body)).not.toContain('one.example')
  })

  it.each([
    ['read permission is revoked', { role: 'member', assignedRoles: [{ permissions: [Permission.WRITE_SECRETS] }] }],
    ['the member is removed', null],
  ] as const)('denies stale cached access when %s', async (_, membership) => {
    expect((await read()).status).toBe(200)
    findMembership.mockResolvedValue(membership)
    expect((await read()).status).toBe(403)
    expect(findMembership).toHaveBeenLastCalledWith(organizationId, caller.userId)
    expect(findOneByIdOrName).toHaveBeenCalledTimes(1)
  })

  it('denies machines, missing organizations and suspended organizations before lookup', async () => {
    expect((await read({ ...caller, role: 'runner' })).status).toBe(403)
    expect((await read({ ...caller, role: 'proxy' })).status).toBe(403)
    expect((await read({ ...caller, organizationId: undefined })).status).toBe(403)
    findOne.mockResolvedValueOnce({ id: 'org-b' })
    expect((await read()).status).toBe(403)
    findOne.mockResolvedValue({ id: organizationId, suspended: true })
    expect((await read()).status).toBe(403)
    expect(findOneByIdOrName).not.toHaveBeenCalled()
  })

  it.each([SystemRole.USER, SystemRole.ADMIN])(
    'scopes %s API keys to the organization and read grant',
    async (role) => {
      findMembership.mockResolvedValue({ role: 'owner' })
      const apiKey = Object.assign(new ApiKey(), {
        organizationId,
        userId: caller.userId,
        permissions: [Permission.READ_SECRETS],
      })
      expect((await read({ ...caller, role, apiKey })).status).toBe(200)
      expect((await read({ ...caller, role, apiKey: { ...apiKey, organizationId: 'org-b' } })).status).toBe(403)
      expect((await read({ ...caller, role, apiKey: { ...apiKey, permissions: [] } })).status).toBe(403)
      expect(findOneByIdOrName).toHaveBeenCalledTimes(1)
    },
  )

  it('allows an administrator only for the selected organization and exact Box ID', async () => {
    const admin = { ...caller, role: SystemRole.ADMIN }
    findMembership.mockResolvedValue(null)
    expect((await read(admin)).status).toBe(200)
    findOneByIdOrName.mockResolvedValueOnce({ ...box, organizationId: 'org-b' })
    expect((await read(admin)).status).toBe(404)
    findOneByIdOrName.mockResolvedValueOnce({ ...box, id: 'Box000000000' })
    expect((await read(admin)).status).toBe(404)
    expect((await read(admin, 'named-box')).status).toBe(404)
  })
})
