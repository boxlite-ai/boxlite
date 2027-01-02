// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import type { INestApplication } from '@nestjs/common'
import { EventEmitter2, EventEmitterModule } from '@nestjs/event-emitter'
import { Test } from '@nestjs/testing'
import Redis from 'ioredis'
import { createHash, randomBytes, randomUUID } from 'node:crypto'
import { createServer, type IncomingHttpHeaders, type Server, type ServerResponse } from 'node:http'
import { type AddressInfo, connect } from 'node:net'
import { gzipSync } from 'node:zlib'
import { DataSource } from 'typeorm'
import { AccountNotConnected, AgentAccountsService, type Person } from '../agent-accounts/agent-accounts.service'
import { KEY_PROVIDERS } from '../agent-accounts/key-providers'
import { AgentKeysService } from '../agent-accounts/agent-keys.service'
import type { OrganizationAuthContext } from '../common/interfaces/auth-context.interface'
import { AddAgentKeys1798502400000 } from '../migrations/pre-deploy/1798502400000-add-agent-keys-migration'
import { ClaudePlans1798862400000 } from '../migrations/pre-deploy/1798862400000-claude-plans-migration'
import { OpenAiClient } from '../agent-accounts/openai.client'
import * as sending from '../agent-accounts/provider-request'
import * as claude from '../agent-accounts/claude-oauth'
import { BoxEvents } from '../box/constants/box-events.constants'
import type { Box } from '../box/entities/box.entity'
import { BoxDesiredState } from '../box/enums/box-desired-state.enum'
import { BoxDesiredStateUpdatedEvent } from '../box/events/box-desired-state-updated.event'
import type { BoxService } from '../box/services/box.service'
import { SealingKeys } from '../common/utils/sealed'
import type { TypedConfigService } from '../config/typed-config.service'
import { useApiBodyParsers } from '../mcp/mcp-body'
import { AgentConsole1798000000000 } from '../migrations/pre-deploy/1798000000000-agent-console-migration'
import { AddAgentAccountsAndStarts1798210800000 } from '../migrations/pre-deploy/1798210800000-add-agent-accounts-and-starts-migration'
import { AddAgentAccountTypes1798416000000 } from '../migrations/pre-deploy/1798416000000-add-agent-account-types-migration'
import { OrganizationEvents } from '../organization/constants/organization-events.constant'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { OrganizationResourcePermissionsUnassignedEvent } from '../organization/events/organization-resource-permissions-unassigned.event'
import { OrganizationUserRemovedEvent } from '../organization/events/organization-user-removed.event'
import { AgentModelController } from './agent-model.controller'
import { AgentModelService, BodyMemory } from './agent-model.service'

const describeWithServices = process.env.DB_HOST && process.env.REDIS_HOST ? describe : describe.skip
const schema = `agent_model_${process.pid}_${randomUUID().replaceAll('-', '')}`
const REAL = 'the-real-credential'

