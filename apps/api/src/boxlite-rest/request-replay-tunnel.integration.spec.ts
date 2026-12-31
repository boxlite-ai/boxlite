/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID, createHash } from 'node:crypto'
import { setTimeout as delay } from 'node:timers/promises'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { ExecutionContext, INestApplication } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import type { Request } from 'express'
import Redis from 'ioredis'
import { DataSource } from 'typeorm'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { MCP_DELEGATION_HEADER, McpDelegation } from '../auth/mcp-delegation'
import { Box } from '../box/entities/box.entity'
import { BoxLastActivity } from '../box/entities/box-last-activity.entity'
import { BoxMigration } from '../box/entities/box-migration.entity'
import { Tunnel } from '../box/entities/tunnel.entity'
import { BoxState } from '../box/enums/box-state.enum'
import { BoxDesiredState } from '../box/enums/box-desired-state.enum'
import { BoxRepository } from '../box/repositories/box.repository'
import { BoxService } from '../box/services/box.service'
import { TunnelService } from '../box/services/tunnel.service'
import { CustomNamingStrategy } from '../common/utils/naming-strategy.util'
import { OrganizationService } from '../organization/services/organization.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { BoxliteBoxController } from './boxlite-box.controller'
import { BoxliteProxyController } from './boxlite-proxy.controller'
import { BoxRequestReplayService } from './box-request-replay.service'
import { RequestReplayInterceptor } from './request-replay.interceptor'
import { replayIdentity } from './request-replay-policy'

jest.mock('http-proxy-middleware', () =>
  process.getBuiltinModule('node:module').createRequire(__filename)('http-proxy-middleware'),
)

const withStores = process.env.DB_HOST && process.env.REDIS_HOST ? describe : describe.skip

