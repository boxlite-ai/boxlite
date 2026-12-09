/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import assert from 'node:assert/strict'
import { randomUUID } from 'node:crypto'
import { once } from 'node:events'
import { gzipSync, gunzipSync } from 'node:zlib'
import { createServer, request, type IncomingMessage, type Server, type ServerResponse } from 'node:http'
import type { AddressInfo } from 'node:net'
import { setTimeout as delay } from 'node:timers/promises'
import { ExecutionContext, INestApplication, UnauthorizedException } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { OpenFeature, TypedInMemoryProvider } from '@openfeature/server-sdk'
import { AUDIT_CONTEXT_KEY } from '../audit/decorators/audit.decorator'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { BoxAutoResumeService } from '../box/services/box-auto-resume.service'
import { BoxService } from '../box/services/box.service'
import { RunnerService } from '../box/services/runner.service'
import { BodyParserErrorModule } from '../common/modules/body-parser-error.module'
import { AllExceptionsFilter } from '../filters/all-exceptions.filter'
import { useApiBodyParsers } from '../mcp/mcp-body'
import { OrganizationService } from '../organization/services/organization.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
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
    runnerId: 'runner',
    state: 'started',
    desiredState: 'started',
    autoResume: false,
    autoStop: 0,
  }
  const lookup = jest.fn()
  const resume = jest.fn()
  const activity = jest.fn().mockResolvedValue(undefined)
  const setFlag = (enabled: boolean) =>
    OpenFeature.setProviderAndWait(
      new TypedInMemoryProvider({
        agent_api: { variants: { enabled }, defaultVariant: 'enabled', disabled: false },
      }),
    )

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
      controllers: [BoxliteProxyController],
      providers: [
        RunnerProxyAgents,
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
  beforeEach(async () => {
    await setFlag(true)
    runnerToken = randomUUID()
    calls = 0
    activity.mockClear()
    resume.mockClear()
    lookup.mockResolvedValue(running)
    reply = (req, res, body) =>
      res.end(JSON.stringify({ method: req.method, url: req.url, headers: req.headers, body }))
  })
  afterAll(async () => {
    await app?.close()
    runner?.closeAllConnections()
    if (runner?.listening) await new Promise<void>((resolve) => runner.close(() => resolve()))
    await OpenFeature.clearProviders()
  })

  it('keeps event streams off the connection pool used for Agent control requests', async () => {
    const ports: number[] = []
    reply = (req, res) => {
      ports.push(req.socket.remotePort!)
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
    ['GET', '?pageSize=2&pageToken=abc'],
    ['GET', '/a%2Fb/turns?pageSize=1'],
    ['DELETE', '/a%2Fb'],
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
    await setFlag(false)
    expect((await fetch(base + suffix, { method })).status).toBe(404)
    expect(calls).toBe(1)
  })

  it.each(['', '/a/turns'])('refreshes Box activity on each page of agents%s', async (collection) => {
    reply = (req, res) => res.end(JSON.stringify(req.url?.includes('pageToken') ? {} : { next_page_token: 'next' }))
    const url = base + collection + '?pageSize=1'
    const first = await (await fetch(url)).json()
    expect(activity).toHaveBeenCalledTimes(1)
    const second = await fetch(url + '&pageToken=' + encodeURIComponent(first.next_page_token))
    expect(second.status).toBe(200)
    await second.text()
    expect(calls).toBe(2)
    expect(activity).toHaveBeenCalledTimes(2)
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

  it('audits seven mutations on response completion', () => {
    const actions = {
      createAgent: 'create_agent',
      deleteAgent: 'delete_agent',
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
    for (const method of ['listAgents', 'listAgentTurns', 'getAgent', 'getAgentTurn', 'getAgentEvents']) {
      expect(Reflect.getMetadata(AUDIT_CONTEXT_KEY, BoxliteProxyController.prototype[method])).toBeUndefined()
    }
  })

  it('gates reads by permission, flag and Box readiness before dispatch', async () => {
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
  it.each([
    [400, '{', 'invalid_argument'],
    [413, JSON.stringify('x'.repeat(110_000)), 'resource_exhausted'],
  ] as const)('returns the Agent envelope for parser status %s', async (status, body, code) => {
    const res = await fetch(base, { method: 'POST', headers: { 'content-type': 'application/json' }, body })
    expect(res.status).toBe(status)
    expect(await res.json()).toMatchObject({ error: { code } })
    expect(calls).toBe(0)
  })
  it.each([
    ['GET', '/a'],
    ['GET', ''],
    ['GET', '/a/turns'],
    ['DELETE', '/a'],
  ])('awaits auto-resume before sending %s agents%s', async (method, suffix) => {
    lookup.mockResolvedValue({ ...running, state: 'stopped', desiredState: 'stopped', autoResume: true })
    const entered = deferred<void>()
    const ready = deferred<void>()
    resume.mockImplementationOnce(() => {
      entered.resolve()
      return ready.promise
    })
    const response = fetch(base + suffix, { method })
    try {
      await entered.promise
      expect(calls).toBe(0)
    } finally {
      ready.resolve()
    }
    expect((await response).status).toBe(200)
    expect(calls).toBe(1)
  })
  it.each([
    ['GET', ''],
    ['GET', '/a/turns'],
    ['DELETE', '/a'],
  ])('rejects %s agents%s for a stopped Box with resume disabled', async (method, suffix) => {
    lookup.mockResolvedValue({ ...running, state: 'stopped', desiredState: 'stopped', autoResume: false })
    expect((await fetch(base + suffix, { method })).status).toBe(409)
    expect(resume).not.toHaveBeenCalled()
    expect(calls).toBe(0)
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
  it.each([
    ['POST', '/a/turns'],
    ['DELETE', '/a'],
  ])('reports uncertain %s once when the runner drops the connection', async (method, suffix) => {
    reply = (req) => req.socket.destroy()
    const res = await fetch(base + suffix, { method })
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
