// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import type { INestApplication } from '@nestjs/common'
import { EventEmitter2, EventEmitterModule } from '@nestjs/event-emitter'
import { Test } from '@nestjs/testing'
import Redis from 'ioredis'
import { createHash, randomBytes, randomUUID } from 'node:crypto'
import { createServer, type IncomingHttpHeaders, type Server, type ServerResponse } from 'node:http'
import { type AddressInfo, connect } from 'node:net'
import { DataSource } from 'typeorm'
import { AccountNotConnected, AgentAccountsService, type Person } from '../agent-accounts/agent-accounts.service'
import { KEY_PROVIDERS } from '../agent-accounts/key-providers'
import { OpenAiClient } from '../agent-accounts/openai.client'
import * as sending from '../agent-accounts/provider-request'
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
    await db.query(
      'CREATE TABLE box (id varchar PRIMARY KEY, "organizationId" uuid, state text, "desiredState" text DEFAULT \'started\')',
    )
    const runner = db.createQueryRunner()
    await new AgentConsole1798000000000().up(runner)
    await new AddAgentAccountsAndStarts1798210800000().up(runner)
    await new AddAgentAccountTypes1798416000000().up(runner)
    await runner.release()
    await db.query('CREATE UNIQUE INDEX ON organization_user ("organizationId", "userId")')
    redis = new Redis({ host: process.env.REDIS_HOST, port: Number(process.env.REDIS_PORT || 6379) })
    const accounts = { credential, test: check } as unknown as AgentAccountsService
    // Two API instances that share the database and Redis.
    for (let i = 0; i < 2; i++) {
      service = new AgentModelService(db, redis, accounts, { updateLastActivityAt: active } as unknown as BoxService)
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
