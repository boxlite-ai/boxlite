/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import assert from 'node:assert/strict'
import { randomUUID } from 'node:crypto'
import { once } from 'node:events'
import { gzipSync, gunzipSync } from 'node:zlib'
import { createServer, request, type IncomingMessage, type Server, type ServerResponse } from 'node:http'
import type { AddressInfo } from 'node:net'
import { setTimeout as delay } from 'node:timers/promises'
import { ConflictException, ExecutionContext, INestApplication, UnauthorizedException } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { AUDIT_CONTEXT_KEY } from '../audit/decorators/audit.decorator'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { BoxAutoResumeService } from '../box/services/box-auto-resume.service'
import { billingAdmission } from '../box/services/billing-admission'
import { BoxService } from '../box/services/box.service'
import { RunnerService } from '../box/services/runner.service'
import { BodyParserErrorModule } from '../common/modules/body-parser-error.module'
import { AllExceptionsFilter } from '../filters/all-exceptions.filter'
import { useApiBodyParsers } from '../mcp/mcp-body'
import { OrganizationService } from '../organization/services/organization.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { BoxModels } from '../agent-model/box-models.service'
import { AgentConsoleController, AgentIndex } from './agent-console'
import { BoxliteProxyController } from './boxlite-proxy.controller'
import { RunnerProxyAgents } from './runner-proxy-agents'
import { RequestReplayInterceptor } from './request-replay.interceptor'

// Load the real ESM proxy using the Node loader used in production.
jest.mock('http-proxy-middleware', () =>
  process.getBuiltinModule('node:module').createRequire(__filename)('http-proxy-middleware'),
)

function deferred<T>() {
  let resolve: (value: T) => void
  const promise = new Promise<T>((done) => {
    resolve = done
  })
  return { promise, resolve: (value: T) => resolve(value) }
}

