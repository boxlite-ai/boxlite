// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import type { INestApplication } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import Redis from 'ioredis'
import { randomBytes, randomUUID } from 'node:crypto'
import { createServer, type IncomingHttpHeaders, type Server, type ServerResponse } from 'node:http'
import type { AddressInfo } from 'node:net'
import { DataSource } from 'typeorm'
import { AccountNotConnected, AgentAccountsService } from '../agent-accounts/agent-accounts.service'
import { OpenAiClient } from '../agent-accounts/openai.client'
import type { BoxService } from '../box/services/box.service'
import type { TypedConfigService } from '../config/typed-config.service'
import { useApiBodyParsers } from '../mcp/mcp-body'
import { AddAgentAccounts1798203600000 } from '../migrations/pre-deploy/1798203600000-add-agent-accounts-migration'
import { AddAgentModelKey1798207200000 } from '../migrations/pre-deploy/1798207200000-add-agent-model-key-migration'
import { AgentModelController } from './agent-model.controller'
import { AgentModelService } from './agent-model.service'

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
  let service: AgentModelService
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
    await db.query('CREATE TABLE organization_user ("organizationId" uuid, "userId" varchar)')
    await db.query('CREATE TABLE box (id varchar PRIMARY KEY, "organizationId" uuid, owner_id varchar, state text)')
    const runner = db.createQueryRunner()
    await new AddAgentAccounts1798203600000().up(runner)
    await new AddAgentModelKey1798207200000().up(runner)
    await runner.release()
    await db.query('CREATE UNIQUE INDEX ON organization_user ("organizationId", "userId")')
    redis = new Redis({ host: process.env.REDIS_HOST, port: Number(process.env.REDIS_PORT || 6379) })
    const accounts = { credential, test: check } as unknown as AgentAccountsService
    // Two API instances that share the database and Redis.
    for (let i = 0; i < 2; i++) {
      service = new AgentModelService(db, redis, accounts, { updateLastActivityAt: active } as unknown as BoxService)
      const module = await Test.createTestingModule({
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
    await db.query(`INSERT INTO box VALUES ($1, $2, 'ana', 'started')`, [box, org])
    key = await service.issueKey(box, 'openai')
  })
  afterEach(() => redis.del(`agent-model:slots:${box}`))

  const ask = (init: RequestInit = {}, base = bases[0], path = '/responses') =>
    fetch(base + path, {
      method: 'POST',
      body: '{"model":"m", "input":"hi"}',
      ...init,
      headers: { 'content-type': 'application/json', authorization: `Bearer ${key}`, ...init.headers },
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
    key = await service.issueKey(box, 'openai')
    expect((await ask({ headers: { authorization: `Bearer ${old}` } })).status).toBe(401)
    expect((await ask()).status).toBe(200)
  })

  it.each([
    ['is unknown', () => (key = `blm_${'x'.repeat(43)}`)],
    ['is missing', () => (key = '')],
    ['belongs to a stopped Box', () => db.query(`UPDATE box SET state = 'stopped'`)],
    ['belongs to a deleted Box', () => db.query(`UPDATE box SET state = 'destroyed'`)],
    ['belongs to a Box without an owner', () => db.query('UPDATE box SET owner_id = NULL')],
    ['has an owner who left', () => db.query('DELETE FROM organization_user')],
    ['belongs to a suspended organization', () => db.query('UPDATE organization SET suspended = true')],
    ['has an account that was removed', () => credential.mockRejectedValue(new AccountNotConnected())],
  ])('refuses a key that %s, before the provider hears of it', async (_, change) => {
    await change()
    const response = await ask()
    expect(response.status).toBe(401)
    expect(await response.json()).toEqual({ error: expect.objectContaining({ code: '401' }) })
    expect(received).toEqual([])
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
    const ana = { organizationId: org, userId: 'ana' }
    let accounts: AgentAccountsService
    let real: string
    const status = async () => (await accounts.list(ana)).find((account) => account.provider === 'openai')?.status

    beforeEach(async () => {
      real = `sk-${randomUUID()}`
      const settings: Record<string, string> = {
        'agentAccounts.encryptionKeys': randomBytes(32).toString('base64'),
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
      await accounts.connectKey(ana, real)
      received = []
    })

    it('never lets the request of one Box cost its owner the account', async () => {
      const other = `box-${randomUUID()}`
      await db.query(`INSERT INTO box VALUES ($1, $2, 'ana', 'started')`, [other, org])
      const otherKey = await service.issueKey(other, 'openai')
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
    })
  })

  it('still answers when activity cannot be recorded', async () => {
    active.mockRejectedValue(new Error('no database'))
    expect((await ask()).status).toBe(200)
  })
})
