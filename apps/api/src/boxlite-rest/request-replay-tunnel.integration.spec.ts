/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID, createHash } from 'node:crypto'
import { createServer, Server } from 'node:http'
import type { AddressInfo } from 'node:net'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { parse } from 'yaml'
import { exportJWK, generateKeyPair, KeyLike, SignJWT } from 'jose'
import { DiscoveryModule } from '@nestjs/core'
import { MCP_STRATEGY } from '@rekog/mcp-nest'
import { ApiKeyStrategy } from '../auth/api-key.strategy'
import { JwtStrategy } from '../auth/jwt.strategy'
import { BoxDto } from '../box/dto/box.dto'
import { McpAuthMetadata, MCP_ROOT_ROUTES } from '../mcp/mcp-auth-metadata'
import { McpController, mcpStrategy } from '../mcp/mcp.controller'
import { useApiBodyParsers } from '../mcp/mcp-body'
import { McpDispatcher } from '../mcp/mcp-dispatcher'
import { McpTools } from '../mcp/mcp-tools'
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
import { Job } from '../box/entities/job.entity'
import { Tunnel } from '../box/entities/tunnel.entity'
import { BoxState } from '../box/enums/box-state.enum'
import { BoxDesiredState } from '../box/enums/box-desired-state.enum'
import { BoxRepository } from '../box/repositories/box.repository'
import { BoxService } from '../box/services/box.service'
import { BoxLookupCacheInvalidationService } from '../box/services/box-lookup-cache-invalidation.service'
import { TunnelService } from '../box/services/tunnel.service'
import { EXTENDED_OUTBOUND } from '../box/utils/extended-outbound'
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