describe('hosted Agent proxy', () => {
  let app: INestApplication
  let runnerToken: string
  let runner: Server
  let base: string
  let reply: (req: IncomingMessage, res: ServerResponse, body: string) => void
  let calls: number
  const running = {
    id: 'real-box',
    organizationId: 'org',
    runnerId: 'runner',
    state: 'started',
    desiredState: 'started',
    autoResume: false,
    autoStop: 0,
  }
  const lookup = jest.fn()
  const resume = jest.fn()
  const activity = jest.fn().mockResolvedValue(undefined)
  const boxModels = { check: jest.fn(), offered: jest.fn() }

  beforeAll(async () => {
    runner = createServer(async (req, res) => {
      calls++
      const chunks = []
      for await (const chunk of req) chunks.push(chunk)
      const body = Buffer.concat(chunks)
      reply(req, res, (req.headers['content-encoding'] === 'gzip' ? gunzipSync(body) : body).toString())
    })
    runner.listen(0, '127.0.0.1')
    await once(runner, 'listening')
    const apiUrl = `http://127.0.0.1:${(runner.address() as AddressInfo).port}`
    const module = await Test.createTestingModule({
      imports: [BodyParserErrorModule],
      // Registered in the module's order: the first match answers a URL.
      controllers: [AgentConsoleController, BoxliteProxyController],
      providers: [
        RunnerProxyAgents,
        { provide: BoxModels, useValue: boxModels },
        {
          provide: AgentIndex,
          useValue: {
            observe: jest.fn(),
            list: async (org: string) => ({ items: [{ org }] }),
            rename: async (
              org: string,
              box: string,
              agent: string,
              title: string,
              sync: (title: string) => Promise<void>,
            ) => {
              await sync(title)
              return { org, box, agent, title }
            },
          },
        },
        { provide: BoxService, useValue: { findOneByIdOrName: lookup, updateLastActivityAt: activity } },
        { provide: RunnerService, useValue: { findOne: async () => ({ apiUrl, apiKey: runnerToken }) } },
        { provide: BoxAutoResumeService, useValue: { ensureReady: resume } },
        { provide: OrganizationService, useValue: { findOne: async (id: string) => ({ id }) } },
        { provide: OrganizationUserService, useValue: { findOneCached: async () => ({ role: 'member' }) } },
        { provide: getRedisConnectionToken(), useValue: { get: async () => null, set: async () => 'OK' } },
      ],
    })
      .useMocker(() => ({}))
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate(context: ExecutionContext) {
          const req = context.switchToHttp().getRequest()
          if (req.headers['x-anonymous']) throw new UnauthorizedException()
          req.user = {
            userId: 'caller',
            role: 'user',
            organizationId: 'org',
            apiKey: {
              organizationId: 'org',
              permissions: req.headers['x-read-only'] ? [] : ['write:boxes'],
            },
          }
          return true
        },
      })
      .compile()
    app = module.createNestApplication({ bodyParser: false })
    useApiBodyParsers(app)
    app.setGlobalPrefix('api')
    app.useGlobalFilters(new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never))
    app.useGlobalInterceptors(new RequestReplayInterceptor({} as never))
    await app.listen(0, '127.0.0.1')
    base = (await app.getUrl()) + '/api/v1/default/boxes/my-box/agents'
  })
  beforeEach(() => {
    runnerToken = randomUUID()
    calls = 0
    activity.mockClear()
    resume.mockClear()
    boxModels.check.mockReset()
    boxModels.offered.mockReset()
    lookup.mockResolvedValue(running)
    reply = (req, res, body) =>
      res.end(JSON.stringify({ method: req.method, url: req.url, headers: req.headers, body }))
  })
  afterAll(async () => {
    await app?.close()
    runner?.closeAllConnections()
    if (runner?.listening) await new Promise<void>((resolve) => runner.close(() => resolve()))
  })
  afterEach(() => billingAdmission.replace([]))

  describe('console routes', () => {
    const old = process.env.AGENTS_CONSOLE_ENABLED
    beforeEach(() => {
      process.env.AGENTS_CONSOLE_ENABLED = 'true'
    })
    afterEach(() => {
      if (old === undefined) delete process.env.AGENTS_CONSOLE_ENABLED
      else process.env.AGENTS_CONSOLE_ENABLED = old
    })
    it.each(['/ses_1/status', '/ses_1/turns', '/ses_1/turns/msg_1/items'])(
      'has no route that reads %s',
      async (suffix) => {
        expect((await fetch(base + suffix)).status).toBe(404)
        expect(calls).toBe(0)
      },
    )
    it('sends a scoped rename to the authorized Runner', async () => {
      const received = jest.fn()
      reply = (req, res, body) => {
        received(req.url, req.method, req.headers.authorization, body)
        res.end('{}')
      }
      const result = await fetch(base + '/ses_1', {
        method: 'PATCH',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ title: 'demo' }),
      })
      expect(result.status).toBe(200)
      expect(received).toHaveBeenCalledWith(
        '/v1/boxes/real-box/agents/ses_1',
        'PATCH',
        'Bearer ' + runnerToken,
        '{"title":"demo"}',
      )
      expect(await result.json()).toEqual({ org: 'org', box: 'real-box', agent: 'ses_1', title: 'demo' })
    })
    it('promotes only the requested turn on the resolved Box', async () => {
      const result = await fetch(base + '/ses_1/turns/msg_a/promote', { method: 'POST' })
      expect(result.status).toBe(200)
      expect(await result.json()).toMatchObject({
        method: 'POST',
        url: '/v1/boxes/real-box/agents/ses_1/turns/msg_a/promote',
      })
      expect(calls).toBe(1)
      expect(activity).toHaveBeenCalledWith('real-box', expect.any(Date))
    })
    it('takes a queued turn back on the resolved Box, also when billing is restricted', async () => {
      billingAdmission.replace(['org'])
      const result = await fetch(base + '/ses_1/turns/msg_a/remove', { method: 'POST' })
      expect(result.status).toBe(200)
      expect(await result.json()).toMatchObject({
        method: 'POST',
        url: '/v1/boxes/real-box/agents/ses_1/turns/msg_a/remove',
      })
      expect(calls).toBe(1)
    })
    it('blocks promotion before contacting the Runner when billing is restricted', async () => {
      billingAdmission.replace(['org'])
      const result = await fetch(base + '/ses_1/turns/msg_a/promote', { method: 'POST' })
      expect(result.status).toBe(403)
      expect(calls).toBe(0)
    })
    it.each([
      ['PATCH', '/ses_1'],
      ['POST', '/ses_1/turns/msg_a/promote'],
      ['POST', '/ses_1/turns/msg_a/remove'],
    ])('refuses read-only access to %s %s', async (method, suffix) => {
      const result = await fetch(base + suffix, { method, headers: { 'x-read-only': 'true' } })
      expect(result.status).toBe(403)
      expect(calls).toBe(0)
    })
    it('lists the organization index beside the per-Box list', async () => {
      const index = await fetch(base.replace('/boxes/my-box/agents', '/agents'))
      expect(await index.json()).toEqual({ items: [{ org: 'org' }] })
      const box = await fetch(base + '?agent=codex')
      expect(await box.json()).toMatchObject({ url: '/v1/boxes/real-box/agents?agent=codex' })
    })
    it('keeps the preview routes private when disabled', async () => {
      delete process.env.AGENTS_CONSOLE_ENABLED
      const rename = { method: 'PATCH', headers: { 'Content-Type': 'application/json' }, body: '{"title":"demo"}' }
      expect((await fetch(base + '/ses_1', rename)).status).toBe(404)
      for (const action of ['promote', 'remove'])
        expect((await fetch(base + '/ses_1/turns/msg_a/' + action, { method: 'POST' })).status).toBe(404)
      expect(calls).toBe(0)
    })
  })

  it.each(['', '/a/turns', '/a/turns/t/steer', '/a/requests/r/respond'])(
    'refuses new Agent work on a billing-blocked Box at agents%s',
    async (suffix) => {
      billingAdmission.replace(['org'])
      const result = await fetch(base + suffix, { method: 'POST' })
      expect(result.status).toBe(403)
      expect(calls).toBe(0)
    },
  )

  describe('models', () => {
    const reported = [
      { id: 'p/a', name: 'A', reasoning_levels: ['low'] },
      { id: 'p/b', name: 'B', reasoning_levels: [] },
    ]
    beforeEach(() => {
      reply = (_req, res) => res.end(JSON.stringify({ models: reported }))
    })

    it.each([
      ['ses_1', ['p/b', 'p/new', 'p/a'], [reported[1], reported[0]]],
      ['codex_1', ['p/new', 'p/a'], [{ id: 'p/new', name: 'p/new', reasoning_levels: [] }, reported[0]]],
      ['ses_1', [], []],
    ])('offers %s only what its account has, in the order of the account', async (agent, offered, models) => {
      boxModels.offered.mockResolvedValue(offered)
      const result = await fetch(`${base}/${agent}/models`)
      expect(result.status).toBe(200)
      expect(await result.json()).toEqual({ models })
      expect(boxModels.offered).toHaveBeenCalledWith('real-box', agent)
      expect(activity).not.toHaveBeenCalled()
    })

    it('forwards the list of an agent whose Box has no key of ours', async () => {
      const result = await fetch(base + '/ses_1/models')
      expect(await result.json()).toEqual({ models: reported })
    })

    it('keeps the failure of the Runner', async () => {
      boxModels.offered.mockResolvedValue(['p/a'])
      reply = (_req, res) => res.writeHead(409, { 'content-type': 'application/json' }).end('{"message":"stopped"}')
      const result = await fetch(base + '/ses_1/models')
      expect([result.status, await result.json()]).toEqual([409, { message: 'stopped' }])
    })

    it('reports a Runner that does not answer like the other agent routes', async () => {
      boxModels.offered.mockResolvedValue(['p/a'])
      reply = (req) => void req.socket.destroy()
      const result = await fetch(base + '/ses_1/models')
      expect(result.status).toBe(503)
      expect(await result.json()).toMatchObject({
        error: { code: 'upstream_unavailable', message: 'Runner unavailable' },
      })
    })

    it('refuses the list without permission to use Boxes', async () => {
      const result = await fetch(base + '/ses_1/models', { headers: { 'x-read-only': 'true' } })
      expect(result.status).toBe(403)
      expect(calls).toBe(0)
    })

    it('sends no message with a model that the key of the Box does not allow', async () => {
      // A body that the API did not read may name any model.
      boxModels.check.mockImplementation(async (_box, _agent, message) => {
        if (!message || message.options?.model === 'p/b') throw new ConflictException('no')
      })
      const send = (model: string, type = 'application/json') =>
        fetch(base + '/ses_1/turns', {
          method: 'POST',
          headers: { 'Content-Type': type },
          body: JSON.stringify({ text: 'hi', options: { model } }),
        })
      expect((await send('p/b')).status).toBe(409)
      for (const type of ['text/plain', 'application/vnd.x+json', 'application/x-www-form-urlencoded']) {
        expect((await send('p/b', type)).status).toBe(409)
        expect(boxModels.check).toHaveBeenLastCalledWith('real-box', 'ses_1', undefined)
      }
      expect(calls).toBe(0)
      expect((await send('p/a')).status).toBe(200)
      expect(calls).toBe(1)
      expect(boxModels.check).toHaveBeenLastCalledWith('real-box', 'ses_1', { text: 'hi', options: { model: 'p/a' } })
    })
  })

  it('preserves the image failure when Agent work requires a ready Box', async () => {
    lookup.mockResolvedValueOnce({ ...running, state: 'error', failureCode: 'image_pull_failed' })
    const result = await fetch(base + '/a/turns', { method: 'POST' })
    expect(result.status).toBe(422)
    expect(await result.json()).toMatchObject({ error: { type: 'ImageError', code: 'image_pull_failed' } })
  })

  it('refuses new Agent work when billing blocks during Box readiness', async () => {
    lookup.mockResolvedValue({ ...running, state: 'stopped', desiredState: 'stopped', autoResume: true })
    const entered = deferred<void>()
    const ready = deferred<void>()
    resume.mockImplementationOnce(() => {
      entered.resolve()
      return ready.promise
    })
    const result = fetch(base + '/a/turns', { method: 'POST', signal: AbortSignal.timeout(5000) })
    await entered.promise
    billingAdmission.replace(['org'])
    ready.resolve()
    expect((await result).status).toBe(403)
    expect(calls).toBe(0)
  })

  it('allows Agent cleanup on a running Box when billing is blocked', async () => {
    billingAdmission.replace(['org'])
    for (const suffix of ['/a/close', '/a/turns/t/interrupt']) {
      expect((await fetch(base + suffix, { method: 'POST' })).status).toBe(200)
    }
    expect(calls).toBe(2)
    expect(activity).not.toHaveBeenCalled()
  })

  it('preserves insufficient balance when automatic resume is blocked', async () => {
    billingAdmission.replace(['org'])
    lookup.mockResolvedValue({ ...running, state: 'stopped', desiredState: 'stopped', autoResume: true })
    const blocked = await fetch(base + '/a')
    expect(blocked.status).toBe(403)
    expect(await blocked.json()).toMatchObject({
      error: { type: 'InsufficientBalanceError', code: 'insufficient_balance' },
    })
    expect(resume).not.toHaveBeenCalled()
    expect(calls).toBe(0)
  })

  it.each([
    ['', '/a%2Bb'],
    ['/a%2Bb/turns', '/a%2Bb/turns/t%25'],
    ['/a%2Bb/turns/', '/a%2Bb/turns/t%25'],
  ])('returns a followable Location after creating at agents%s', async (suffix, member) => {
    const runnerLocation = '/v1/boxes/real-box/agents' + member
    reply = (req, res) => {
      if (req.method === 'POST') res.writeHead(201, { location: runnerLocation })
      res.end(req.url)
    }
    const created = await fetch(base + suffix + '?trace=create', { method: 'POST' })
    expect(created.status).toBe(201)
    const location = created.headers.get('location')
    assert(location)
    const target = new URL(location, created.url)
    const followed = await fetch(target)
    expect(followed.status).toBe(200)
    expect(await followed.text()).toBe(runnerLocation)
    expect(target.href).toBe(base + member)
    const externalRequest = new URL(created.url)
    externalRequest.pathname = externalRequest.pathname.replace(/^\/api/, '')
    expect(new URL(location, externalRequest).pathname).toBe(target.pathname.replace(/^\/api/, ''))
  })

  it('keeps event streams off the connection pool used for Agent control requests', async () => {
    const ports: number[] = []
    reply = (req, res) => {
      const port = req.socket.remotePort
      assert(port !== undefined)
      ports.push(port)
      res.end()
    }
    for (const suffix of ['/a', '/a/events', '/a']) {
      const response = await fetch(base + suffix, { signal: AbortSignal.timeout(5000) })
      expect(response.status).toBe(200)
      await response.arrayBuffer()
    }
    expect(ports).toHaveLength(3)
    expect(ports[2]).toBe(ports[0])
    expect(ports[1]).not.toBe(ports[0])
  })

  it.each([
    ['POST', ''],
    ['GET', '/a%2Fb'],
    ['POST', '/a%2Fb/close'],
    ['POST', '/a%2Fb/turns'],
    ['GET', '/a%2Fb/turns/t%25'],
    ['GET', '/a%2Fb/events?turn_id=t%2B1'],
    ['POST', '/a%2Fb/requests/r%2Fq/respond'],
    ['POST', '/a%2Fb/turns/t%25/steer'],
    ['POST', '/a%2Fb/turns/t%25/interrupt'],
  ])('forwards %s agents%s to its runner Box', async (method, suffix) => {
    const body = method === 'POST' ? '{"test":false}' : undefined
    const res = await fetch(base + suffix, {
      method,
      headers: {
        'Content-Type': 'application/json',
        Authorization: `Bearer ${randomUUID()}`,
        'Idempotency-Key': 'adapter-key',
        'Last-Event-ID': 'cursor',
        'X-Request-Id': 'trace',
      },
      body,
    })
    expect(res.status).toBe(200)
    expect(await res.json()).toMatchObject({
      method,
      url: '/v1/boxes/real-box/agents' + suffix,
      body: body ?? '',
      headers: {
        authorization: `Bearer ${runnerToken}`,
        'idempotency-key': 'adapter-key',
        'last-event-id': 'cursor',
        'x-request-id': 'trace',
      },
    })
    expect(lookup).toHaveBeenCalledWith('my-box', 'org')
    expect(calls).toBe(1)
    expect(activity).toHaveBeenCalledWith('real-box', expect.any(Date))
  })

  it.each([false, true])('preserves JSON integers at runner precision (compressed: %s)', async (compressed) => {
    const body = '{"text":"","options":{"mode":"reject","data":{"n":9007199254740993,"child":null}}}'
    const res = await fetch(base + '/session/turns', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', ...(compressed && { 'Content-Encoding': 'gzip' }) },
      body: compressed ? gzipSync(body) : body,
    })
    expect(res.status).toBe(200)
    const forwarded = await res.json()
    expect(forwarded.body).toBe(body)
  })

  it.each([
    ['utf-8', Buffer.from('\uFEFF{"text":"hello"}', 'utf8')],
    ['utf-16le', Buffer.from('{"text":"hello"}', 'utf16le')],
  ] as const)('sends validated %s JSON as runner-readable UTF-8', async (charset, body) => {
    const res = await fetch(base + '/session/turns', {
      method: 'POST',
      headers: { 'content-type': 'application/json; charset=' + charset },
      body,
    })
    expect(res.status).toBe(200)
    const forwarded = await res.json()
    expect(forwarded.body).toBe('{"text":"hello"}')
    expect(forwarded.headers['content-type']).toBe('application/json; charset=utf-8')
  })

  it('leaves duplicate Agent fields available to runner validation', async () => {
    const body = '{"text":"first","text":"second"}'
    reply = (_req, res, payload) => {
      const duplicate = (payload.match(/"text"/g) ?? []).length > 1
      res.writeHead(duplicate ? 400 : 201)
      res.end(payload)
    }
    const res = await fetch(base + '/session/turns', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body,
    })
    expect(res.status).toBe(400)
    expect(await res.text()).toBe(body)
  })

  it('audits six mutations on response completion', () => {
    const actions = {
      createAgent: 'create_agent',
      closeAgent: 'close_agent',
      sendAgentTurn: 'send_agent_turn',
      respondAgentRequest: 'respond_agent_request',
      steerAgentTurn: 'steer_agent_turn',
      interruptAgentTurn: 'interrupt_agent_turn',
    }
    for (const [method, action] of Object.entries(actions)) {
      expect(Reflect.getMetadata(AUDIT_CONTEXT_KEY, BoxliteProxyController.prototype[method])).toMatchObject({
        action,
        completion: 'response',
      })
    }
    for (const method of ['getAgent', 'getAgentTurn', 'getAgentEvents']) {
      expect(Reflect.getMetadata(AUDIT_CONTEXT_KEY, BoxliteProxyController.prototype[method])).toBeUndefined()
    }
  })

  it('gates reads by permission and Box readiness before dispatch', async () => {
    const anonymous = await fetch(base + '/a', { headers: { 'x-anonymous': 'yes' } })
    expect(anonymous.status).toBe(401)
    expect(await anonymous.json()).toMatchObject({ error: { code: 'unauthenticated' } })
    const denied = await fetch(base + '/a', { headers: { 'x-read-only': 'yes' } })
    expect(denied.status).toBe(403)
    expect(await denied.json()).toMatchObject({ error: { code: 'permission_denied' } })
    lookup.mockResolvedValue({ ...running, state: 'stopped', desiredState: 'stopped' })
    expect((await fetch(base + '/a')).status).toBe(409)
    lookup.mockResolvedValue(undefined)
    expect((await fetch(base + '/a')).status).toBe(404)
    expect(calls).toBe(0)
  })
  it.each(['?agent=opencode&pageSize=2', '/a/state', '/a/items?pageToken=t'])(
    'reads %s from a running Box without activity and never wakes one',
    async (path) => {
      const res = await fetch(base + path)
      expect(res.status).toBe(200)
      expect(await res.json()).toMatchObject({ method: 'GET', url: `/v1/boxes/real-box/agents${path}` })
      expect(calls).toBe(1)
      for (const autoResume of [true, false]) {
        for (const box of [
          { state: 'stopped', desiredState: 'stopped' },
          { state: 'started', desiredState: 'stopped' },
          { state: 'stopped', desiredState: 'started' },
        ]) {
          lookup.mockResolvedValue({ ...running, ...box, autoResume, autoStop: 60 })
          expect((await fetch(base + path)).status).toBe(409)
        }
      }
      expect((await fetch(base + path, { headers: { 'x-read-only': 'yes' } })).status).toBe(403)
      expect(calls).toBe(1)
      expect(resume).not.toHaveBeenCalled()
      expect(activity).not.toHaveBeenCalled()
    },
  )
  it.each([
    [400, '{', 'invalid_argument'],
    [413, JSON.stringify('x'.repeat(110_000)), 'resource_exhausted'],
  ] as const)('returns the Agent envelope for parser status %s', async (status, body, code) => {
    const res = await fetch(base, { method: 'POST', headers: { 'content-type': 'application/json' }, body })
    expect(res.status).toBe(status)
    expect(await res.json()).toMatchObject({ error: { code } })
    expect(calls).toBe(0)
  })
  it('awaits auto-resume before sending an Agent request', async () => {
    lookup.mockResolvedValue({ ...running, state: 'stopped', desiredState: 'stopped', autoResume: true })
    const entered = deferred<void>()
    const ready = deferred<void>()
    resume.mockImplementationOnce(() => {
      entered.resolve()
      return ready.promise
    })
    const response = fetch(base + '/a')
    try {
      await entered.promise
      expect(calls).toBe(0)
    } finally {
      ready.resolve()
    }
    expect((await response).status).toBe(200)
    expect(calls).toBe(1)
  })
  it('preserves the status, body and headers of a runner rejection', async () => {
    const body = '{"error":{"code":"not_found","message":"unknown agent"}}'
    reply = (_req, res) => {
      res.writeHead(404, { 'content-type': 'application/json', 'x-runner': 'agent' })
      res.end(body)
    }
    const result = await fetch(base + '/different/events')
    expect(result.status).toBe(404)
    expect(result.headers.get('x-runner')).toBe('agent')
    expect(await result.text()).toBe(body)
  })
  it('preserves opaque ID boundaries and the raw query at the runner', async () => {
    const origin = new URL(base)
    // Supply the HTTP request target directly so the test client does not normalize dot segments.
    const path = '/%2e/turns/%2e%2e?tag=a%2Fb&tag=%2B'
    const result = await new Promise<string>((resolve, reject) => {
      request({ hostname: origin.hostname, port: origin.port, path: origin.pathname + path }, (res) => {
        let body = ''
        res.setEncoding('utf8').on('data', (chunk) => {
          body += chunk
        })
        res.once('end', () => resolve(body))
        res.once('error', reject)
      })
        .once('error', reject)
        .end()
    })
    expect(JSON.parse(result).url).toBe('/v1/boxes/real-box/agents/./turns/..?tag=a%2Fb&tag=%2B')
  })
  it('closes the runner and stops activity when the client cancels before headers', async () => {
    lookup.mockResolvedValue({ ...running, autoStop: 0.1 })
    const received = deferred<ServerResponse>()
    reply = (_req, res) => received.resolve(res)
    const abort = new AbortController()
    const response = fetch(base + '/a/events', { signal: abort.signal })
    const rejected = expect(response).rejects.toMatchObject({ name: 'AbortError' })
    try {
      const upstream = await received.promise
      const closed = once(upstream, 'close')
      abort.abort()
      await Promise.all([closed, rejected])
      const count = activity.mock.calls.length
      await delay(150)
      expect(activity).toHaveBeenCalledTimes(count)
    } finally {
      abort.abort()
    }
  })
  it('signals a broken stream when the runner disconnects after headers', async () => {
    const received = deferred<ServerResponse>()
    reply = (_req, res) => {
      received.resolve(res)
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.write('data: start\n\n')
    }
    const res = await fetch(base + '/a/events')
    assert(res.body)
    const stream = res.body.getReader()
    expect(new TextDecoder().decode((await stream.read()).value)).toBe('data: start\n\n')
    const upstream = await received.promise
    upstream.destroy()
    await expect(stream.read()).rejects.toThrow()
  })
  it('reports uncertain submission once when the runner drops the connection', async () => {
    reply = (req) => req.socket.destroy()
    const res = await fetch(base + '/a/turns', { method: 'POST' })
    expect(res.status).toBe(503)
    expect(await res.json()).toMatchObject({
      error: { code: 'upstream_unavailable', message: expect.stringContaining('unknown') },
    })
    expect(calls).toBe(1)
  })
  it('delivers runner headers before the first event, then forwards bytes and closes upstream', async () => {
    const received = deferred<ServerResponse>()
    reply = (_req, res) => {
      received.resolve(res)
      res.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8', 'x-runner': 'ready' })
      res.flushHeaders()
    }
    const abort = new AbortController()
    try {
      const response = await fetch(base + '/a/events', { signal: abort.signal })
      expect(response.headers.get('x-runner')).toBe('ready')
      assert(response.body)
      const reader = response.body.getReader()
      const upstream = await received.promise
      const closed = once(upstream, 'close')
      for (const bytes of [': heartbeat\n\n', 'data: next\n\n']) {
        upstream.write(bytes)
        expect(new TextDecoder().decode((await reader.read()).value)).toBe(bytes)
      }
      abort.abort()
      await closed
    } finally {
      abort.abort()
    }
  })
})