withStores('Public tunnel management over HTTP, Postgres and Redis', () => {
  const schema = 'tunnels_' + randomUUID().replaceAll('-', '')
  const organizationId = randomUUID()
  const caller = {
    userId: randomUUID(),
    email: 'writer@example.test',
    role: 'user',
    organizationId,
    apiKey: { organizationId, permissions: ['write:boxes'] },
  }
  const delegation = new McpDelegation()
  let db: DataSource
  let ownsSchema = false
  let redis: Redis
  let app: INestApplication
  let boxes: BoxService
  let tunnels: TunnelService
  let base: string
  let target: Box
  let member = true

  beforeAll(async () => {
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema,
      entities: [Box, BoxLastActivity, BoxMigration, Tunnel],
      namingStrategy: new CustomNamingStrategy(),
      entitySkipConstructor: true,
      cache: true,
      extra: { options: `-c search_path=${schema},public` },
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    ownsSchema = true
    await db.synchronize()
    redis = new Redis({
      host: process.env.REDIS_HOST,
      port: Number(process.env.REDIS_PORT || 6379),
      username: process.env.REDIS_USERNAME || undefined,
      password: process.env.REDIS_PASSWORD || undefined,
    })
    await redis.ping()
    boxes = Object.assign(Object.create(BoxService.prototype), {
      boxRepository: new BoxRepository(
        db,
        { emit: jest.fn() } as never,
        { invalidateAndWait: async () => undefined } as never,
      ),
      updateLastActivityAt: jest.fn().mockResolvedValue(undefined),
      configService: { getOrThrow: (key: string) => (key === 'proxy.domain' ? 'fallback.test' : 'https') },
      regionService: {
        findOne: async (region: string) => (region === 'eu' ? { proxyUrl: 'https://proxy.eu.test' } : null),
      },
    })
    tunnels = new TunnelService(db.getRepository(Tunnel), redis)
    const module = await Test.createTestingModule({
      controllers: [BoxliteBoxController, BoxliteProxyController],
      providers: [
        RequestReplayInterceptor,
        BoxRequestReplayService,
        { provide: getRedisConnectionToken(), useValue: redis },
        { provide: BoxService, useValue: boxes },
        { provide: TunnelService, useValue: tunnels },
        { provide: OrganizationService, useValue: { findOne: async () => ({ id: organizationId }) } },
        {
          provide: OrganizationUserService,
          useValue: { findOneCached: async () => (member ? { role: 'member' } : null) },
        },
      ],
    })
      .useMocker(() => ({}))
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate: (context: ExecutionContext) => {
          const req = context.switchToHttp().getRequest<Request>()
          if (!req.headers.authorization) return new CombinedAuthGuard().canActivate(context)
          req.user = caller
          return true
        },
      })
      .compile()
    app = module.createNestApplication()
    app.setGlobalPrefix('api')
    app.useGlobalInterceptors(app.get(RequestReplayInterceptor))
    await app.listen(0, '127.0.0.1')
    base = await app.getUrl()
  })

  afterAll(async () => {
    await app?.close()
    if (redis) {
      const keys = await redis.keys(`replay:${organizationId}:*`)
      if (keys.length) await redis.del(...keys)
      await redis.quit()
    }
    if (ownsSchema) await db.query(`DROP SCHEMA "${schema}" CASCADE`)
    if (db?.isInitialized) await db.destroy()
  })

  async function createBox(name = 'test-' + randomUUID().slice(0, 8)) {
    const box = Object.assign(new Box('eu', name), {
      organizationId,
      osUser: 'boxlite',
      runnerId: randomUUID(),
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      inboundEnabled: true,
      autoResume: false,
    })
    await db.getRepository(Box).insert(box)
    return box
  }
  beforeEach(async () => {
    member = true
    jest.clearAllMocks()
    target = await createBox()
  })
  afterEach(() => {
    jest.restoreAllMocks()
  })

  type Method = 'PUT' | 'GET' | 'POST' | 'DELETE'
  function send(
    method: Method,
    {
      mcp = true,
      key = '',
      port = 3000,
      id = target.id,
      body = method === 'PUT' ? { mode: 'enabled' } : method === 'POST' ? { isPublic: true } : undefined,
    }: { mcp?: boolean; key?: string; port?: number; id?: string; body?: unknown } = {},
  ) {
    const path = method === 'PUT' ? 'inbound' : `tunnel?port=${port}`
    return fetch(`${base}/api/v1/boxes/${id}/network/${path}`, {
      method,
      headers: {
        [MCP_DELEGATION_HEADER]: mcp ? delegation.issue(caller as never) : 'spoofed',
        ...(!mcp && { authorization: 'Bearer direct' }),
        ...(key && { 'Idempotency-Key': key }),
        ...(body && { 'Content-Type': 'application/json' }),
      },
      body: JSON.stringify(body),
    })
  }
  const change = (data: Partial<Box>) => db.getRepository(Box).update(target.id, data)
  const current = () => db.getRepository(Box).findOneByOrFail({ id: target.id })
  const row = () => db.getRepository(Tunnel).findOneByOrFail({ boxId: target.id, port: 3000 })

  it('reads only the regional URI, even when stopped, without touching activity', async () => {
    expect((await send('GET')).status).toBe(404)
    await change({ inboundEnabled: false })
    expect((await send('PUT')).status).toBe(200)
    const uri = `https://3000-d-${Buffer.from(target.id).toString('hex')}.proxy.eu.test`
    const publish = await send('POST')
    expect(publish.status).toBe(200)
    expect(await publish.json()).toMatchObject({ uri, isPublic: true })
    await change({ state: BoxState.STOPPED })
    const read = await send('GET')
    expect(read.headers.get('cache-control')).toBe('no-store')
    expect(await read.json()).toEqual({ uri })
    expect((await current()).state).toBe(BoxState.STOPPED)
    expect(boxes.updateLastActivityAt).toHaveBeenCalledTimes(1)
    expect((await send('DELETE')).status).toBe(204)
    expect((await send('GET')).status).toBe(404)
  })

  it.each([1, 65535])('accepts boundary port %i', async (port) => {
    for (const [method, status] of [
      ['POST', 200],
      ['GET', 200],
      ['DELETE', 204],
    ] as const)
      expect((await send(method, { port })).status).toBe(status)
  })
  it.each([0, 65536, 1.5])('rejects port %s', async (port) => {
    for (const method of ['POST', 'GET', 'DELETE'] as const) expect((await send(method, { port })).status).toBe(400)
    expect(await db.getRepository(Tunnel).countBy({ boxId: target.id })).toBe(0)
  })

  it('requires explicit publication and never delegates disable or private mode', async () => {
    for (const body of [{}, { mode: 'disabled' }]) expect((await send('PUT', { body })).status).toBe(400)
    for (const body of [{}, { isPublic: false }]) expect((await send('POST', { body })).status).toBe(400)
    expect((await current()).inboundEnabled).toBe(true)
    expect(await db.getRepository(Tunnel).countBy({ boxId: target.id })).toBe(0)
  })

  it.each([
    [BoxState.ARCHIVED, true],
    [BoxState.STOPPED, false],
  ] as const)('refuses to restore other exposures on %s with autoResume=%s', async (state, autoResume) => {
    await tunnels.prepare(target.id, 8080)
    await change({ state, autoResume, inboundEnabled: false })
    expect((await send('PUT')).status).toBe(409)
    expect((await current()).inboundEnabled).toBe(false)
    expect((await send('GET', { port: 8080 })).status).toBe(404)
  })
  it('enables an eligible stopped Box, exposing the other port even on a private conflict', async () => {
    await tunnels.prepare(target.id, 8080)
    const privatePort = await send('POST', { mcp: false, id: target.name, body: { isPublic: false } })
    expect(privatePort.status).toBe(200)
    const { token } = await privatePort.json()
    const original = await row()
    await change({ state: BoxState.STOPPED, autoResume: true, inboundEnabled: false })
    expect((await send('GET', { port: 8080 })).status).toBe(404)
    expect((await send('PUT')).status).toBe(200)
    expect((await send('POST')).status).toBe(409)
    expect((await current()).inboundEnabled).toBe(true)
    expect((await send('GET', { port: 8080 })).status).toBe(200)
    const hidden = await send('GET')
    expect(hidden.status).toBe(404)
    expect(await hidden.text()).not.toMatch(/uri|token|blt_/i)
    const key = randomUUID()
    expect((await send('DELETE', { key })).status).toBe(204)
    expect((await send('DELETE', { key, mcp: false })).status).toBe(409)
    expect(await row()).toEqual(original)
    expect(await tunnels.isPublicAccessAllowed(target.id, 3000)).toBe(false)
    expect(await tunnels.access(target.id, 3000, token)).toMatchObject({
      isPublic: false,
      authGeneration: original.authGeneration,
    })
    expect((await send('DELETE', { mcp: false, id: target.name, key: randomUUID() })).status).toBe(204)
    expect((await row()).revokedAt).not.toBeNull()
    expect((await send('POST')).status).toBe(200)
    expect(await row()).toMatchObject({ accessMode: 'public', tokenHash: null, tokenMask: null })
  })

  it.each(['deleted', 'foreign'])('does not follow cached or reused %s IDs', async (cause) => {
    await boxes.findOneByIdOrName(target.id, organizationId)
    if (cause === 'deleted') await db.getRepository(Box).delete(target.id)
    else await change({ organizationId: randomUUID() })
    const other = await createBox(target.id)
    await tunnels.prepare(other.id, 3000)
    for (const method of ['GET', 'POST', 'DELETE', 'PUT'] as const) expect((await send(method)).status).toBe(404)
    expect(await tunnels.hasPublicDeclaration(other.id, organizationId, 3000)).toBe(true)
    expect(boxes.updateLastActivityAt).not.toHaveBeenCalled()
  })

  it.each([true, false])(
    'separates both fingerprints and replays only the original result (MCP first=%s)',
    async (mcp) => {
      const putKey = randomUUID()
      const deleteKey = randomUUID()
      await change({ inboundEnabled: false })
      expect((await send('PUT', { mcp, key: putKey })).status).toBe(200)
      expect((await current()).inboundEnabled).toBe(true)
      await change({ inboundEnabled: false })
      expect((await send('PUT', { mcp: !mcp, key: putKey })).status).toBe(409)
      expect(await (await send('PUT', { mcp, key: putKey })).json()).toEqual({ mode: 'enabled' })
      expect((await current()).inboundEnabled).toBe(false)
      await change({ inboundEnabled: true })
      await tunnels.prepare(target.id, 3000)
      expect((await send('DELETE', { mcp, key: deleteKey })).status).toBe(204)
      expect((await row()).revokedAt).not.toBeNull()
      expect((await send('POST')).status).toBe(200)
      const republished = await row()
      expect((await send('DELETE', { mcp: !mcp, key: deleteKey })).status).toBe(409)
      expect((await send('DELETE', { mcp, key: deleteKey })).status).toBe(204)
      expect(await row()).toEqual(republished)
      expect((await send('GET')).status).toBe(200)
    },
  )
  it.each([
    ['PUT', 'inbound', {}, { mode: 'enabled' }, '["PUT",{"boxId":"box"},{},{"mode":"enabled"}]'],
    ['DELETE', 'tunnel', { port: '3000' }, undefined, '["DELETE",{"boxId":"box"},{"port":"3000"},undefined]'],
  ] as const)(
    'preserves the direct %s key and fingerprint despite spoofed headers',
    (method, path, query, body, canonical) => {
      const req = {
        method,
        route: { path: `/api/v1/:prefix/boxes/:boxId/network/${path}` },
        params: { prefix: 'default', boxId: 'box' },
        query,
        body,
        headers: { [MCP_DELEGATION_HEADER]: 'mcp' },
        delegatedSource: 'mcp',
      } as unknown as Request
      expect(replayIdentity(req)).toEqual({
        operation: `${method} /api/v1/boxes/*/network/${path}`,
        fingerprint: 'v2:' + createHash('sha256').update(canonical).digest('hex'),
      })
    },
  )
  it('cannot infer publication failure from an eviction error', async () => {
    await change({ inboundEnabled: false })
    expect((await send('POST')).status).toBe(409)
    expect(await db.getRepository(Tunnel).countBy({ boxId: target.id })).toBe(0)
    await change({ inboundEnabled: true })
    jest.spyOn(redis, 'del').mockRejectedValueOnce(new Error('eviction unavailable'))
    expect((await send('POST')).status).toBe(500)
    expect((await send('GET')).status).toBe(200)
  })
  it.each([false, true])('cannot infer withdrawal from 404 with inbound off (committed=%s)', async (committed) => {
    await tunnels.prepare(target.id, 3000)
    await change({ inboundEnabled: false, state: BoxState.STOPPED })
    if (committed) jest.spyOn(redis, 'del').mockRejectedValueOnce(new Error('lost after SQL'))
    else jest.spyOn(tunnels, 'revoke').mockRejectedValueOnce(new Error('lost before SQL'))
    expect((await send('DELETE')).status).toBe(500)
    expect((await send('GET')).status).toBe(404)
    expect((await row()).revokedAt !== null).toBe(committed)
  })
  it('expires a stale proxy allowance three seconds after the late fill', async () => {
    await tunnels.prepare(target.id, 3000)
    const setex = redis.setex.bind(redis)
    let release!: () => void
    let paused!: () => void
    const gate = new Promise<void>((resolve) => {
      release = resolve
    })
    const started = new Promise<void>((resolve) => {
      paused = resolve
    })
    jest.spyOn(redis, 'setex').mockImplementationOnce(async (key, ttl, value) => {
      paused()
      await gate
      return setex(key, ttl, value)
    })
    const stale = tunnels.isPublicAccessAllowed(target.id, 3000)
    await started
    try {
      expect((await send('DELETE')).status).toBe(204)
      await delay(3050)
    } finally {
      release()
    }
    expect(await stale).toBe(true)
    expect(await tunnels.isPublicAccessAllowed(target.id, 3000)).toBe(true)
    expect((await send('GET')).status).toBe(404)
    await delay(3050)
    expect(await tunnels.isPublicAccessAllowed(target.id, 3000)).toBe(false)
  }, 15000)
})