withStores('Box network management over HTTP, Postgres and Redis', () => {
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
  let lookups: BoxLookupCacheInvalidationService
  let app: INestApplication
  let boxes: BoxService
  let tunnels: TunnelService
  let base: string
  let target: Box
  let member = true
  let writer = true
  const issuer = 'https://issuer.example.test/'
  const audience = 'https://api.example.test/mcp'
  let jwks: Server
  let runner: Server
  let capabilities: string[]
  let runnerReply: number | 'disconnect'
  const runnerRequests: { method?: string; path?: string; body: unknown }[] = []
  let signingKey: KeyLike
  let existingGrant: string
  function grant(scope = 'write:boxes', age = 0) {
    const now = Math.floor(Date.now() / 1000)
    return new SignJWT({ sub: caller.userId, iss: issuer, aud: audience, scope, iat: now - age, exp: now + 600 })
      .setProtectedHeader({ alg: 'RS256', kid: 'test' })
      .sign(signingKey)
  }

  beforeAll(async () => {
    const pair = await generateKeyPair('RS256')
    signingKey = pair.privateKey
    existingGrant = await grant('write:boxes', 3600)
    const jwk = { ...(await exportJWK(pair.publicKey)), kid: 'test', alg: 'RS256', use: 'sig' }
    jwks = createServer((_req, res) => {
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify({ keys: [jwk] }))
    })
    await new Promise<void>((resolve) => jwks.listen(0, '127.0.0.1', resolve))
    runner = createServer(async (req, res) => {
      let body = ''
      for await (const chunk of req) body += chunk
      runnerRequests.push({ method: req.method, path: req.url, body: JSON.parse(body) })
      if (runnerReply === 'disconnect') return res.destroy()
      res.writeHead(runnerReply).end()
    })
    await new Promise<void>((resolve) => runner.listen(0, '127.0.0.1', resolve))
    const jwt = new JwtStrategy(
      { issuer, audience: 'dashboard', jwksUri: `http://127.0.0.1:${(jwks.address() as AddressInfo).port}/jwks` },
      { findOne: async () => ({ id: caller.userId, email: caller.email, role: 'admin' }) } as never,
      { get: jest.fn(), getOrThrow: jest.fn() } as never,
      { recordFirstUse: async () => undefined } as never,
    )
    const redisOptions = {
      host: process.env.REDIS_HOST,
      port: Number(process.env.REDIS_PORT || 6379),
      username: process.env.REDIS_USERNAME || undefined,
      password: process.env.REDIS_PASSWORD || undefined,
    }
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema,
      entities: [Box, BoxLastActivity, BoxMigration, Tunnel, Job],
      namingStrategy: new CustomNamingStrategy(),
      entitySkipConstructor: true,
      cache: { type: 'ioredis', options: { ...redisOptions, keyPrefix: 'typeorm:' } },
      extra: { options: `-c search_path=${schema},public` },
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    ownsSchema = true
    await db.synchronize()
    redis = new Redis(redisOptions)
    await redis.ping()
    lookups = new BoxLookupCacheInvalidationService(db, redis)
    boxes = Object.assign(Object.create(BoxService.prototype), {
      boxRepository: new BoxRepository(db, { emit: jest.fn() } as never, lookups),
      updateLastActivityAt: jest.fn().mockResolvedValue(undefined),
      runnerService: {
        findOne: async () => ({
          apiVersion: '2',
          capabilities,
          apiUrl: `http://127.0.0.1:${(runner.address() as AddressInfo).port}`,
        }),
      },
      toBoxDtoWithExitCode: async (box: Box) => BoxDto.fromBox(box),
      configService: { getOrThrow: (key: string) => (key === 'proxy.domain' ? 'fallback.test' : 'https') },
      regionService: {
        findOne: async (region: string) => (region === 'eu' ? { proxyUrl: 'https://proxy.eu.test' } : null),
      },
    })
    tunnels = new TunnelService(db.getRepository(Tunnel), redis)
    const module = await Test.createTestingModule({
      imports: [DiscoveryModule],
      controllers: [BoxliteBoxController, BoxliteProxyController, McpController],
      providers: [
        McpTools,
        McpDispatcher,
        McpDelegation,
        { provide: MCP_STRATEGY, useValue: mcpStrategy },
        { provide: McpAuthMetadata, useValue: { audience } },
        { provide: JwtStrategy, useValue: jwt },
        {
          provide: ApiKeyStrategy,
          useValue: {
            validate: async (key: string) => ({
              ...caller,
              role: key.startsWith('admin') ? 'admin' : 'user',
              apiKey: { organizationId, permissions: key.endsWith('writer') ? ['write:boxes'] : [] },
            }),
          },
        },
        RequestReplayInterceptor,
        BoxRequestReplayService,
        { provide: getRedisConnectionToken(), useValue: redis },
        { provide: BoxService, useValue: boxes },
        { provide: TunnelService, useValue: tunnels },
        { provide: OrganizationService, useValue: { findOne: async () => ({ id: organizationId }) } },
        {
          provide: OrganizationUserService,
          useValue: {
            findOneCached: async () => (member ? { role: 'member' } : null),
            findDefault: async () => ({ organizationId, permissions: new Set(writer ? ['write:boxes'] : []) }),
          },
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
    app = module.createNestApplication({ bodyParser: false })
    app.setGlobalPrefix('api', { exclude: MCP_ROOT_ROUTES })
    useApiBodyParsers(app)
    app.useGlobalInterceptors(app.get(RequestReplayInterceptor))
    await app.init()
    const spec = (name: string) => parse(readFileSync(resolve(__dirname, '../../../../openapi', name), 'utf8'))
    app
      .get(McpTools)
      .register({ box: spec('box.openapi.yaml'), admin: spec('admin.openapi.yaml'), dashboard: {}, served: () => true })
    await app.connectMicroservice({ strategy: mcpStrategy }).listen()
    await app.listen(0, '127.0.0.1')
    base = await app.getUrl()
  })

  afterAll(async () => {
    jwks?.close()
    runner?.close()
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
    writer = true
    runnerRequests.length = 0
    runnerReply = 204
    capabilities = [EXTENDED_OUTBOUND]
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
      direction = 'inbound',
      id = target.id,
      body = method === 'PUT' ? { mode: 'enabled' } : method === 'POST' ? { isPublic: true } : undefined,
    }: {
      mcp?: boolean
      key?: string
      port?: number
      direction?: 'inbound' | 'outbound'
      id?: string
      body?: unknown
    } = {},
  ) {
    const path = method === 'PUT' ? direction : `tunnel?port=${port}`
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
  async function change(data: Partial<Box>) {
    await db.getRepository(Box).update(target.id, data)
    await lookups.invalidateAndWait(target)
  }
  const current = () => db.getRepository(Box).findOneByOrFail({ id: target.id })
  const row = () => db.getRepository(Tunnel).findOneByOrFail({ boxId: target.id, port: 3000 })

  async function rpc(name: string, args: object, credential = existingGrant) {
    const response = await fetch(base + '/mcp', {
      method: 'POST',
      headers: {
        authorization: 'Bearer ' + credential,
        'content-type': 'application/json',
        accept: 'application/json, text/event-stream',
        'mcp-protocol-version': '2025-06-18',
      },
      body: JSON.stringify({
        jsonrpc: '2.0',
        id: 1,
        method: 'tools/call',
        params: { name, arguments: { box_id: target.id, ...args } },
      }),
    })
    const message = await response.json()
    return {
      status: response.status,
      challenge: response.headers.get('www-authenticate'),
      result: message.result,
      error: message.error,
    }
  }
  const unrestricted = { mode: 'enabled', allow_net: [] }
  const writes = [
    ['updateInboundNetwork', { body: { mode: 'enabled' } }],
    ['prepareTunnel', { port: 3000, body: { isPublic: true } }],
    ['revokeTunnel', { port: 3000 }],
    ['updateOutboundNetwork', { body: unrestricted }],
    ['updateInboundNetwork', { body: { mode: 'disabled' } }],
  ] as const

  it.each(['existing grant', 'new grant', 'key-writer', 'admin-writer', 'admin-reader'])(
    'runs all five network tools with %s',
    async (kind) => {
      // A system administrator keeps the same REST exemption as on getBox.
      if (kind === 'admin-reader') member = false
      const credential = kind === 'existing grant' ? existingGrant : kind === 'new grant' ? await grant() : kind
      await change({ inboundEnabled: false })
      const call = async (name: string, args: object) => (await rpc(name, args, credential)).result
      expect(await call('getBox', {})).toMatchObject({
        structuredContent: { box_id: target.id, status: 'running', network: { inbound: { mode: 'disabled' } } },
      })
      expect(await call(...writes[0])).toMatchObject({ structuredContent: { mode: 'enabled' } })
      const prepared = await call(...writes[1])
      expect(prepared).toMatchObject({
        structuredContent: { uri: expect.stringContaining('proxy.eu.test'), isPublic: true },
      })
      expect((await call('getTunnelUrl', { port: 3000 })).structuredContent).toEqual({
        uri: prepared.structuredContent.uri,
      })
      const key = randomUUID()
      const revoke = () => call('revokeTunnel', { port: 3000, 'Idempotency-Key': key })
      const ack = { content: [{ type: 'text', text: 'HTTP 204' }] }
      expect(await revoke()).toMatchObject(ack)
      expect(await call('getTunnelUrl', { port: 3000 })).toMatchObject({ isError: true })
      await call(...writes[1])
      expect(await revoke()).toMatchObject(ack)
      expect((await row()).revokedAt).toBeNull()
      expect(await call('updateOutboundNetwork', { body: unrestricted })).toMatchObject({
        structuredContent: unrestricted,
      })
      expect(runnerRequests).toEqual([
        { method: 'PUT', path: `/v1/boxes/${target.id}/network/outbound`, body: unrestricted },
      ])
      expect(await call('updateInboundNetwork', { body: { mode: 'disabled' } })).toMatchObject({
        structuredContent: { mode: 'disabled' },
      })
      expect((await current()).inboundEnabled).toBe(false)
    },
  )
  it('checks the OAuth scope before dispatch and permits members to look up URLs', async () => {
    await tunnels.prepare(target.id, 3000)
    const reader = await grant('delete:boxes')
    const dispatch = jest.spyOn(app.get(McpDispatcher), 'call')
    for (const [name, args] of writes) {
      const denied = await rpc(name, args, reader)
      expect(denied.status).toBe(403)
      expect(denied.challenge).toContain('write:boxes')
    }
    expect(dispatch).not.toHaveBeenCalled()
    expect((await rpc('getTunnelUrl', { port: 3000 }, reader)).result.structuredContent.uri).toContain('proxy.eu.test')
  })
  it.each(['oauth', 'key-reader'])('enforces effective permissions on %s and denies nonmembers', async (kind) => {
    const credential = kind === 'oauth' ? existingGrant : kind
    writer = false
    await tunnels.prepare(target.id, 3000)
    const lookup = jest.spyOn(boxes, 'findOneByIdOrName')
    for (const [name, args] of writes) {
      expect((await rpc(name, args, credential)).result).toMatchObject({
        isError: true,
        structuredContent: { code: 'permission_denied' },
      })
    }
    member = false
    expect((await rpc('getTunnelUrl', { port: 3000 }, credential)).result).toMatchObject({
      isError: true,
      structuredContent: { code: 'permission_denied' },
    })
    expect(lookup).not.toHaveBeenCalled()
    expect((await row()).revokedAt).toBeNull()
  })
  it('rejects unsafe tool inputs before REST dispatch', async () => {
    const dispatch = jest.spyOn(app.get(McpDispatcher), 'call')
    for (const [name, args] of [
      ['updateInboundNetwork', {}],
      ['updateInboundNetwork', { body: { mode: 'enabled', port: 3000 } }],
      ['updateInboundNetwork', { body: { mode: 'on' } }],
      ['updateOutboundNetwork', {}],
      ['updateOutboundNetwork', { body: { ...unrestricted, allow_net: null } }],
      ['updateOutboundNetwork', { body: { ...unrestricted, deny_net: null } }],
      ['updateOutboundNetwork', { body: { ...unrestricted, deny_net: [1] } }],
      ['updateOutboundNetwork', { body: { ...unrestricted, proxy: 'corp' } }],
      ['updateOutboundNetwork', { body: { ...unrestricted, udp: true } }],
      ['updateOutboundNetwork', { body: unrestricted, 'Idempotency-Key': 'bad' }],
      ['prepareTunnel', { port: 3000 }],
      ['prepareTunnel', { port: 3000, body: {} }],
      ['prepareTunnel', { port: 3000, body: { isPublic: false } }],
      ['prepareTunnel', { port: 0, body: { isPublic: true } }],
      ['revokeTunnel', { port: 65536 }],
      ['getTunnelUrl', { port: 1.5 }],
    ] as const) {
      const failure = await rpc(name, args)
      expect(failure.result?.isError || !!failure.error).toBe(true)
    }
    expect(dispatch).not.toHaveBeenCalled()
  })

  it('disables a stopped Box, preserving its declarations and outbound policy', async () => {
    await tunnels.prepare(target.id, 3000)
    await tunnels.prepare(target.id, 8080, false)
    const declarations = () => db.getRepository(Tunnel).findBy({ boxId: target.id })
    const before = await declarations()
    const saved = { state: BoxState.STOPPED, outboundAllowNet: ['registry.example.org'] }
    await change(saved)
    expect((await send('GET')).status).toBe(200)
    const result = await rpc('updateInboundNetwork', { body: { mode: 'disabled' }, 'Idempotency-Key': randomUUID() })
    expect(result.result.structuredContent).toEqual({ mode: 'disabled' })
    expect(await current()).toMatchObject({ ...saved, inboundEnabled: false })
    expect((await send('GET')).status).toBe(404)
    expect(await declarations()).toEqual(before)
    expect(boxes.updateLastActivityAt).not.toHaveBeenCalled()
    expect(runnerRequests).toHaveLength(0)
  })

  it.each([
    { mode: 'enabled' },
    { mode: 'disabled' },
    { mode: 'disabled', allow_net: [] },
    { mode: 'enabled', allow_net: ['api.example.org:8443'], deny_net: [] },
  ])('applies the same outbound body through REST and MCP (%j)', async (body) => {
    const initial = { outboundEnabled: true, outboundAllowNet: ['old.example.org'], outboundDenyNet: null }
    await change(initial)
    const direct = await send('PUT', { direction: 'outbound', mcp: false, id: target.name, body })
    expect(direct.status).toBe(200)
    const { outboundEnabled, outboundAllowNet, outboundDenyNet } = await current()
    await change(initial)
    const { result } = await rpc('updateOutboundNetwork', { box_id: target.name, body })
    expect(result.structuredContent).toEqual(await direct.json())
    expect(runnerRequests).toHaveLength(2)
    expect(runnerRequests[1]).toEqual(runnerRequests[0])
    expect(await current()).toMatchObject({ outboundEnabled, outboundAllowNet, outboundDenyNet })
  })

  it.each([
    ['inbound', 'updateInboundNetwork', { mode: 'enabled', allow_net: ['example.org'] }],
    ['outbound', 'updateOutboundNetwork', { mode: 'disabled', allow_net: ['example.org'] }],
  ] as const)('reports the REST validation error for %s', async (direction, tool, body) => {
    const direct = await send('PUT', { direction, mcp: false, body })
    expect(direct.status).toBe(400)
    const { result } = await rpc(tool, { body })
    expect(result.isError).toBe(true)
    expect(result.structuredContent).toEqual(await direct.json())
    expect(runnerRequests).toHaveLength(0)
  })

  it('replaces the whole policy and never clears a new denial by omission', async () => {
    const allow_net = ['packages.example.org:1', '*.example.org:65535', '10.0.0.0/8']
    const deny_net = ['blocked.example.org:443']
    const policy = { mode: 'enabled', allow_net, deny_net }
    const replace = async (body: object) => (await rpc('updateOutboundNetwork', { body })).result
    expect((await replace(policy)).structuredContent).toEqual(policy)
    expect(runnerRequests[0].body).toEqual({ outbound: policy })
    expect((await rpc('getBox', {})).result.structuredContent.network.outbound).toEqual(policy)
    const suspend = { mode: 'disabled', allow_net: [], deny_net }
    expect((await replace(suspend)).structuredContent).toEqual(suspend)
    expect(runnerRequests[1].body).toEqual({ outbound: suspend })
    expect(await current()).toMatchObject({
      outboundEnabled: false,
      outboundAllowNet: null,
      outboundDenyNet: deny_net,
      inboundEnabled: true,
    })
    expect(await replace(unrestricted)).toMatchObject({ isError: true, structuredContent: { statusCode: 409 } })
    expect(runnerRequests).toHaveLength(2)
    expect((await current()).outboundDenyNet).toEqual(deny_net)
    const clear = { ...unrestricted, deny_net: [] }
    expect((await replace(clear)).structuredContent).toEqual(clear)
    expect(runnerRequests[2].body).toEqual({ outbound: clear })
    expect(await current()).toMatchObject({ outboundEnabled: true, outboundAllowNet: null, outboundDenyNet: null })
  })

  it('rejects invalid destinations, incompatible runners and stopped Boxes before application', async () => {
    const replace = async (body: object) => (await rpc('updateOutboundNetwork', { body })).result
    for (const rule of ['pkg.example:0', 'pkg.example:65536', 'bad..host', '10.0.0.0/33']) {
      expect(await replace({ mode: 'enabled', allow_net: [rule] })).toMatchObject({
        isError: true,
        structuredContent: { statusCode: 400 },
      })
    }
    expect(await replace({ mode: 'enabled', allow_net: ['2001:db8::1'] })).toMatchObject({
      isError: true,
      structuredContent: { statusCode: 409 },
    })
    capabilities = []
    expect(await replace({ ...unrestricted, deny_net: [] })).toMatchObject({
      isError: true,
      structuredContent: { statusCode: 409 },
    })
    await change({ state: BoxState.STOPPED })
    expect(await replace(unrestricted)).toMatchObject({ isError: true, structuredContent: { statusCode: 409 } })
    expect(runnerRequests).toHaveLength(0)
  })

  it.each([409, 'disconnect'] as const)(
    'stops after a runner failure (%s), preserving a completed inbound change',
    async (reply) => {
      runnerReply = reply
      await change({ outboundAllowNet: ['old.example.org'] })
      const inbound = await rpc('updateInboundNetwork', { body: { mode: 'disabled' } })
      expect(inbound.result.structuredContent.mode).toBe('disabled')
      const outbound = await rpc('updateOutboundNetwork', { body: unrestricted })
      expect(outbound.result.isError).toBe(true)
      expect(runnerRequests).toHaveLength(1)
      expect(await current()).toMatchObject({ inboundEnabled: false, outboundAllowNet: ['old.example.org'] })
    },
  )

  // A deterministic local host follows the packaged skill's decision table.
  // Inject missing observations at the host boundary, after real tool calls.
  const guide = readFileSync(
    resolve(__dirname, '../../../../plugins/boxlite/skills/boxlite/references/cloud.md'),
    'utf8',
  )
  const steps = new Map(
    [...guide.matchAll(/^\| ([^|]+) \| (Stop|`\w+`) \| ([^|]+) \|$/gm)].map(([, event, action, report]) => [
      event,
      { action: action.replaceAll('`', ''), report },
    ]),
  )
  function next(event: string) {
    const step = steps.get(event)
    if (!step) throw new Error('Missing publication instruction for ' + event)
    return step
  }
  it.each([
    ['enabled', ['prepareTunnel'], /proxy.eu.test/],
    ['disabled', ['updateInboundNetwork', 'prepareTunnel'], /proxy.eu.test/],
    ['unknown mode', [], /network settings/],
    ['stopped', ['updateInboundNetwork', 'prepareTunnel'], /enabled but publication failed/],
    ['permission missing', [], /exposure/],
    ['denied', ['updateInboundNetwork'], /denial/],
    ['lost enable', ['updateInboundNetwork'], /may be enabled/],
    ['conflict', ['updateInboundNetwork', 'prepareTunnel'], /enabled but publication failed/],
    ['lost publish', ['updateInboundNetwork', 'prepareTunnel'], /enabled and the port may be public/],
    ['lost withdrawal', ['revokeTunnel'], /unresolved/],
  ] as const)('follows the public port workflow with %s', async (scenario, expected, report) => {
    if (scenario !== 'enabled') await change({ inboundEnabled: false })
    if (scenario === 'stopped') await change({ state: BoxState.STOPPED })
    if (scenario === 'denied') writer = false
    if (scenario === 'conflict') await tunnels.prepare(target.id, 3000, false)
    if (scenario === 'lost withdrawal') await tunnels.prepare(target.id, 3000)
    const {
      result: { structuredContent: box },
    } = await rpc('getBox', {})
    expect(box.box_id).toBe(target.id)
    const mode = scenario === 'unknown mode' ? undefined : box.network.inbound.mode
    const dispatch = jest.spyOn(app.get(McpDispatcher), 'call')
    async function run() {
      if (scenario === 'lost withdrawal') {
        await rpc('revokeTunnel', { port: 3000, 'Idempotency-Key': randomUUID() })
        return next('Withdrawal uncertain')
      }
      let step = next(
        !['enabled', 'disabled'].includes(mode)
          ? 'Unknown inbound mode'
          : scenario === 'permission missing'
            ? 'Permission missing'
            : 'Inbound ' + mode,
      )
      if (step.action === 'updateInboundNetwork') {
        const { result } = await rpc(step.action, { body: { mode: 'enabled' }, 'Idempotency-Key': randomUUID() })
        if (scenario === 'lost enable') return next('Enable uncertain')
        if (result.isError) return next('Enable denied')
        expect(result.structuredContent.mode).toBe('enabled')
        step = next('Enable confirmed')
      }
      if (step.action !== 'prepareTunnel') return step
      const { result } = await rpc(step.action, { port: 3000, body: { isPublic: true } })
      if (scenario === 'lost publish') return next('Publish uncertain after enable')
      if (result.isError) {
        expect(result.structuredContent.statusCode).toBe(409)
        return next('Publish refused after enable')
      }
      return { action: 'Stop', report: result.structuredContent.uri }
    }
    const outcome = await run()
    expect(dispatch.mock.calls.map(([op]) => op.operationId)).toEqual(expected)
    expect(outcome.action).toBe('Stop')
    expect(outcome.report).toMatch(report)
    if (scenario === 'lost publish')
      expect(await tunnels.hasPublicDeclaration(target.id, organizationId, 3000)).toBe(true)
    if (scenario === 'lost enable') expect((await current()).inboundEnabled).toBe(true)
    if (scenario === 'lost withdrawal') expect((await send('GET')).status).toBe(404)
  })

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

  it('requires a valid inbound body and explicit public publication', async () => {
    for (const body of [{}, { mode: 'disabled', port: 3000 }]) expect((await send('PUT', { body })).status).toBe(400)
    for (const body of [{}, { isPublic: false }]) expect((await send('POST', { body })).status).toBe(400)
    expect((await current()).inboundEnabled).toBe(true)
    expect(await db.getRepository(Tunnel).countBy({ boxId: target.id })).toBe(0)
    expect((await send('PUT', { mcp: false, body: { mode: 'disabled', allow_net: [] } })).status).toBe(200)
  })

  it.each([BoxState.ARCHIVED, BoxState.STOPPED])(
    'lets REST decide inbound and publication eligibility on %s',
    async (state) => {
      await change({
        state,
        desiredState: state === BoxState.ARCHIVED ? BoxDesiredState.DESTROYED : BoxDesiredState.STOPPED,
        autoResume: false,
        inboundEnabled: false,
      })
      for (const mode of ['enabled', 'disabled']) {
        const body = { mode, allow_net: [] }
        const direct = await send('PUT', { body, mcp: false })
        expect(direct.status).toBe(200)
        await change({ inboundEnabled: mode !== 'enabled' })
        const { result } = await rpc('updateInboundNetwork', { box_id: target.name, body })
        expect(result.structuredContent).toEqual(await direct.json())
        expect(await current()).toMatchObject({ state, inboundEnabled: mode === 'enabled' })
        if (mode === 'enabled') expect((await send('POST')).status).toBe(409)
      }
    },
  )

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

  it('accepts a Box name for public port operations like REST', async () => {
    const args = { box_id: target.name, port: 3000 }
    const published = await rpc('prepareTunnel', { ...args, body: { isPublic: true } })
    expect(published.result.structuredContent.uri).toContain('proxy.eu.test')
    expect((await rpc('getTunnelUrl', args)).result.structuredContent.uri).toBe(published.result.structuredContent.uri)
    expect((await rpc('revokeTunnel', args)).result.isError).toBeFalsy()
    expect((await row()).revokedAt).not.toBeNull()
  })

  it.each([true, false])('isolates public-only withdrawal from direct REST (MCP first=%s)', async (mcp) => {
    const deleteKey = randomUUID()
    await tunnels.prepare(target.id, 3000)
    expect((await send('DELETE', { mcp, key: deleteKey })).status).toBe(204)
    expect((await row()).revokedAt).not.toBeNull()
    expect((await send('POST')).status).toBe(200)
    const republished = await row()
    expect((await send('DELETE', { mcp: !mcp, key: deleteKey })).status).toBe(409)
    expect((await send('DELETE', { mcp, key: deleteKey })).status).toBe(204)
    expect(await row()).toEqual(republished)
    expect((await send('GET')).status).toBe(200)
  })
  it.each([
    ['PUT', 'inbound', {}, { mode: 'enabled' }, '["PUT",{"boxId":"box"},{},{"mode":"enabled"}]'],
    ['PUT', 'outbound', {}, unrestricted, '["PUT",{"boxId":"box"},{},{"allow_net":[],"mode":"enabled"}]'],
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
