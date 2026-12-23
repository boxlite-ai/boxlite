/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { INestApplication, UnauthorizedException } from '@nestjs/common'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { PassportModule } from '@nestjs/passport'
import { Test } from '@nestjs/testing'
import Redis from 'ioredis'
import { randomUUID } from 'node:crypto'
import { EventEmitter } from 'node:events'
import { ApiKeyStrategy } from '../auth/api-key.strategy'
import { Box } from '../box/entities/box.entity'
import { BoxDesiredState } from '../box/enums/box-desired-state.enum'
import { BoxState } from '../box/enums/box-state.enum'
import { BoxService } from '../box/services/box.service'
import { BoxStateWaiterService } from '../box/services/box-state-waiter.service'
import { CheckpointRecoverService } from '../box/services/checkpoint-recover.service'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { OrganizationMemberRole } from '../organization/enums/organization-member-role.enum'
import { OrganizationResourcePermission as Permission } from '../organization/enums/organization-resource-permission.enum'
import { OrganizationService } from '../organization/services/organization.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { BoxUsageService } from '../usage/services/box-usage.service'
import { SystemRole } from '../user/enums/system-role.enum'
import { BoxliteBoxController } from './boxlite-box.controller'
import { BoxliteMeController } from './boxlite-me.controller'
import { BoxRequestReplayService } from './box-request-replay.service'
import { CommerceBoxLimitService } from './commerce-box-limit.service'
import { RequestReplayInterceptor } from './request-replay.interceptor'

jest.mock('http-proxy-middleware', () => ({ createProxyMiddleware: jest.fn() }))

