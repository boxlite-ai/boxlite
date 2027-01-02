/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { billingAdmission } from '../services/billing-admission'
import type { ExecutionContext, INestApplication } from '@nestjs/common'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { Test } from '@nestjs/testing'
import { SwaggerModule } from '@nestjs/swagger'
import type { AddressInfo } from 'net'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { OrganizationService } from '../../organization/services/organization.service'
import { OrganizationUserService } from '../../organization/services/organization-user.service'
import { BoxAccessGuard } from '../guards/box-access.guard'
import { BoxDto } from '../dto/box.dto'
import { Box } from '../entities/box.entity'
import { ProxyGuard } from '../guards/proxy.guard'
import { RegionBoxAccessGuard } from '../guards/region-box-access.guard'
import { RunnerService } from '../services/runner.service'
import { BoxService } from '../services/box.service'
import { AttachTicketService } from '../services/attach-ticket.service'
import { BoxStateWaiterService } from '../services/box-state-waiter.service'
import { BoxController } from './box.controller'
import { getOpenApiConfig } from '../../openapi.config'

// The real OrganizationResourceActionGuard runs here: it is the class-level
// guard the activity renewal has to get past, so overriding it would test
// nothing. Only the authentication step is stubbed, to mint the context
// ApiKeyStrategy builds for PROXY_API_KEY.
describe('BoxController access to details and activity', () => {
  let app: INestApplication | undefined
  let boxService: {
    updateLastActivityAt: jest.Mock
    findOneByIdOrName: jest.Mock
    getRegionId: jest.Mock
    getOrganizationId: jest.Mock
    toBoxDto: jest.Mock
    toBoxDtoWithExitCode: jest.Mock
  }

  async function startApp(user: Record<string, unknown>): Promise<void> {
    boxService = {
      updateLastActivityAt: jest.fn().mockResolvedValue(undefined),
      findOneByIdOrName: jest
        .fn()
        .mockResolvedValue({ id: 'box-1', organizationId: 'org-1', autoStop: 60, autoDelete: 0 }),
      // RegionBoxAccessGuard admits a region proxy only for a box in its own
      // region, so the box under test has to live in the region the context names.
      getRegionId: jest.fn().mockResolvedValue('region-1'),
      getOrganizationId: jest.fn().mockResolvedValue('org-1'),
      toBoxDto: jest.fn().mockResolvedValue({ id: 'box-1' }),
      toBoxDtoWithExitCode: jest.fn(async (box: Box) => BoxDto.fromBox(box, { exitCode: 0 })),
    }

    const moduleRef = await Test.createTestingModule({
      controllers: [BoxController],
      providers: [
        BoxAccessGuard,
        ProxyGuard,
        RegionBoxAccessGuard,
        { provide: RunnerService, useValue: {} },
        { provide: AttachTicketService, useValue: {} },
        { provide: BoxStateWaiterService, useValue: {} },
        { provide: BoxService, useValue: boxService },
        { provide: OrganizationService, useValue: { findOne: jest.fn().mockResolvedValue({ id: 'org-1' }) } },
        {
          provide: OrganizationUserService,
          useValue: {
            findOneCached: jest.fn().mockResolvedValue({
              userId: 'user-1',
              organizationId: 'org-1',
              role: 'owner',
            }),
          },
        },
        {
          provide: getRedisConnectionToken(),
          useValue: {
            get: jest.fn().mockResolvedValue(null),
            set: jest.fn().mockResolvedValue('OK'),
          },
        },
      ],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate: (context: ExecutionContext) => {
          context.switchToHttp().getRequest().user = user
          return true
        },
      })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()

    app = moduleRef.createNestApplication()
    app.setGlobalPrefix('api')
    await app.listen(0, '127.0.0.1')
  }

  afterEach(async () => {
    await app?.close()
    app = undefined
  })

  function request(path: string, method: string, headers?: Record<string, string>): Promise<Response> {
    const address = app!.getHttpServer().address() as AddressInfo
    return fetch(`http://127.0.0.1:${address.port}/api${path}`, { method, headers })
  }

  it.each([undefined, { organizationId: 'org-1', userId: 'user-1', permissions: [] }])(
    'scopes saved startup arguments to the owning organization with apiKey %j',
    async (apiKey) => {
      const user = { role: 'user', userId: 'user-1', organizationId: 'org-1', apiKey }
      await startApp(user)
      const box = Object.assign(new Box('us', 'worker'), {
        id: 'box-1',
        organizationId: 'org-1',
        runnerId: 'runner-1',
        entrypoint: ['/bin/sh'],
        cmd: ['-c', 'exec ./start.sh', ''],
      })
      boxService.findOneByIdOrName.mockResolvedValue(box)
      const detail = await request('/box/box-1', 'GET')
      expect(detail.status).toBe(200)
      expect(await detail.json()).toMatchObject({
        entrypoint: ['/bin/sh'],
        cmd: ['-c', 'exec ./start.sh', ''],
        exitCode: 0,
      })

      const shared = BoxDto.fromBox(box)
      expect(shared).not.toHaveProperty('entrypoint')
      expect(shared).not.toHaveProperty('cmd')
      boxService.getOrganizationId.mockResolvedValue('org-2')
      expect((await request('/box/box-1', 'GET')).status).toBe(404)
    },
  )

  it.each([undefined, 'org-1'])('omits startup arguments for a runner with organization %s', async (organizationId) => {
    await startApp({ role: 'runner', runnerId: 'runner-1', organizationId })
    boxService.findOneByIdOrName.mockResolvedValue(
      Object.assign(new Box('us'), {
        runnerId: 'runner-1',
        organizationId: 'org-1',
        entrypoint: ['node'],
        cmd: ['server.js'],
      }),
    )
    const response = await request('/box/box-1', 'GET')
    expect(response.status).toBe(200)
    const detail = await response.json()
    expect(detail).not.toHaveProperty('entrypoint')
    expect(detail).not.toHaveProperty('cmd')
  })

  it.each([
    [{ entrypoint: null }, { entrypoint: [], cmd: [] }],
    [
      { entrypoint: [], cmd: ['echo', 'hello world'] },
      { entrypoint: [], cmd: ['echo', 'hello world'] },
    ],
    [{ entrypoint: ['node'], cmd: [false] }, { entrypoint: ['node'] }],
    [{ entrypoint: 'bad', cmd: [] }, { cmd: [] }],
  ])('reports each startup override independently for %j', async (stored, expected) => {
    await startApp({ role: 'user', userId: 'user-1', organizationId: 'org-1' })
    boxService.findOneByIdOrName.mockResolvedValue(Object.assign(new Box('us'), { organizationId: 'org-1' }, stored))
    const response = await request('/box/box-1', 'GET')
    expect(response.status).toBe(200)
    const { entrypoint, cmd } = await response.json()
    expect({ entrypoint, cmd }).toEqual(expected)
  })

  it('checks a tenant heartbeat against the resolved owner and its idle policy', async () => {
    await startApp({ role: 'user', userId: 'user-1', organizationId: 'org-1' })
    billingAdmission.replace(['org-1'])
    try {
      const renew = () =>
        request('/box/box-1/last-activity', 'POST', {
          'X-BoxLite-Owner-Organization': 'different',
          'X-BoxLite-Activity-Extends-Lifetime': 'false',
        })
      const denial = await renew()
      expect(denial.status).toBe(403)
      expect(await denial.json()).toMatchObject({ code: 'insufficient_balance' })
      expect(boxService.updateLastActivityAt).not.toHaveBeenCalled()
      boxService.findOneByIdOrName.mockResolvedValue({
        id: 'box-1',
        organizationId: 'org-1',
        autoStop: 0,
        autoDelete: 0,
      })
      expect((await renew()).status).toBe(201)
      expect(boxService.updateLastActivityAt).toHaveBeenCalledTimes(1)
    } finally {
      billingAdmission.replace([])
    }
  })

  // The proxy authenticates with PROXY_API_KEY, which ApiKeyStrategy maps to a
  // bare `{ role: 'proxy' }` context — no organizationId, no organization user.
  it('accepts the activity renewal, which declares ProxyGuard', async () => {
    await startApp({ role: 'proxy' })

    const response = await request('/box/box-1/last-activity', 'POST')

    expect(response.status).toBe(201)
    expect(boxService.updateLastActivityAt).toHaveBeenCalledWith('box-1', expect.any(Date))
  })

  it('accepts the renewal from a region proxy, which declares RegionBoxAccessGuard', async () => {
    await startApp({ role: 'region-proxy', regionId: 'region-1' })

    const response = await request('/box/box-1/last-activity', 'POST')

    expect(response.status).toBe(201)
    expect(boxService.updateLastActivityAt).toHaveBeenCalledWith('box-1', expect.any(Date))
  })

  it('checks the owner reported by the proxy only for activity that extends a Box lifetime', async () => {
    await startApp({ role: 'proxy' })
    const renew = (owner: string, extendsLifetime: string) =>
      request('/box/box-1/last-activity', 'POST', {
        'X-BoxLite-Owner-Organization': owner,
        'X-BoxLite-Activity-Extends-Lifetime': extendsLifetime,
      })
    billingAdmission.replace(['org-1'])
    try {
      const denied = await renew('org-1', 'true')
      expect(denied.status).toBe(403)
      expect(await denied.json()).toMatchObject({ code: 'insufficient_balance' })
      expect(boxService.updateLastActivityAt).not.toHaveBeenCalled()
      expect((await renew('org-1', 'false')).status).toBe(201)
      expect((await renew('org-2', 'true')).status).toBe(201)
      expect(boxService.updateLastActivityAt).toHaveBeenCalledTimes(2)
    } finally {
      billingAdmission.replace([])
    }
  })

  it.each(['proxy', 'region-proxy'])('only accepts the browser marker from the preview proxy: %s', async (role) => {
    await startApp({ role, regionId: 'region-1' })
    const response = await request('/box/box-1/last-activity', 'POST', { 'X-BoxLite-Preview-Open': '1' })
    expect(response.status).toBe(201)
    expect(boxService.updateLastActivityAt.mock.calls[0]).toEqual(
      role === 'proxy' ? ['box-1', expect.any(Date), true] : ['box-1', expect.any(Date)],
    )
  })

  it('accepts a member heartbeat but ignores its forged preview marker', async () => {
    await startApp({ role: 'user', userId: 'user-1', organizationId: 'org-1' })
    const response = await request('/box/box-1/last-activity', 'POST', { 'X-BoxLite-Preview-Open': '1' })
    expect(response.status).toBe(201)
    expect(boxService.findOneByIdOrName).toHaveBeenCalledWith('box-1', 'org-1')
    expect(boxService.updateLastActivityAt.mock.calls).toEqual([['box-1', expect.any(Date)]])
  })

  it('keeps the internal browser marker out of the public heartbeat contract', async () => {
    await startApp({ role: 'proxy' })
    const document = SwaggerModule.createDocument(app!, getOpenApiConfig('http://localhost'))
    const parameters = document.paths['/api/box/{boxId}/last-activity']?.post?.parameters
    expect(parameters).toEqual([
      expect.objectContaining({ in: 'header', name: 'X-BoxLite-Organization-ID', required: false }),
      expect.objectContaining({ in: 'path', name: 'boxId', required: true }),
    ])
  })

  // The exemption is opt-in per route. `getBox` declares only BoxAccessGuard,
  // whose proxy branch admits any proxy context for any box, so the
  // organization guard must stay in front of it.
  it('still rejects a route that declares no proxy guard', async () => {
    await startApp({ role: 'proxy' })

    const response = await request('/box/box-1', 'GET')

    expect(response.status).toBe(403)
    expect(boxService.findOneByIdOrName).not.toHaveBeenCalled()
  })
})