describeWithServices('model relay (real PostgreSQL and Redis, a provider on localhost)', () => {
  const org = randomUUID()
  const before = process.env.AGENTS_CONSOLE_ENABLED
  let db: DataSource
  let redis: Redis
  let provider: Server
  let providerUrl: string
  let received: { method?: string; url?: string; headers: IncomingHttpHeaders; body: Buffer }[]
  let reply: (res: ServerResponse, count: number) => void
  const apps: INestApplication[] = []
  const bases: string[] = []
  const credential = jest.fn()
  const check = jest.fn()
  const active = jest.fn()
  const services: AgentModelService[] = []
  const ana: Person = { organizationId: org, userId: 'ana' }
  let service: AgentModelService
  let keys: AgentKeysService
  let key: string
  let box: string

  beforeAll(async () => {
    process.env.AGENTS_CONSOLE_ENABLED = 'true'
    provider = createServer(async (req, res) => {
      const chunks: Buffer[] = []
      for await (const chunk of req) chunks.push(chunk as Buffer)
      received.push({ method: req.method, url: req.url, headers: req.headers, body: Buffer.concat(chunks) })
      reply(res, received.length)
    })
    await new Promise<void>((done) => provider.listen(0, '127.0.0.1', done))
    providerUrl = `http://127.0.0.1:${(provider.address() as AddressInfo).port}/v1`
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      extra: { options: `-c search_path=${schema}` },
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.query('CREATE TABLE organization (id uuid PRIMARY KEY, suspended boolean, "suspendedUntil" timestamptz)')
    await db.query(`CREATE TABLE organization_user ("organizationId" uuid, "userId" varchar, role text DEFAULT 'owner',
       UNIQUE("organizationId","userId"));
       CREATE TABLE organization_role_assignment ("organizationId" uuid,"userId" varchar,"roleId" uuid);
       CREATE TABLE organization_role (id uuid, permissions text[])`)
    await db.query(
      'CREATE TABLE box (id varchar PRIMARY KEY, "organizationId" uuid, state text, "desiredState" text DEFAULT \'started\')',
    )
    const runner = db.createQueryRunner()
    await new AgentConsole1798000000000().up(runner)
    await new AddAgentAccountsAndStarts1798210800000().up(runner)
    await new AddAgentAccountTypes1798416000000().up(runner)
    await new AddAgentKeys1798502400000().up(runner)
    await db.query(`CREATE TABLE "user"(id varchar PRIMARY KEY); INSERT INTO "user" VALUES ('ana')`)
    await new ClaudePlans1798862400000().up(runner)
    await runner.release()
    const encryption = randomBytes(32).toString('base64')
    const config = {
      get: (name: string) =>
        ({
          'agentAccounts.encryptionKeys': encryption,
          'agentAccounts.openaiApiUrl': providerUrl,
          'agentAccounts.types': ['claude-plan'],
        })[name],
    } as unknown as TypedConfigService
    keys = new AgentKeysService(db, config, new OpenAiClient())
    redis = new Redis({ host: process.env.REDIS_HOST, port: Number(process.env.REDIS_PORT || 6379) })
    const accounts = { credential, test: check, forAgent: credential } as unknown as AgentAccountsService
    // Two API instances that share the database and Redis.
    for (let i = 0; i < 2; i++) {
      service = new AgentModelService(
        db,
        redis,
        accounts,
        { updateLastActivityAt: active } as unknown as BoxService,
        keys,
      )
      services.push(service)
      const module = await Test.createTestingModule({
        imports: [EventEmitterModule.forRoot()],
        controllers: [AgentModelController],
        providers: [{ provide: AgentModelService, useValue: service }],
      }).compile()
      const app = module.createNestApplication({ logger: false, bodyParser: false })
      useApiBodyParsers(app)
      app.setGlobalPrefix('api')
      await app.listen(0, '127.0.0.1')
      apps.push(app)
      bases.push(`http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}/api/agent-model/v1`)
    }
  })
  afterAll(async () => {
    if (before === undefined) delete process.env.AGENTS_CONSOLE_ENABLED
    else process.env.AGENTS_CONSOLE_ENABLED = before
    await Promise.all(apps.map((app) => app.close()))
    provider?.closeAllConnections()
    provider?.close()
    redis?.disconnect()
    if (!db?.isInitialized) return
    await db.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
    await db.destroy()
  })
  beforeEach(async () => {
    received = []
    reply = (res) => res.writeHead(200, { 'content-type': 'application/json' }).end('{}')
    credential.mockReset().mockImplementation(async () => ({ api: providerUrl, token: REAL }))
    check.mockReset().mockResolvedValue(undefined)
    active.mockReset().mockResolvedValue(undefined)
    await db.query('TRUNCATE box, organization, organization_user CASCADE')
    box = `box-${randomUUID()}`
    await db.query('INSERT INTO organization VALUES ($1, false, NULL)', [org])
    await db.query(`INSERT INTO organization_user VALUES ($1, 'ana')`, [org])
    await db.query(`INSERT INTO box VALUES ($1, $2, 'started')`, [box, org])
    await db.query(
      `INSERT INTO agent_account (org_id, user_id, provider, credential, status) VALUES ($1, 'ana', 'openai', 'sealed', 'connected')`,
      [org],
    )
    key = await service.issueKey(ana, box, 'openai')
  })
  afterEach(() => redis.del(`agent-model:slots:${box}`))

  const emit = (event: string, payload: object) => apps[0].get(EventEmitter2).emitAsync(event, payload)
  const ask = (init: RequestInit = {}, base = bases[0], path = '/responses') =>
    fetch(base + path, {
      method: 'POST',
      body: '{"model":"m", "input":"hi"}',
      ...init,
      headers: { 'content-type': 'application/json', authorization: `Bearer ${key}`, ...init.headers },
    })

  describe('Claude subscription continuity', () => {
    const model = 'claude-sonnet-4-6'
    const actor = ana as OrganizationAuthContext
    const session = {
      key: 'initial-access',
      refresh: randomUUID(),
      scopes: ['user:profile', 'user:inference'],
      expiresAt: Date.now() + 3600000,
    }
    const message = () => ask({ body: JSON.stringify({ model, messages: [] }) }, bases[0], '/messages')
    const switchTo = (base = bases[0]) => ask({ body: undefined }, base, '/fallback')
    const models = () => fetch(bases[1] + '/models', { headers: { authorization: 'Bearer ' + key } })
    const limit = (res: ServerResponse) =>
      res
        .writeHead(429, {
          'content-type': 'application/json',
          'anthropic-ratelimit-unified-status': 'rejected',
          'anthropic-ratelimit-unified-representative-claim': 'five_hour',
        })
        .end('{"type":"error","error":{"type":"rate_limit_error"}}')
    beforeEach(async () => {
      const send = sending.sendToProvider
      jest
        .spyOn(sending, 'sendToProvider')
        .mockImplementation((request) => send({ ...request, url: providerUrl + new URL(request.url).pathname }))
      reply = (res) =>
        res
          .writeHead(200, { 'content-type': 'application/json' })
          .end(JSON.stringify({ data: [{ id: model }, { id: 'm' }] }))
      const { id } = await keys.saveClaude(actor, { scope: 'personal', label: 'Personal' }, session)
      key = await keys.issue(ana, box, { credential_id: id, account: 'claude-plan', agent: 'claude', model })
    })
    afterEach(() => {
      jest.mocked(sending.sendToProvider).mockRestore()
      jest.spyOn(claude, 'renewClaude').mockRestore()
    })

    it('replays the same rejected request once with a rotated token and never switches on authentication failure', async () => {
      const renew = jest
        .spyOn(claude, 'renewClaude')
        .mockResolvedValue({ ...session, key: 'new-access', refresh: randomUUID() })
      const start = received.length
      reply = (res, count) => res.writeHead(count === start + 1 ? 401 : 200).end('{}')
      expect((await message()).status).toBe(200)
      expect(received.slice(start).map((r) => r.headers.authorization)).toEqual([
        'Bearer initial-access',
        'Bearer new-access',
      ])
      expect(received[start].body.equals(received[start + 1].body)).toBe(true)
      expect(renew).toHaveBeenCalledTimes(1)
      reply = (res) => res.writeHead(401).end('{}')
      expect((await message()).status).toBe(401)
      expect(received.length).toBe(start + 4)
      expect((await switchTo()).status).toBe(401)
    })

    it.each(['codex', 'opencode'] as const)(
      'gates %s by confirmed exhaustion, model, membership, policy and revocation',
      async (agent) => {
        const { id } = await keys.create(actor, {
          provider: 'openai',
          scope: 'personal',
          label: 'Fallback',
          key: 'fixture-fallback',
        })
        const fallback = {
          agent,
          account: 'openai' as const,
          model: agent === 'opencode' ? 'openai/m' : 'm',
          credential_id: id,
        }
        const target = await service.fallback.arm(ana, box, fallback)
        const dispatch = (selected = 'm') =>
          ask(
            {
              headers: { authorization: 'Bearer ' + target.key },
              body: JSON.stringify({ model: selected, input: 'task' }),
            },
            bases[1],
          )
        expect((await dispatch()).status).toBe(401)
        expect((await switchTo()).status).toBe(401)
        reply = (res) =>
          res
            .writeHead(429, { 'content-type': 'application/json' })
            .end('{"type":"error","error":{"type":"rate_limit_error"}}')
        expect((await message()).status).toBe(429)
        expect((await switchTo()).status).toBe(401)
        reply = limit
        expect((await message()).status).toBe(429)
        expect((await models()).headers.get('x-boxlite-fallback')).toBe(agent)
        await keys.setClaudePolicy(actor, { automatic_fallback: false })
        expect((await switchTo()).status).toBe(401)
        await keys.setClaudePolicy(actor, { automatic_fallback: true })
        const results = await Promise.all(bases.map(switchTo))
        for (const result of results) {
          expect(result.status).toBe(200)
          expect(await result.json()).toEqual({ agent, model: fallback.model })
        }
        expect((await message()).status).toBe(401)
        expect((await dispatch('another-model')).status).toBe(403)
        reply = (res) => res.writeHead(200).end('{}')
        expect((await dispatch()).status).toBe(200)
        expect(received.at(-1)?.headers.authorization).toBe('Bearer fixture-fallback')
        expect(await keys.get(actor, box)).toMatchObject({
          label: 'Fallback',
          fallback_agent: agent,
          model: fallback.model,
          switched: true,
        })
        expect(await keys.get({ ...actor, userId: 'ben' }, box)).toMatchObject({ label: 'Workspace owner' })
        await db.query('UPDATE organization_user SET role=\'member\' WHERE "organizationId"=$1', [org])
        expect((await dispatch()).status).toBe(401)
        await db.query('UPDATE organization_user SET role=\'owner\' WHERE "organizationId"=$1', [org])
        await keys.remove(actor, id)
        expect((await dispatch()).status).toBe(401)
      },
    )

    it('keeps a waiting Box alive after a fresh poll clears its hold', async () => {
      const usage = jest.spyOn(claude, 'claudeUsage').mockResolvedValue({ five_hour: { utilization: 0.2 } })
      try {
        reply = (res) =>
          res
            .writeHead(429, {
              'content-type': 'application/json',
              'anthropic-ratelimit-unified-status': 'rejected',
              'anthropic-ratelimit-unified-representative-claim': 'five_hour',
              'anthropic-ratelimit-unified-reset': String(Math.floor(Date.now() / 1000) + 90),
            })
            .end('{"type":"error","error":{"type":"rate_limit_error"}}')
        expect((await message()).status).toBe(429)
        expect((await models()).headers.has('x-boxlite-quota-reset')).toBe(true)
        await keys.pollUsage()
        active.mockClear()
        const response = await models()
        expect(response.headers.get('x-boxlite-quota-cleared')).toBe('1')
        expect(response.headers.has('x-boxlite-quota-reset')).toBe(false)
        expect(active).toHaveBeenCalledWith(box, expect.any(Date))
        for (const user of [actor, { ...actor, userId: 'ben' }])
          expect(await keys.get(user, box)).toMatchObject({ status: 'active' })
        expect((await switchTo()).status).toBe(401)
      } finally {
        usage.mockRestore()
      }
    })

    it('does not commit a switch when the target changes during authorization', async () => {
      await service.fallback.arm(ana, box, { agent: 'codex', account: 'openai', model: 'm' })
      reply = limit
      await message()
      credential.mockImplementationOnce(async () => {
        await db.query('UPDATE agent_account SET connected_at=clock_timestamp() WHERE org_id=$1', [org])
        return { api: providerUrl, token: REAL }
      })
      expect((await switchTo()).status).toBe(409)
      expect((await models()).status).toBe(200)
      expect(await keys.get(actor, box)).toMatchObject({ label: 'Personal', status: 'quota' })
    })

    it('never retries a rejected target request under a replacement login', async () => {
      const target = await service.fallback.arm(ana, box, { agent: 'codex', account: 'openai', model: 'm' })
      reply = limit
      await message()
      expect((await switchTo()).status).toBe(200)
      const before = received.length
      check.mockImplementationOnce(async () => {
        await db.query('UPDATE agent_account SET connected_at=clock_timestamp() WHERE org_id=$1', [org])
        credential.mockResolvedValue({ api: providerUrl, token: 'different-login' })
      })
      reply = (res) => res.writeHead(401).end('{}')
      expect((await ask({ headers: { authorization: 'Bearer ' + target.key } })).status).toBe(401)
      expect(received.slice(before).map((r) => r.headers.authorization)).toEqual(['Bearer ' + REAL])
    })

    it('stops a direct Codex fallback when the organization becomes shared', async () => {
      await db.query("UPDATE agent_account SET provider='chatgpt' WHERE org_id=$1", [org])
      const target = await service.fallback.arm(ana, box, { agent: 'codex', account: 'chatgpt', model: 'm' })
      reply = limit
      await message()
      expect((await switchTo()).status).toBe(200)
      reply = (res) => res.writeHead(200).end('{}')
      const dispatch = () => ask({ headers: { authorization: 'Bearer ' + target.key } })
      expect((await dispatch()).status).toBe(200)
      await db.query(`INSERT INTO organization_user VALUES ($1,'second')`, [org])
      expect((await dispatch()).status).toBe(401)
      expect(await keys.get(actor, box)).toMatchObject({ label: 'ChatGPT', status: 'revoked' })
    })
  })

  it('uses only the selected Claude model and plan at the Messages endpoint across replicas', async () => {
    const send = sending.sendToProvider
    const destinations: string[] = []
    const probe = jest.spyOn(sending, 'sendToProvider').mockImplementation(async (request) => {
      const url = new URL(request.url)
      destinations.push(url.origin + url.pathname)
      return send({ ...request, url: providerUrl + url.pathname.slice(3) })
    })
    const token = 'sk-ant-oat01-local-fixture'
    const model = 'claude-sonnet-4-6'
    const actor = ana as OrganizationAuthContext
    try {
      reply = (res) => res.writeHead(200).end(JSON.stringify({ data: [{ id: model }, { id: 'other' }] }))
      const { id } = await keys.saveClaude(actor, { scope: 'organization', label: 'Team' }, token)
      key = await keys.issue(actor, box, { credential_id: id, account: 'claude-plan', agent: 'claude', model })
      const call = (selected: string) =>
        ask(
          {
            body: JSON.stringify({ model: selected, messages: [] }),
            headers: { 'anthropic-beta': 'claude-code-20250219' },
          },
          bases[1],
          '/messages',
        )
      expect((await call('other')).status).toBe(403)
      expect((await ask()).status).toBe(404)
      reply = (res) =>
        res
          .writeHead(200, {
            'content-type': 'text/event-stream',
            'anthropic-ratelimit-unified-5h-utilization': '0.11',
            'anthropic-ratelimit-unified-5h-reset': '1798868400',
            'anthropic-ratelimit-unified-7d-utilization': '0.23',
            'anthropic-ratelimit-unified-7d-reset': '1799312400',
          })
          .end('data: {}\n\n')
      expect(await (await call(model)).text()).toBe('data: {}\n\n')
      expect(await keys.get(actor, box)).toHaveProperty('usage', {
        five_hour: { utilization: 0.11, reset_at: new Date(1798868400000).toISOString() },
        seven_day: { utilization: 0.23, reset_at: new Date(1799312400000).toISOString() },
      })
      expect(destinations).toEqual(['https://api.anthropic.com/v1/models', 'https://api.anthropic.com/v1/messages'])
      expect(received[1].headers).toMatchObject({
        authorization: 'Bearer ' + token,
        'anthropic-beta': 'claude-code-20250219',
      })
      expect(received[1].headers).not.toHaveProperty('x-api-key')
      reply = (res) =>
        res
          .writeHead(200, {
            'anthropic-ratelimit-unified-5h-utilization': '1.2',
            'anthropic-ratelimit-unified-7d-utilization': '0',
            'anthropic-ratelimit-unified-7d-reset': 'yesterday',
          })
          .end('{}')
      expect((await call(model)).status).toBe(200)
      expect(await keys.get(actor, box)).toHaveProperty('usage', { seven_day: { utilization: 0 } })
      await keys.remove(actor, id, true)
      expect((await call(model)).status).toBe(401)
      expect(received).toHaveLength(3)
    } finally {
      probe.mockRestore()
    }
  })

  it('recovers Claude requests only from explicit plan exhaustion and remembers the first reset', async () => {
    const send = sending.sendToProvider
    const probe = jest
      .spyOn(sending, 'sendToProvider')
      .mockImplementation((request) => send({ ...request, url: providerUrl + new URL(request.url).pathname.slice(3) }))
    const model = 'claude-sonnet-4-6'
    const actor = ana as OrganizationAuthContext
    const call = () => ask({ body: JSON.stringify({ model, messages: [] }) }, bases[1], '/messages')
    const first = Math.floor(Date.now() / 1000) + 300
    const failure = (res: ServerResponse, reset: number, extra = {}) =>
      res
        .writeHead(429, {
          'content-type': 'application/json',
          'anthropic-ratelimit-unified-status': 'rejected',
          'anthropic-ratelimit-unified-representative-claim': 'five_hour',
          'anthropic-ratelimit-unified-reset': String(reset),
          ...extra,
        })
        .end('{"type":"error","error":{"type":"rate_limit_error"}}')
    try {
      reply = (res) => res.writeHead(200).end(JSON.stringify({ data: [{ id: model }] }))
      const add = (label: string) => keys.saveClaude(actor, { scope: 'personal', label }, 'sk-ant-oat01-local-' + label)
      const a = await add('first')
      const b = await add('second')
      const selection = {
        credential_id: a.id,
        fallback_ids: [b.id],
        account: 'claude-plan' as const,
        agent: 'claude',
        model,
      }
      key = await keys.issue(actor, box, selection)
      reply = (res) => failure(res, first, { 'anthropic-ratelimit-unified-status': 'allowed' })
      const throttle = await call()
      expect(throttle.status).toBe(429)
      expect(throttle.headers.get('x-should-retry')).toBe('false')
      expect(received).toHaveLength(3)
      for (const extra of [
        { 'x-should-retry': 'false' },
        { 'anthropic-ratelimit-unified-representative-claim': 'overage' },
        { 'anthropic-ratelimit-unified-reset': String(first + 604800) },
        { 'anthropic-ratelimit-unified-reset': 'invalid' },
      ]) {
        reply = (res) => failure(res, first, extra)
        expect((await call()).status).toBe(429)
        expect(await keys.get(ana, box)).toMatchObject({ label: 'first', status: 'active' })
      }
      const attempt = received.length
      reply = (res, count) => (count === attempt + 1 ? failure(res, first) : res.writeHead(200).end('{}'))
      expect((await call()).status).toBe(200)
      expect(received[attempt].body.equals(received[attempt + 1].body)).toBe(true)
      expect(received[attempt + 1].headers.authorization).toBe('Bearer sk-ant-oat01-local-second')
      expect(await keys.get(ana, box)).toMatchObject({ label: 'second', switched: true })
      expect((await keys.list(actor)).items).toContainEqual(
        expect.objectContaining({
          id: a.id,
          limited_until: new Date(first * 1000).toISOString(),
        }),
      )
      reply = (res) => failure(res, first + 900)
      const blocked = await call()
      expect(blocked.status).toBe(429)
      expect(blocked.headers.get('anthropic-ratelimit-unified-reset')).toBe(String(first))
      const before = received.length
      const models = await fetch(bases[0] + '/models', { headers: { authorization: 'Bearer ' + key } })
      expect(models.headers.get('x-boxlite-quota-reset')).toBe(String(first))
      expect((await call()).status).toBe(429)
      expect(received).toHaveLength(before)
      await db.query("UPDATE agent_key SET limited_until=now()-interval '1 second' WHERE id=$1", [a.id])
      reply = (res) => res.writeHead(200).end('{}')
      expect((await call()).status).toBe(200)
      expect(received.at(-1)?.headers.authorization).toBe('Bearer sk-ant-oat01-local-first')
      expect(await keys.get(ana, box)).toMatchObject({ label: 'first', status: 'active' })
      reply = (res) =>
        res
          .writeHead(429, {
            'content-type': 'application/json',
            'anthropic-ratelimit-unified-status': 'rejected',
            'anthropic-ratelimit-unified-representative-claim': 'seven_day',
          })
          .end('{"type":"error","error":{"type":"rate_limit_error"}}')
      const known = first + 7200
      await db.query('UPDATE agent_key SET limited_until=to_timestamp($1) WHERE id=$2', [known, b.id])
      const start = Date.now()
      const preferKnown = await call()
      expect(preferKnown.headers.get('anthropic-ratelimit-unified-reset')).toBe(String(known))
      await db.query("UPDATE agent_key SET limited_until=now()-interval '1 second' WHERE id=$1", [b.id])
      const unknown = await call()
      expect(unknown.status).toBe(429)
      expect(unknown.headers.get('x-should-retry')).toBe('false')
      expect(unknown.headers.has('anthropic-ratelimit-unified-reset')).toBe(false)
      const state = await keys.get(ana, box)
      expect(state).not.toHaveProperty('reset_at')
      if (!state || !('limited_until' in state)) throw new Error('Expected an account hold')
      const limit = Date.parse(state.limited_until)
      expect(limit).toBeGreaterThanOrEqual(start + 3600000 - 1000)
      expect(limit).toBeLessThanOrEqual(Date.now() + 3600000 + 1000)
    } finally {
      probe.mockRestore()
    }
  })

  describe('named billing and recovery', () => {
    const json = { 'content-type': 'application/json' }
    const quota = (res: ServerResponse) =>
      res
        .writeHead(429, { ...json, 'x-ratelimit-reset-requests': '1m30s', 'x-ratelimit-remaining-requests': '0' })
        .end('{"error":{"code":"insufficient_quota"}}')
    async function setup(fallback = true) {
      reply = (res) => res.writeHead(200, json).end('{"data":[{"id":"m"},{"id":"other"}]}')
      const ids = []
      for (const label of ['one', 'two', 'three']) {
        const { id } = await keys.create(ana as OrganizationAuthContext, {
          provider: 'openai',
          label,
          key: 'test-' + label,
          scope: 'personal',
          allowed_models: ['m'],
        })
        ids.push(id)
      }
      key = await keys.issue(ana, box, {
        agent: 'codex',
        account: 'openai',
        model: 'm',
        credential_id: ids[0],
        fallback_ids: fallback ? ids.slice(1) : [],
      })
      received = []
      return ids
    }

    const exhausted = 'credit_balance_exhausted'
    const events = { 'content-type': 'text/event-stream; charset=utf-8' }
    const failed =
      'event: response.failed\r\ndata: {"type":"response.failed",\r\ndata: "response":{"error":{"code":"credit_balance_exhausted"}}}\r\n\r\n'
    const completed = 'data: {"type":"response.completed","response":{"status":"completed"}}\n\n'

    it.each([false, true])(
      'recognizes OpenAI depleted credit only on a complete 429 (fallback %s)',
      async (fallback) => {
        await setup(fallback)
        const refusal = (code: string) => ({ error: { code, type: 'insufficient_quota' } })
        for (const code of [
          'project_spend_limit_exceeded',
          'api_key_spend_limit_exceeded',
          'organization_spend_limit_exceeded',
          'rate_limit_exceeded',
        ]) {
          reply = (res) => res.writeHead(429, json).end(JSON.stringify(refusal(code)))
          expect(await (await ask()).json()).toEqual(refusal(code))
        }
        reply = (res) => res.writeHead(402, json).end(JSON.stringify(refusal(exhausted)))
        expect((await ask()).status).toBe(402)
        reply = (res) => res.writeHead(429, json).end(JSON.stringify({ ...refusal(exhausted), output: ['tool'] }))
        expect((await ask()).status).toBe(429)
        expect(received).toHaveLength(6)
        expect(await keys.get(ana, box)).toMatchObject({ label: 'one', status: 'active' })

        received = []
        reply = (res, count) =>
          count === 1
            ? res.writeHead(429, json).end(JSON.stringify(refusal(exhausted)))
            : res.writeHead(200, json).end('{"output":"ok"}')
        const response = await ask()
        expect(received.map((r) => r.headers.authorization)).toEqual(
          fallback ? ['Bearer test-one', 'Bearer test-two'] : ['Bearer test-one'],
        )
        expect(await keys.get(ana, box)).toMatchObject({
          label: fallback ? 'two' : 'one',
          status: fallback ? 'active' : 'quota',
          switched: fallback,
        })
        expect(response.status).toBe(fallback ? 200 : 429)
        expect(await response.json()).toEqual(fallback ? { output: 'ok' } : refusal(exhausted))
      },
    )

    it.each([
      ['paired', 'data: {"type":"error","error":{"code":"credit_balance_exhausted"}}\n\n' + failed],
      ['flat', 'event: error\rdata: {"type":"error","code":"insufficient_quota"}\r\r'],
      ['failed', failed],
    ])('reports OpenAI streamed quota once without replay (%s)', async (_, terminal) => {
      await setup()
      const prefix = 'data: {"type":"response.output_item.done","item":{"type":"function_call"}}\n\n'
      const suffix = terminal + completed
      const split = terminal.indexOf('\r') + 1
      const first = prefix + suffix.slice(0, split)
      const pending = new Promise<ServerResponse>((resolve) => (reply = resolve))
      const response = ask()
      const provider = await pending
      provider.writeHead(200, { ...events, 'x-ratelimit-remaining-requests': '0' }).write(first)
      const reader = (await response).body?.getReader()
      if (!reader) throw new Error('Missing model stream')
      let delivered = ''
      while (delivered.length < first.length) {
        const next = await reader.read()
        if (next.done) break
        delivered += Buffer.from(next.value).toString()
      }
      provider.end(suffix.slice(split))
      expect(delivered).toBe(first)
      for (;;) {
        const next = await reader.read()
        if (next.done) break
        delivered += Buffer.from(next.value).toString()
      }
      expect(delivered).toBe(prefix + suffix)
      expect(received).toHaveLength(1)
      expect(await keys.get(ana, box)).toMatchObject({
        label: 'one',
        status: 'quota',
        switched: false,
        usage: { remaining: 0 },
      })
      const [grant] = await db.query('SELECT quota_version FROM agent_key_grant WHERE box_id=$1', [box])
      expect(Number(grant.quota_version)).toBe(1)
      reply = (res) => res.writeHead(200, events).end(completed)
      expect(await (await ask()).text()).toBe(completed)
      expect(await keys.get(ana, box)).toMatchObject({ label: 'one', status: 'active' })
    })

    it('ignores OpenAI stream text, incomplete frames and oversized events, then resumes inspection', async () => {
      await setup()
      const noise =
        'data: {"type":"response.output_text.delta","delta":"credit_balance_exhausted"}\n\n' +
        'data: {"type":"error","code":"rate_limit_exceeded"}\n\ndata: broken\n\n' +
        'data: {"type":"error","code":"credit_balance_exhausted","message":"' +
        'a'.repeat(70 * 1024) +
        '"}\n\n'
      const partial = noise + failed.trimEnd()
      reply = (res) => res.writeHead(200, events).end(partial)
      expect(await (await ask()).text()).toBe(partial)
      expect(await keys.get(ana, box)).toMatchObject({ status: 'active' })
      reply = (res) => res.writeHead(200, events).end(noise + failed)
      expect(await (await ask()).text()).toBe(noise + failed)
      expect(await keys.get(ana, box)).toMatchObject({ status: 'quota', switched: false })
      expect(received).toHaveLength(2)
    })

    it('keeps OpenAI quota until a successful terminal event and cancels the upstream on disconnect', async () => {
      await setup(false)
      reply = quota
      expect((await ask()).status).toBe(429)
      const stop = new AbortController()
      const partial = 'data: {"type":"response.created"}\n\n'
      const closed = new Promise<void>((resolve) => {
        reply = (res) => {
          res.once('close', () => resolve())
          res.writeHead(200, events).write(partial)
        }
      })
      const response = await ask({ signal: stop.signal })
      const first = await response.body?.getReader().read()
      stop.abort()
      await closed
      expect(Buffer.from(first?.value ?? []).toString()).toBe(partial)
      expect(received).toHaveLength(2)
      expect(await keys.get(ana, box)).toMatchObject({ status: 'quota', switched: false, reset_at: expect.any(String) })
    })

    it('keeps OpenAI quota on unverified completions and delivers bytes if status reporting fails', async () => {
      await setup(false)
      reply = quota
      expect((await ask()).status).toBe(429)
      reply = (res) => res.writeHead(200, { ...events, 'content-encoding': 'gzip' }).end(gzipSync(failed))
      expect(await (await ask()).text()).toBe(failed)
      const invalid = 'event: response.completed\ndata: {}\n\n'
      reply = (res) => res.writeHead(200, events).end(invalid)
      expect(await (await ask()).text()).toBe(invalid)
      const report = jest.spyOn(keys, 'report').mockRejectedValueOnce(new Error('offline'))
      try {
        reply = (res) => res.writeHead(200, events).end(completed)
        expect(await (await ask()).text()).toBe(completed)
        expect(report).toHaveBeenCalledTimes(1)
        expect(received).toHaveLength(4)
        expect(await keys.get(ana, box)).toMatchObject({ status: 'quota', reset_at: expect.any(String) })
      } finally {
        report.mockRestore()
      }
    })

    it('retries each refused inference on the same next account across API instances', async () => {
      await setup()
      const waiting: ServerResponse[] = []
      reply = (res, count) => {
        if (count > 2)
          return res.writeHead(200, { ...json, 'x-ratelimit-remaining-requests': '9' }).end('{"output":"ok"}')
        waiting.push(res)
        if (waiting.length === 2) waiting.forEach(quota)
      }
      const answers = await Promise.all(
        bases.map((base, i) => ask({ body: JSON.stringify({ model: 'm', input: 'turn' + i }) }, base)),
      )
      expect(await Promise.all(answers.map((r) => r.text()))).toEqual(['{"output":"ok"}', '{"output":"ok"}'])
      expect(received.map((r) => r.headers.authorization)).toEqual([
        'Bearer test-one',
        'Bearer test-one',
        'Bearer test-two',
        'Bearer test-two',
      ])
      expect(
        received
          .slice(0, 2)
          .map((r) => r.body.toString())
          .sort(),
      ).toEqual(
        received
          .slice(2)
          .map((r) => r.body.toString())
          .sort(),
      )
      expect(await keys.get(ana, box)).toMatchObject({
        switched: true,
        label: 'two',
        status: 'active',
        usage: { remaining: 9 },
      })
    })

    it.each([true, false])(
      'preserves a refusal against a late success on the same payer (fallback %s)',
      async (fallback) => {
        await setup(fallback)
        let finishSuccess: ServerResponse | undefined
        let refuse: ServerResponse | undefined
        reply = (res, count) => {
          if (count === 3) return res.writeHead(200, json).end('{"output":"retried"}')
          if (JSON.parse(received[count - 1].body.toString()).input === 'late') finishSuccess = res
          else refuse = res
          if (finishSuccess && refuse) quota(refuse)
        }
        const success = ask({ body: '{"model":"m","input":"late"}' }, bases[1])
        const advance = keys.advance.bind(keys)
        const pending = jest.spyOn(keys, 'advance').mockImplementationOnce(async (grant) => {
          // The successful reply reaches the other API after the quota report and before the CAS.
          finishSuccess?.writeHead(200, json).end('{"output":"done"}')
          await success
          return advance(grant)
        })
        try {
          const result = await ask()
          expect((await success).status).toBe(200)
          expect(result.status).toBe(fallback ? 200 : 429)
          expect(received).toHaveLength(fallback ? 3 : 2)
          if (fallback) {
            expect(received[2].headers.authorization).toBe('Bearer test-two')
            expect(JSON.parse(received[2].body.toString()).input).toBe('hi')
          } else {
            expect(await keys.get(ana, box)).toMatchObject({ status: 'quota', reset_at: expect.any(String) })
          }
        } finally {
          pending.mockRestore()
        }
      },
    )

    it('stops after the last approved payer and never cycles back to an earlier key', async () => {
      await setup()
      reply = quota
      expect((await ask()).status).toBe(429)
      expect(received.map((r) => r.headers.authorization)).toEqual([
        'Bearer test-one',
        'Bearer test-two',
        'Bearer test-three',
      ])
      expect(await keys.get(ana, box)).toMatchObject({ label: 'three', switched: true, status: 'quota' })
    })

    it('reserves both the upload and the checked request across concurrent named calls', async () => {
      await setup()
      const block = 64 * 1024
      const memory = new BodyMemory(4 * block, 4 * block)
      Object.assign(services[0], { memory })
      let pending: ServerResponse | undefined
      try {
        let ready = () => {}
        const sent = new Promise<void>((resolve) => {
          ready = resolve
        })
        reply = (res, count) => {
          if (count === 1) {
            pending = res
            ready()
          } else res.writeHead(200, json).end('{}')
        }
        const body = JSON.stringify({ model: 'm', input: 'x'.repeat(block) })
        const first = ask({ body })
        await sent
        const second = await ask()
        pending?.writeHead(200, json).end('{}')
        expect((await first).status).toBe(200)
        expect(second.status).toBe(503)
        expect(received).toHaveLength(1)
        expect((await ask({ body })).status).toBe(200)
      } finally {
        pending?.destroy()
        Object.assign(services[0], { memory: new BodyMemory() })
      }
    })

    it('reports only the approved model and rejects alternate model lists', async () => {
      await setup()
      const list = await fetch(bases[0] + '/models', { headers: { authorization: 'Bearer ' + key } })
      expect(await list.json()).toEqual({ object: 'list', data: [{ id: 'm', object: 'model' }] })
      expect((await ask({ body: '{"model":"m","models":["other"]}' })).status).toBe(403)
      expect(received).toHaveLength(0)
    })

    it('keeps the payer and reports the reset while fallback is off', async () => {
      await setup(false)
      reply = quota
      const refused = await ask()
      expect(refused.status).toBe(429)
      expect(await refused.json()).toEqual({ error: { code: 'insufficient_quota' } })
      expect(received).toHaveLength(1)
      expect(await keys.get(ana, box)).toMatchObject({
        switched: false,
        label: 'one',
        status: 'quota',
        reset_at: expect.any(String),
        usage: { remaining: 0 },
      })
      reply = (res) => res.writeHead(200, json).end('{}')
      expect((await ask()).status).toBe(200)
      expect(await keys.get(ana, box)).toMatchObject({ label: 'one', status: 'active' })
    })

    it.each([401, 429, 502])('does not switch on an ambiguous %i', async (status) => {
      await setup()
      reply = (res) => res.writeHead(status, json).end('{"error":{"code":"rate_limit_exceeded"}}')
      expect((await ask()).status).toBe(status)
      expect(received).toHaveLength(1)
      expect(await keys.get(ana, box)).toMatchObject({ switched: false, status: status === 401 ? 'expired' : 'active' })
    })

    it('does not retry an ambiguous refusal containing output', async () => {
      await setup()
      reply = (res) => res.writeHead(429, json).end('{"output":"called tool","error":{"code":"insufficient_quota"}}')
      expect((await ask()).status).toBe(429)
      expect(received).toHaveLength(1)
    })

    it('does not repeat a streamed tool call, even if the stream ends with a quota error', async () => {
      await setup()
      reply = (res) => {
        res.writeHead(200, { 'content-type': 'text/event-stream' }).write('data: {"tool_call":"write"}\n\n')
        res.end('data: {"error":{"code":"insufficient_quota"}}\n\n')
      }
      expect(await (await ask()).text()).toContain('tool_call')
      expect(received).toHaveLength(1)
      expect((await keys.get(ana, box))?.label).toBe('one')
    })

    it('rejects a different model or format, and refuses to spend after revocation', async () => {
      const [id] = await setup()
      expect((await ask({ body: '{"model":"other"}' })).status).toBe(403)
      expect((await ask({ body: 'not json' })).status).toBe(400)
      expect((await ask({ headers: { 'content-encoding': 'gzip' } })).status).toBe(400)
      expect((await ask({}, bases[0], '/messages')).status).toBe(404)
      await keys.remove(ana as OrganizationAuthContext, id)
      expect((await ask()).status).toBe(401)
      expect(received).toHaveLength(0)
    })

    it('revocation after dispatch prevents any further charge', async () => {
      const [id] = await setup()
      reply = (res) => {
        void keys.remove(ana as OrganizationAuthContext, id).then(() => quota(res))
      }
      expect((await ask()).status).toBe(429)
      expect(received).toHaveLength(1)
      expect(await keys.get(ana, box)).toBeNull()
    })
  })

  it('swaps only the key, and passes the rest on byte for byte', async () => {
    // Not valid UTF-8 or JSON: the relay must not read it.
    const body = Buffer.from([0x7b, 0xff, 0x00, 0x20, 0x7d])
    reply = (res) =>
      res
        .writeHead(200, {
          'content-type': 'text/event-stream',
          'x-request-id': 'r1',
          'set-cookie': 'a=b',
          'openai-organization': 'anas-company',
        })
        .end(Buffer.from([0xfe, 0x01]))
    const response = await ask({
      body,
      headers: {
        'x-forwarded-for': '10.1.2.3',
        cookie: 'session=1',
        originator: 'codex_cli_rs',
        'openai-beta': 'responses=v1',
        'openai-organization': 'org-other',
        'openai-project': 'proj-other',
        'x-openai-actor-authorization': 'other',
      },
    })
    expect(response.status).toBe(200)
    expect(Buffer.from(await response.arrayBuffer())).toEqual(Buffer.from([0xfe, 0x01]))
    expect(response.headers.get('x-request-id')).toBe('r1')
    expect(response.headers.get('set-cookie')).toBeNull()
    expect(response.headers.get('openai-organization')).toBeNull()
    expect(received).toHaveLength(1)
    const [{ method, url, headers, body: sent }] = received
    expect([method, url, sent]).toEqual(['POST', '/v1/responses', body])
    expect(headers).toMatchObject({
      authorization: `Bearer ${REAL}`,
      originator: 'codex_cli_rs',
      'openai-beta': 'responses=v1',
    })
    for (const name of [
      'x-forwarded-for',
      'cookie',
      'openai-organization',
      'openai-project',
      'x-openai-actor-authorization',
    ])
      expect(headers).not.toHaveProperty([name])
    expect(JSON.stringify(headers)).not.toContain(key)
    expect(credential).toHaveBeenCalledWith(expect.objectContaining({ organizationId: org, userId: 'ana' }), 'openai')
  })

  it('keeps no readable key, and an earlier key stops working', async () => {
    expect(JSON.stringify(await db.query('SELECT * FROM agent_model_key'))).not.toContain(key)
    const old = key
    key = await service.issueKey(ana, box, 'openai')
    expect((await ask({ headers: { authorization: `Bearer ${old}` } })).status).toBe(401)
    expect((await ask()).status).toBe(200)
  })

  it('says when a key was issued, also when it replaces one', async () => {
    const issued = async () =>
      (await db.query('SELECT now() - issued_at < $1 AS fresh FROM agent_model_key', ['1 minute']))[0].fresh
    expect(await issued()).toBe(true)
    await db.query(`UPDATE agent_model_key SET issued_at = now() - interval '1 day'`)
    expect(await issued()).toBe(false)
    await service.issueKey(ana, box, 'openai')
    expect(await issued()).toBe(true)
  })

  it.each([
    [BoxDesiredState.DESTROYED, 0],
    [BoxDesiredState.STOPPED, 1],
  ])('when a Box is to be %s, leaves %i keys of it and every key of others', async (wanted, left) => {
    const other = `box-${randomUUID()}`
    await db.query(`INSERT INTO box VALUES ($1, $2, 'started')`, [other, org])
    await service.issueKey(ana, other, 'openai')
    await emit(
      BoxEvents.DESIRED_STATE_UPDATED,
      new BoxDesiredStateUpdatedEvent({ id: box } as Box, BoxDesiredState.STARTED, wanted),
    )
    const keys = async (id: string) => (await db.query('SELECT 1 FROM agent_model_key WHERE box_id = $1', [id])).length
    expect([await keys(box), await keys(other)]).toEqual([left, 1])
  })

  it.each([
    ['is unknown', () => (key = `blm_${'x'.repeat(43)}`)],
    ['is missing', () => (key = '')],
    ['belongs to a stopped Box', () => db.query(`UPDATE box SET state = 'stopped'`)],
    ['belongs to a deleted Box', () => db.query(`UPDATE box SET state = 'destroyed'`)],
    ['belongs to a Box that is about to be deleted', () => db.query(`UPDATE box SET "desiredState" = 'destroyed'`)],
    [
      'belongs to a Box of another organization',
      () => db.query('UPDATE box SET "organizationId" = $1', [randomUUID()]),
    ],
    ['uses the account of a person who left', () => db.query('DELETE FROM organization_user')],
    ['belongs to a suspended organization', () => db.query('UPDATE organization SET suspended = true')],
    ['has an account that is not connected', () => credential.mockRejectedValue(new AccountNotConnected())],
  ])('refuses a key that %s, before the provider hears of it', async (_, change) => {
    await change()
    const response = await ask()
    expect(response.status).toBe(401)
    expect(await response.json()).toEqual({ error: expect.objectContaining({ code: '401' }) })
    expect(received).toEqual([])
  })

  it('makes no key without an account', async () => {
    await db.query('DELETE FROM agent_account')
    await expect(service.issueKey(ana, box, 'openai')).rejects.toBeInstanceOf(AccountNotConnected)
  })

  it('deletes every key of an organization when anyone leaves it, and no other', async () => {
    const other = { organizationId: randomUUID(), userId: 'ana' }
    const theirs = `box-${randomUUID()}`
    await db.query('INSERT INTO organization VALUES ($1, false, NULL)', [other.organizationId])
    await db.query(`INSERT INTO organization_user VALUES ($1, 'ana'), ($2, 'ben')`, [other.organizationId, org])
    await db.query(`INSERT INTO box VALUES ($1, $2, 'started')`, [theirs, other.organizationId])
    await db.query(
      `INSERT INTO agent_account (org_id, user_id, provider, credential, status) VALUES ($1, 'ana', 'openai', 'sealed', 'connected')`,
      [other.organizationId],
    )
    const theirKey = await service.issueKey(other, theirs, 'openai')
    // Ben could open Ana's Box, and may have copied its key.
    await db.transaction((tx) =>
      emit(OrganizationEvents.USER_REMOVED, new OrganizationUserRemovedEvent(tx, org, 'ben')),
    )
    expect((await ask()).status).toBe(401)
    expect(received).toEqual([])
    expect((await ask({ headers: { authorization: `Bearer ${theirKey}` } })).status).toBe(200)
  })

  it.each([
    [OrganizationResourcePermission.WRITE_BOXES, 401],
    [OrganizationResourcePermission.DELETE_VOLUMES, 200],
  ])('after a member loses %s, answers a key with %i', async (permission, expected) => {
    await db.transaction((tx) =>
      emit(
        OrganizationEvents.PERMISSIONS_UNASSIGNED,
        new OrganizationResourcePermissionsUnassignedEvent(tx, org, 'ben', [permission]),
      ),
    )
    expect((await ask()).status).toBe(expected)
  })

  it('accepts the key again once a suspension has run out', async () => {
    await db.query(`UPDATE organization SET suspended = true, "suspendedUntil" = now() - interval '1 minute'`)
    expect((await ask()).status).toBe(200)
  })

  it('opens nothing but the two model routes', async () => {
    expect((await ask({}, bases[0], '/files')).status).toBe(404)
    expect((await ask({}, bases[0], '/responses/../files')).status).toBe(404)
    expect((await ask({ method: 'GET', body: undefined }, bases[0], '/models')).status).toBe(200)
    expect(received.map(({ method, url }) => `${method} ${url}`)).toEqual(['GET /v1/models'])
    process.env.AGENTS_CONSOLE_ENABLED = 'false'
    try {
      expect((await ask()).status).toBe(404)
    } finally {
      process.env.AGENTS_CONSOLE_ENABLED = 'true'
    }
  })

  describe('for a key of another provider', () => {
    /** A Box of its own, on an account of this type. The provider's addresses lead to the one on localhost. */
    const boxOn = async (type: 'anthropic' | 'openrouter' | 'grok') => {
      const { api } = KEY_PROVIDERS[type]
      const here = Object.fromEntries(Object.keys(api).map((format) => [format, `${providerUrl}/${type}`]))
      jest.replaceProperty(KEY_PROVIDERS[type], 'api', here as typeof api)
      const id = `box-${randomUUID()}`
      await db.query(`INSERT INTO box VALUES ($1, $2, 'started')`, [id, org])
      await db.query(
        `INSERT INTO agent_account (org_id, user_id, provider, credential, status) VALUES ($1, 'ana', $2, 'sealed', 'connected')`,
        [org, type],
      )
      return service.issueKey(ana, id, type)
    }
    beforeEach(() => credential.mockImplementation(async (_, type) => ({ api: 'unused', token: `key-of-${type}` })))
    afterEach(() => jest.restoreAllMocks())

    it('sends each provider its own key, in the header it expects', async () => {
      const [anthropic, openrouter] = [await boxOn('anthropic'), await boxOn('openrouter')]
      const beta = { 'anthropic-beta': 'thinking-1', cookie: 'a=b' }
      // OpenCode sends the key of the Box the way Anthropic expects a key.
      const headers = { 'content-type': 'application/json', 'x-api-key': anthropic, ...beta }
      await fetch(`${bases[0]}/messages?beta=true`, { method: 'POST', body: '{"model":"m"}', headers })
      const session = { authorization: `Bearer ${openrouter}`, 'x-opencode-session': 'ses_1' }
      await ask({ headers: session }, bases[0], '/chat/completions')
      const [one, two] = received
      expect([one.url, two.url]).toEqual(['/v1/anthropic/messages', '/v1/openrouter/chat/completions'])
      expect(one.headers).toMatchObject({
        'x-api-key': 'key-of-anthropic',
        'anthropic-version': '2023-06-01',
        'anthropic-beta': 'thinking-1',
      })
      expect(one.headers).not.toHaveProperty('authorization')
      expect(one.headers).not.toHaveProperty('cookie')
      expect(two.headers).toMatchObject({ authorization: 'Bearer key-of-openrouter', 'x-opencode-session': 'ses_1' })
      expect(two.headers).not.toHaveProperty('x-api-key')
      expect(JSON.stringify(received)).not.toMatch(/blm_/)
    })

    it('signs the whole body with an AWS access key, and holds the address to a public server', async () => {
      const fields = { region: 'eu-west-1', accessKeyId: 'AKIAIOSFODNN7EXAMPLE' }
      credential.mockImplementation(async () => ({ api: 'unused', token: 'the-secret', fields }))
      await db.query(
        `INSERT INTO agent_account (org_id, user_id, provider, credential, status) VALUES ($1, 'ana', 'bedrock', 'sealed', 'connected')`,
        [org],
      )
      const real = sending.sendToProvider
      const send = jest
        .spyOn(sending, 'sendToProvider')
        .mockImplementation((request) => real({ ...request, url: `${providerUrl}/aws`, guarded: false }))
      const headers = { authorization: `Bearer ${await service.issueKey(ana, box, 'bedrock')}` }
      // Longer than one of the blocks in which the relay holds a body.
      const body = 'x'.repeat(300_000)
      expect((await ask({ headers, body }, bases[0], '/messages')).status).toBe(200)
      expect(send.mock.calls[0][0]).toMatchObject({
        url: 'https://bedrock-runtime.eu-west-1.amazonaws.com/anthropic/v1/messages',
        guarded: true,
      })
      expect(received[0].headers).toMatchObject({
        'x-amz-content-sha256': createHash('sha256').update(body).digest('hex'),
        'anthropic-version': '2023-06-01',
        authorization: expect.stringContaining('/eu-west-1/bedrock/aws4_request'),
      })
      expect(received[0].body.toString()).toBe(body)
      expect(JSON.stringify(received[0].headers)).not.toContain('the-secret')
    })

    it.each([
      ['grok', '/responses', 400, 1],
      ['anthropic', '/messages', 400, 0],
      ['anthropic', '/messages', 401, 1],
    ] as const)('has %s checked after %s answers %i: %i times', async (provider, path, status, times) => {
      const headers = { authorization: `Bearer ${await boxOn(provider)}` }
      reply = (res) => res.writeHead(status).end('refused')
      const response = await ask({ headers }, bases[0], path)
      expect([response.status, await response.text()]).toEqual([status, 'refused'])
      expect(check).toHaveBeenCalledTimes(times)
    })

    it('refuses a format the provider does not have, before anything reaches it', async () => {
      const headers = { authorization: `Bearer ${await boxOn('anthropic')}` }
      for (const path of ['/responses', '/chat/completions'])
        expect((await ask({ headers }, bases[0], path)).status).toBe(404)
      expect((await ask({ method: 'GET', body: undefined, headers }, bases[0], '/models')).status).toBe(404)
      // OpenAI's own accounts keep the two routes they had.
      expect((await ask({}, bases[0], '/messages')).status).toBe(404)
      expect((await ask({}, bases[0], '/chat/completions')).status).toBe(404)
      expect(credential).not.toHaveBeenCalled()
      expect(received).toEqual([])
    })
  })

  it('repeats once after a 401 when the check renewed the token', async () => {
    check.mockImplementation(async () => {
      credential.mockResolvedValue({ api: providerUrl, token: 'renewed' })
    })
    reply = (res, count) => res.writeHead(count === 1 ? 401 : 200).end(String(count))
    expect(await (await ask()).text()).toBe('2')
    expect(received.map(({ headers }) => headers.authorization)).toEqual([`Bearer ${REAL}`, 'Bearer renewed'])
    expect(received[1].body).toEqual(received[0].body)
    expect(check.mock.calls).toEqual([[expect.objectContaining({ organizationId: org, userId: 'ana' }), 'openai']])
  })

  it.each<[string, () => unknown]>([
    ['finds nothing wrong', () => undefined],
    ['gets no answer', () => check.mockRejectedValue(new Error('provider down'))],
  ])('passes a 401 on when the check %s', async (_, prepare) => {
    prepare()
    reply = (res) => res.writeHead(401).end('not this way')
    const response = await ask()
    expect([response.status, await response.text(), received.length]).toEqual([401, 'not this way', 1])
  })

  it.each([400, 403, 429, 503])('passes a %i on without trying again', async (status) => {
    reply = (res) => res.writeHead(status, { 'retry-after': '7' }).end('{"error":{"code":"x"}}')
    const response = await ask()
    expect([response.status, response.headers.get('retry-after')]).toEqual([status, '7'])
    expect(received).toHaveLength(1)
  })

  it('does not follow a redirect with the credential', async () => {
    reply = (res) => res.writeHead(302, { location: `${providerUrl}/elsewhere` }).end()
    expect((await ask()).status).toBe(502)
    expect(received).toHaveLength(1)
  })

  it('refuses a request over 32 MiB, with or without a stated length', async () => {
    const large = Buffer.alloc(32 * 1024 * 1024 + 1)
    const stream = new ReadableStream({
      start(controller) {
        controller.enqueue(large)
        controller.close()
      },
    })
    const outcomes = await Promise.all(
      [{ body: large }, { body: stream, duplex: 'half' } as RequestInit].map((init) =>
        ask(init).then(
          ({ status }) => status,
          () => 'cut off',
        ),
      ),
    )
    for (const outcome of outcomes) expect([413, 'cut off']).toContain(outcome)
    expect(received).toEqual([])
    expect((await ask({ body: large.subarray(1) })).status).toBe(200)
  })

  it('keeps a body that arrives in tiny pieces in few blocks', async () => {
    const asked = jest.spyOn(services[0] as unknown as { ask: (...args: unknown[]) => unknown }, 'ask')
    const body = randomBytes(100_000)
    const { hostname, port, pathname } = new URL(bases[0])
    const socket = connect(Number(port), hostname)
    socket.write(
      `POST ${pathname}/responses HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer ${key}\r\n` +
        'Transfer-Encoding: chunked\r\n\r\n',
    )
    socket.write(
      Buffer.concat([...body].flatMap((byte) => [Buffer.from('1\r\n'), Buffer.of(byte), Buffer.from('\r\n')])),
    )
    socket.write('0\r\n\r\n')
    await new Promise((done) => socket.resume().once('close', done))
    expect(received[0].body.equals(body)).toBe(true)
    expect(asked.mock.calls[0][3]).toHaveLength(2)
    asked.mockRestore()
  })

  describe('with little memory for requests', () => {
    const block = 64 * 1024
    const neighbour: Person = { organizationId: randomUUID(), userId: 'eve' }
    let neighbourKey: string

    beforeEach(async () => {
      Object.assign(services[0], { memory: new BodyMemory(16 * block, 4 * block) })
      const theirs = `box-${randomUUID()}`
      await db.query('INSERT INTO organization VALUES ($1, false, NULL)', [neighbour.organizationId])
      await db.query(`INSERT INTO organization_user VALUES ($1, 'eve')`, [neighbour.organizationId])
      await db.query(`INSERT INTO box VALUES ($1, $2, 'started')`, [theirs, neighbour.organizationId])
      await db.query(
        `INSERT INTO agent_account (org_id, user_id, provider, credential, status) VALUES ($1, 'eve', 'openai', 'sealed', 'connected')`,
        [neighbour.organizationId],
      )
      neighbourKey = await service.issueKey(neighbour, theirs, 'openai')
    })
    afterEach(() => Object.assign(services[0], { memory: new BodyMemory(), arrivesWithin: 60_000 }))

    it('refuses an organization that holds its share, still answers another, and frees what OpenAI took', async () => {
      const waiting: ServerResponse[] = []
      let arrived = () => undefined as void
      const first = new Promise<void>((done) => (arrived = done))
      reply = (res) => {
        waiting.push(res)
        arrived()
      }
      const held = ask({ body: 'x'.repeat(3 * block) })
      await first
      reply = (res) => res.writeHead(200).end('fine')
      const refused = await ask({ body: 'x'.repeat(2 * block) })
      expect([refused.status, refused.headers.get('retry-after')]).toEqual([503, '1'])
      expect(received).toHaveLength(1)
      const theirs = await ask({ body: 'x'.repeat(2 * block), headers: { authorization: `Bearer ${neighbourKey}` } })
      expect(theirs.status).toBe(200)

      // The provider starts to answer, and is still streaming when the next request comes.
      waiting[0].writeHead(200).write('first')
      expect((await held).status).toBe(200)
      expect((await ask({ body: 'x'.repeat(4 * block) })).status).toBe(200)
      waiting[0].end()
    })

    it('counts a body without a stated length, and one that never arrives only for a while', async () => {
      const memory = new BodyMemory(16 * block, 4 * block)
      Object.assign(services[0], { memory, arrivesWithin: 2_000 })
      const endless = new ReadableStream({ start: (controller) => controller.enqueue(Buffer.alloc(3 * block)) })
      const stalled = ask({ body: endless, duplex: 'half' } as RequestInit).then(
        ({ status }) => status,
        () => 'cut off',
      )
      // Asking before it holds its share could take the room first, and the relay would refuse the stalled one instead.
      const hasRoom = () => {
        const room = memory.take(org, 2 * block)
        if (room) memory.free(org, 2 * block)
        return room
      }
      while (hasRoom()) await new Promise((next) => setTimeout(next, 5))
      expect((await ask({ body: 'x'.repeat(2 * block) })).status).toBe(503)
      expect(await stalled).toBe('cut off')
      expect((await ask({ body: 'x'.repeat(4 * block) })).status).toBe(200)
    })
  })

  it('holds 256 MiB of requests, and 64 MiB for one organization', () => {
    const MiB = 1024 * 1024
    const memory = new BodyMemory()
    for (const organization of ['a', 'b', 'c', 'd']) {
      expect(memory.take(organization, 64 * MiB)).toBe(true)
      expect(memory.take(organization, 1)).toBe(false)
    }
    expect(memory.take('e', 1)).toBe(false)
    memory.free('a', 1)
    expect(memory.take('e', 1)).toBe(true)
  })

  it('streams, answers eight requests of a Box at once on any instance, and frees the place of one that ends', async () => {
    const open: ServerResponse[] = []
    reply = (res) => {
      res.writeHead(200, { 'content-type': 'text/event-stream' }).write('data: first\n\n')
      open.push(res)
    }
    const stop = new AbortController()
    const eight = await Promise.all(
      Array.from({ length: 8 }, (_, i) => ask(i === 0 ? { signal: stop.signal } : {}, bases[i % 2])),
    )
    // Headers and the first event arrive while the provider is still answering.
    const first = await eight[1].body?.getReader().read()
    expect(Buffer.from(first?.value ?? []).toString()).toBe('data: first\n\n')
    expect((await ask({}, bases[0])).status).toBe(429)
    expect((await ask({}, bases[1])).status).toBe(429)
    expect(received).toHaveLength(8)

    // The agent hangs up: the provider is told, and the place is free.
    const closed = Promise.race(open.map((res) => new Promise((done) => res.once('close', done))))
    stop.abort()
    await closed
    let status = 429
    for (let i = 0; status === 429 && i < 50; i++) status = (await ask({}, bases[1])).status
    expect(status).toBe(200)
    for (const res of open) res.end()
    await Promise.all(eight.slice(2).map((response) => response.text()))
  })

  it('stops the request at the provider when the agent hangs up before it answers', async () => {
    const arrived = new Promise<ServerResponse>((next) => (reply = next))
    const stop = new AbortController()
    const outcome = ask({ signal: stop.signal }).catch(() => 'hung up')
    const waiting = await arrived
    const told = new Promise((done) => waiting.once('close', () => done('told')))
    stop.abort()
    expect(await outcome).toBe('hung up')
    const late = new Promise((done) => setTimeout(done, 2000, 'still waiting'))
    expect(await Promise.race([told, late])).toBe('told')
  })

  it('keeps the Box awake, and its place taken, while an answer takes long', async () => {
    let finish = () => undefined as void
    reply = (res) => {
      res.writeHead(200).write('a')
      finish = () => void res.end()
    }
    const beats: (() => void)[] = []
    const every = jest.spyOn(global, 'setInterval').mockImplementation(((beat: () => void, ms: number) => {
      if (ms === 50_000) beats.push(beat)
      return 0
    }) as never)
    try {
      const response = await ask()
      expect(active).toHaveBeenCalledTimes(1)
      expect(active).toHaveBeenCalledWith(box, expect.any(Date))
      const slot = await redis.zrange(`agent-model:slots:${box}`, 0, -1, 'WITHSCORES')
      expect(slot).toHaveLength(2)
      await new Promise((next) => setTimeout(next, 20))
      beats.forEach((beat) => beat())
      expect(active).toHaveBeenCalledTimes(2)
      await new Promise((next) => setTimeout(next, 50))
      const renewed = await redis.zrange(`agent-model:slots:${box}`, 0, -1, 'WITHSCORES')
      expect(renewed[0]).toBe(slot[0])
      expect(Number(renewed[1])).toBeGreaterThan(Number(slot[1]))
      finish()
      await response.text()
    } finally {
      every.mockRestore()
    }
    await new Promise((next) => setTimeout(next, 50))
    expect(await redis.zcard(`agent-model:slots:${box}`)).toBe(0)
  })

  it.each(['provider', 'agent'])('survives a hang-up by the %s while the account is checked', async (side) => {
    let answered: ServerResponse
    reply = (res, count) => {
      if (count > 1) return void res.writeHead(200).end('fine')
      answered = res
      res.writeHead(401).write('half an answer')
    }
    const agent = new AbortController()
    let checked: () => void
    const done = new Promise<void>((resolve) => (checked = resolve))
    check.mockImplementationOnce(async () => {
      if (side === 'agent') agent.abort()
      else answered.destroy()
      await new Promise((resolve) => setTimeout(resolve, 200))
      checked()
    })
    await ask({ signal: agent.signal })
      .then((response) => response.text())
      .catch(() => undefined)
    await done
    expect(await (await ask()).text()).toBe('fine')
  })

  describe('with the real accounts service', () => {
    let accounts: AgentAccountsService
    let real: string
    const keys = randomBytes(32).toString('base64')
    const status = async (provider = 'openai') =>
      (await accounts.list(ana)).find((account) => account.provider === provider)?.status

    beforeEach(async () => {
      real = `sk-${randomUUID()}`
      const settings: Record<string, string> = {
        'agentAccounts.encryptionKeys': keys,
        'agentAccounts.openaiRedirectUri': 'http://127.0.0.1:3001/callback',
        'agentAccounts.openaiApiUrl': providerUrl,
      }
      const read = (name: string) => settings[name]
      accounts = new AgentAccountsService(
        db,
        { get: read, getOrThrow: read } as unknown as TypedConfigService,
        new OpenAiClient(),
      )
      credential.mockImplementation((...args: Parameters<typeof accounts.credential>) => accounts.credential(...args))
      check.mockImplementation((...args: Parameters<typeof accounts.test>) => accounts.test(...args))
      reply = (res) => res.writeHead(200).end('{"data":[{"id":"gpt-6"}]}')
      await accounts.connectKey(ana, 'openai', real)
      received = []
    })

    it('never lets the request of one Box cost its owner the account', async () => {
      const other = `box-${randomUUID()}`
      await db.query(`INSERT INTO box VALUES ($1, $2, 'started')`, [other, org])
      const otherKey = await service.issueKey(ana, other, 'openai')
      // The provider refuses what this Box wrote, although the credential is fine.
      const list = reply
      reply = (res, count) =>
        received[count - 1].body.includes('foreign') ? void res.writeHead(401).end('mismatch') : list(res, count)
      const refused = await ask({ body: 'foreign' })
      expect([refused.status, await refused.text()]).toEqual([401, 'mismatch'])
      expect(await status()).toBe('connected')
      expect((await ask({ headers: { authorization: `Bearer ${otherKey}` } })).status).toBe(200)
      expect(received.at(-1)?.headers.authorization).toBe(`Bearer ${real}`)
    })

    it('expires the account when the provider refuses the credential itself', async () => {
      reply = (res) => res.writeHead(401).end('invalid key')
      const response = await ask()
      expect(response.status).toBe(401)
      expect(await response.text()).toContain('Connect it again')
      expect(await status()).toBe('expired')

      // A new sign-in is enough: the same agent carries on.
      reply = (res) => res.writeHead(200).end('{"data":[]}')
      await accounts.connectKey(ana, 'openai', real)
      expect((await ask()).status).toBe(200)
    })

    it('never accepts a key from before the account was removed', async () => {
      await accounts.remove(ana, 'openai')
      await accounts.connectKey(ana, 'openai', real)
      received = []
      expect((await ask()).status).toBe(401)
      expect(received).toEqual([])
      key = await service.issueKey(ana, box, 'openai')
      expect((await ask()).status).toBe(200)
    })

    describe('and a ChatGPT plan', () => {
      let refresh: jest.SpyInstance

      beforeEach(async () => {
        const plan = { clientId: 'c', subject: 's', idToken: 'i', access: 'old', refresh: 'r1' }
        const binding = JSON.stringify([org, 'ana', 'chatgpt'])
        const sealed = new SealingKeys(keys, 'KEYS').seal(JSON.stringify(plan), binding)
        await db.query(
          `INSERT INTO agent_account (org_id, user_id, provider, credential, status) VALUES ($1, 'ana', 'chatgpt', $2, 'connected')`,
          [org, sealed],
        )
        // Its tokens only go to OpenAI's real address, which this test must not call.
        jest.spyOn(accounts as unknown as { api: () => string }, 'api').mockReturnValue(providerUrl)
        refresh = jest
          .spyOn(OpenAiClient.prototype, 'refresh')
          .mockResolvedValue({ access: 'new', refresh: 'r2', expiresIn: 3600 } as never)
        jest.spyOn(OpenAiClient.prototype, 'revoke').mockResolvedValue(true)
        key = await service.issueKey(ana, box, 'chatgpt')
      })
      afterEach(() => jest.restoreAllMocks())

      it('keeps both Box keys through one ChatGPT reconnect and revokes both on disconnect', async () => {
        const other = `box-${randomUUID()}`
        await db.query(`INSERT INTO box VALUES ($1, $2, 'started')`, [other, org])
        const otherKey = await service.issueKey(ana, other, 'chatgpt')
        expect(otherKey).not.toBe(key)
        const askBoth = async () => {
          received = []
          const first = await ask()
          const second = await ask({ headers: { authorization: `Bearer ${otherKey}` } }, bases[1])
          return [first.status, second.status]
        }
        expect(await askBoth()).toEqual([200, 200])
        expect(received.map((r) => r.headers.authorization)).toEqual(['Bearer old', 'Bearer old'])

        const exchange = jest.spyOn(OpenAiClient.prototype, 'exchange').mockResolvedValue({
          subject: 's',
          idToken: 'i2',
          access: 'reconnected',
          refresh: 'r3',
          expiresIn: 3600,
        })
        const { state } = Object.fromEntries(new URL(await accounts.startSignIn(ana)).searchParams)
        await accounts.completeSignIn(ana, { code: 'approved', state })
        expect(exchange).toHaveBeenCalledWith(expect.objectContaining({ clientId: 'c' }), 'approved')
        expect(await askBoth()).toEqual([200, 200])
        expect(received.map((r) => r.headers.authorization)).toEqual(['Bearer reconnected', 'Bearer reconnected'])

        await accounts.remove(ana, 'chatgpt')
        expect(await askBoth()).toEqual([401, 401])
        expect(received).toEqual([])
      })

      it.each([
        ['renews a token that ran out, and sends the request again', 'Bearer old', 200, 'connected'],
        ['expires the plan when the new token is refused too', 'Bearer', 401, 'expired'],
      ])('%s', async (_, bad, expected, state) => {
        reply = (res, count) =>
          received[count - 1].headers.authorization?.startsWith(bad)
            ? res.writeHead(401).end('no')
            : res.writeHead(200).end('{"models":[]}')
        expect((await ask()).status).toBe(expected)
        expect(refresh).toHaveBeenCalledTimes(1)
        expect(await status('chatgpt')).toBe(state)
      })

      describe('from a one-time code', () => {
        let codes: boolean

        beforeEach(async () => {
          codes = true
          const plan = { clientId: 'c', kind: 'codex', subject: 's', idToken: 'i', access: 'old', refresh: 'r1' }
          const sealed = new SealingKeys(keys, 'KEYS').seal(
            JSON.stringify({ ...plan, chatgptAccount: 'acct-ana' }),
            JSON.stringify([org, 'ana', 'chatgpt', 'codex']),
          )
          await db.query(`UPDATE agent_account SET credential = $1 WHERE provider = 'chatgpt'`, [sealed])
          jest.spyOn(accounts as unknown as { codexApi: () => string }, 'codexApi').mockReturnValue(providerUrl)
          jest.spyOn(accounts, 'usesCodes').mockImplementation(() => codes)
        })

        it('names the ChatGPT account itself, whatever the Box sends', async () => {
          const forged = { 'ChatGPT-Account-ID': 'acct-eve', 'x-codex-window-id': 'w' }
          expect((await ask({ headers: forged })).status).toBe(200)
          expect(received[0]).toMatchObject({
            url: '/v1/responses',
            headers: { authorization: 'Bearer old', 'chatgpt-account-id': 'acct-ana', 'x-codex-window-id': 'w' },
          })
          await ask({ method: 'GET', body: undefined }, bases[0], '/models')
          expect(received[1]).toMatchObject({
            url: '/v1/models?client_version=0.177.4',
            headers: { 'chatgpt-account-id': 'acct-ana' },
          })
        })

        it('passes a 403 on and keeps the account', async () => {
          reply = (res) => res.writeHead(403, { 'content-type': 'text/html' }).end('Just a moment...')
          expect((await ask()).status).toBe(403)
          expect(refresh).not.toHaveBeenCalled()
          expect(await status('chatgpt')).toBe('connected')
        })

        it('stops at the next request once codes are off, or the account is removed', async () => {
          codes = false
          const off = await ask()
          expect(off.status).toBe(403)
          expect(await off.text()).toContain('turned off')
          codes = true
          expect((await ask()).status).toBe(200)
          received = []
          await accounts.remove(ana, 'chatgpt')
          expect((await ask()).status).toBe(401)
          expect(received).toEqual([])
        })
      })

      it('stops when a second member joins, before the provider hears of it', async () => {
        expect((await ask()).status).toBe(200)
        received = []
        await db.query(`INSERT INTO organization_user VALUES ($1, 'ben')`, [org])
        const response = await ask()
        expect(response.status).toBe(403)
        expect(await response.text()).toContain('only member')
        expect(received).toEqual([])
      })
    })
  })

  it('still answers when activity cannot be recorded', async () => {
    active.mockRejectedValue(new Error('no database'))
    expect((await ask()).status).toBe(200)
  })
})