describe('Hosted API key scope discovery and Box deletion', () => {
  const organizationId = randomUUID()
  const userId = 'scope-test-owner'
  const boxName = 'cleanup-target'
  const keyPermissions = new Map<string, Permission[]>([
    ['operations-key', [Permission.WRITE_BOXES]],
    ['delete-key', [Permission.DELETE_BOXES]],
  ])
  let app: INestApplication
  let replayRedis: Redis | undefined
  let replay: BoxRequestReplayService | undefined
  let base: string
  let box: Box
  const boxRepository = {
    // ID-only lifecycle lookups omit the organization; BoxService checks it on the returned Box.
    findOne: jest.fn(async ({ where }: { where: Partial<Pick<Box, 'id' | 'name' | 'organizationId'>> }) =>
      (where.organizationId === box.organizationId && (where.id === box.id || where.name === box.name)) ||
      (where.organizationId === undefined && where.id === box.id)
        ? box
        : null,
    ),
    findWithCheckpointState: async () => ({ box, checkpointState: null }),
    requestDestroy: async (target: Box) => Object.assign(target, Box.getSoftDeleteUpdate(target)),
  }

  beforeAll(async () => {
    const redis = {
      get: async () => null,
      set: async () => 'OK',
      setex: async () => 'OK',
    }
    const apiKeys = {
      async getApiKeyByValue(token: string) {
        const permissions = keyPermissions.get(token)
        if (!permissions) throw new UnauthorizedException()
        return { organizationId, userId, name: token, permissions }
      },
      updateLastUsedAt: async () => undefined,
    }
    const boxService = Object.assign(Object.create(BoxService.prototype), {
      boxRepository,
      eventEmitter: new EventEmitter(),
      boxActivityService: { getLastActivityAt: async () => null },
      imagePreparationService: { preparingImage: async () => new Set() },
      boxExitCodeService: { getExitCode: async () => undefined },
    })
    const module = await Test.createTestingModule({
      imports: [PassportModule.register({ session: false })],
      controllers: [BoxliteMeController, BoxliteBoxController],
      providers: [
        { provide: BoxService, useValue: boxService },
        { provide: BoxStateWaiterService, useValue: {} },
        { provide: CheckpointRecoverService, useValue: {} },
        { provide: CommerceBoxLimitService, useValue: {} },
        { provide: BoxUsageService, useValue: {} },
        { provide: getRedisConnectionToken(), useValue: redis },
        { provide: OrganizationService, useValue: { findOne: async (id: string) => ({ id }) } },
        {
          provide: OrganizationUserService,
          useValue: { findOneCached: async () => ({ organizationId, userId, role: OrganizationMemberRole.OWNER }) },
        },
        {
          provide: ApiKeyStrategy,
          useFactory: () =>
            new ApiKeyStrategy(
              redis as never,
              apiKeys as never,
              { findOne: async () => ({ id: userId, role: SystemRole.USER }) } as never,
              { get: () => undefined } as never,
              { findByApiKey: async () => null } as never,
              { findOneByProxyApiKey: async () => null } as never,
            ),
        },
      ],
    })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    app = module.createNestApplication({ logger: false })
    app.setGlobalPrefix('api')
    if (process.env.REDIS_HOST) {
      replayRedis = new Redis({
        host: process.env.REDIS_HOST,
        port: Number(process.env.REDIS_PORT || 6379),
        username: process.env.REDIS_USERNAME || undefined,
        password: process.env.REDIS_PASSWORD || undefined,
      })
      replay = new BoxRequestReplayService(replayRedis)
      app.useGlobalInterceptors(new RequestReplayInterceptor(replay))
    }
    await app.listen(0, '127.0.0.1')
    base = await app.getUrl()
  })

  afterAll(async () => {
    await app?.close()
    replay?.onModuleDestroy()
    if (replayRedis) {
      const keys = await replayRedis.keys(`replay:${organizationId}:*`)
      if (keys.length) await replayRedis.del(...keys)
      await replayRedis.quit()
    }
  })

  beforeEach(() => {
    box = Object.assign(new Box('us', boxName), {
      organizationId,
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STOPPED,
    })
    boxRepository.findOne.mockClear()
  })

  function request(path: string, token: string, method = 'GET') {
    return fetch(`${base}/api/v1/${path}`, { method, headers: { authorization: `Bearer ${token}` } })
  }

  const keyed = process.env.REDIS_HOST ? it : it.skip
  describe.each([
    ['POST', '/start', 'operations-key'],
    ['POST', '/stop', 'operations-key'],
    ['DELETE', '', 'delete-key'],
  ])('%s /boxes/:id%s', (method, suffix, token) => {
    keyed.each([
      ['lookup=', 400],
      ['lookup=invalid', 400],
      ['lookup=id&lookup=id', 400],
      ['lookup=id', 404],
    ] as const)('rechecks keyed %s rejections before dispatch', async (query, status) => {
      const headers = { authorization: `Bearer ${token}`, 'Idempotency-Key': randomUUID() }
      const send = (selector: string) => fetch(`${base}/api/v1/boxes/missing${suffix}?${selector}`, { method, headers })
      expect((await send(query)).status).toBe(status)
      expect((await send(query)).status).toBe(status)
      const changed = await send(query === 'lookup=id' ? '' : 'lookup=id')
      expect(changed.status).toBe(409)
      expect(await changed.json()).toMatchObject({ code: 'idempotency_request_mismatch' })
      expect(boxRepository.findOne).toHaveBeenCalledTimes(status === 400 ? 0 : 2)
      expect(box.desiredState).toBe(BoxDesiredState.STOPPED)
    })
  })

  it('refuses a matching name and malformed selectors before deleting', async () => {
    const path = `boxes/${boxName}`
    expect((await request(`${path}?lookup=id`, 'delete-key', 'DELETE')).status).toBe(404)
    for (const invalid of ['lookup=', 'lookup=name', 'lookup=id&lookup=id']) {
      expect((await request(`${path}?${invalid}`, 'delete-key', 'DELETE')).status).toBe(400)
    }
    expect(box.desiredState).toBe(BoxDesiredState.STOPPED)
  })

  it.each(['start', 'stop'] as const)('dispatches %s only for an owned ID in strict mode', async (action) => {
    const service = app.get(BoxService)
    const result = action === 'start' ? { state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED } : {}
    const call = jest.spyOn(service, action).mockResolvedValue(Object.assign(box, result))
    try {
      const send = (target: string) => request(`boxes/${target}/${action}?lookup=id`, 'operations-key', 'POST')
      expect((await send(boxName)).status).toBe(404)
      expect((await request(`boxes/${box.id}/${action}?lookup=no`, 'operations-key', 'POST')).status).toBe(400)
      expect(call).not.toHaveBeenCalled()
      expect((await send(box.id)).status).toBe(201)
      expect(call.mock.calls.map(([id]) => id)).toEqual([box.id])
    } finally {
      call.mockRestore()
    }
  })

  it('checks grants before strict lookup and rejects foreign and destroyed IDs', async () => {
    const path = `boxes/${box.id}?lookup=id`
    expect((await request(path, 'operations-key', 'DELETE')).status).toBe(403)
    expect(boxRepository.findOne).not.toHaveBeenCalled()
    box.organizationId = 'other'
    expect((await request(path, 'delete-key', 'DELETE')).status).toBe(404)
    box.organizationId = organizationId
    box.state = BoxState.DESTROYED
    expect((await request(path, 'delete-key', 'DELETE')).status).toBe(404)
    expect(box.desiredState).toBe(BoxDesiredState.STOPPED)
  })

  it.each(['id', 'name'])('deletes by strict ID or by an unqualified name (%s)', async (mode) => {
    const target = mode === 'name' ? boxName : `${box.id}?lookup=id`
    expect((await request(`boxes/${target}`, 'delete-key', 'DELETE')).status).toBe(204)
    expect(box.desiredState).toBe(BoxDesiredState.DESTROYED)
  })

  it('reports only operation scopes and forbids deleting an existing or unknown Box', async () => {
    const token = 'operations-key'
    const principal = await request('me', token)
    expect(principal.status).toBe(200)
    expect((await request(`boxes/${box.id}`, token)).status).toBe(200)
    boxRepository.findOne.mockClear()

    expect((await request(`boxes/${box.id}`, token, 'DELETE')).status).toBe(403)
    expect((await request('boxes/unknown-box', token, 'DELETE')).status).toBe(403)
    expect(boxRepository.findOne).not.toHaveBeenCalled()
    expect(box.desiredState).toBe(BoxDesiredState.STOPPED)
    expect((await principal.json()).scopes).toEqual(['box:read', 'box:write', 'box:exec', 'me:read'])
  })

  it('reports the granted delete scope and records destruction of an existing Box', async () => {
    const token = 'delete-key'
    const principal = await request('me', token)
    expect(principal.status).toBe(200)
    expect((await request(`boxes/${boxName}`, token)).status).toBe(200)

    expect((await request(`boxes/${box.id}`, token, 'DELETE')).status).toBe(204)
    expect(box.desiredState).toBe(BoxDesiredState.DESTROYED)
    expect(box.pending).toBe(true)
    expect((await request(`boxes/${boxName}`, token)).status).toBe(404)
    expect((await principal.json()).scopes).toEqual(['box:read', 'box:delete', 'me:read'])
  })

  it.each([
    [Permission.READ_IMAGES, 'image:read'],
    [Permission.WRITE_IMAGES, 'image:write'],
    [Permission.READ_VOLUMES, 'volume:read'],
    [Permission.WRITE_VOLUMES, 'volume:write'],
    [Permission.DELETE_VOLUMES, 'volume:delete'],
  ])('reports the scope for the individual grant %s', async (permission, scope) => {
    const token = 'resource-scope-key'
    keyPermissions.set(token, [permission])
    const principal = await request('me', token)
    expect(principal.status).toBe(200)
    expect((await principal.json()).scopes).toEqual(['box:read', scope, 'me:read'])
  })
})
