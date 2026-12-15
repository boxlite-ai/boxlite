/// <reference lib="es2024.promise" />
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { once } from 'node:events'
import { createServer, request, type IncomingMessage, type Server } from 'node:http'
import type { AddressInfo } from 'node:net'
import { buffer } from 'node:stream/consumers'
import { type ExecutionContext, type INestApplication } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { AllExceptionsFilter } from '../filters/all-exceptions.filter'
import { BoxService } from '../box/services/box.service'
import { RunnerService } from '../box/services/runner.service'
import { BoxAutoResumeService } from '../box/services/box-auto-resume.service'
import { TunnelService } from '../box/services/tunnel.service'
import { OrganizationService } from '../organization/services/organization.service'
import { BoxliteProxyController } from './boxlite-proxy.controller'
import { RunnerProxyAgents } from './runner-proxy-agents'

jest.mock('http-proxy-middleware', () =>
  process.getBuiltinModule('node:module').createRequire(__filename)('http-proxy-middleware'),
)

// The Runner's files route names the class of a failure in a nested envelope, `NotFoundError` style.
const errorType = (code: string) =>
  code[0].toUpperCase() + code.slice(1).replace(/_([a-z])/g, (_match, letter: string) => letter.toUpperCase()) + 'Error'

async function startRunner(id: string) {
  const uploading = Promise.withResolvers<void>()
  const waiting = Promise.withResolvers<void>()
  const cancelled = Promise.withResolvers<void>()
  const received: { method: string; path: string; authorization?: string; body: Buffer }[] = []
  const download = Buffer.from([0xff, id.charCodeAt(0), 0])
  const server = createServer(async (req, res) => {
    if (req.url?.endsWith('/files?path=stalled')) {
      res.writeHead(404, { 'content-type': 'application/json' })
      res.write('{')
      res.once('close', cancelled.resolve)
      return
    }
    if (req.url?.endsWith('/executions/reset')) return req.socket.destroy()
    if (req.url?.endsWith('/executions/invalid-response')) return req.socket.end('invalid HTTP response')
    if (req.url?.endsWith('/executions/empty-message')) {
      res.writeHead(409, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ message: '', error: 'legacy text' }))
      return
    }
    if (req.url?.endsWith('/executions/no-resize/resize')) {
      res.writeHead(400, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ error: { message: 'TTY resize is unavailable', code: 'unsupported' } }))
      return
    }
    // Unanchored: the box id is part of every Runner path, so `a-error-401` stages an answer where the route has
    // no free segment. A suffix is the code a nested envelope names, as given, valid or not.
    const failure = /error-(\d+)(?:-([A-Za-z_]+))?/.exec(req.url ?? '')
    if (failure) {
      res.writeHead(Number(failure[1]), { 'content-type': 'application/json', 'x-test-runner': id })
      res.end(
        JSON.stringify(
          failure[2]
            ? {
                error: {
                  message: 'Runner failed',
                  type: errorType(failure[2]),
                  code: failure[2],
                  request_id: 'request-' + id,
                },
              }
            : { error: 'Runner failed' },
        ),
      )
      return
    }
    if (req.method === 'PUT') req.once('data', uploading.resolve)
    if (req.url?.endsWith('/executions/cancel')) {
      res.once('close', cancelled.resolve)
      waiting.resolve()
      return
    }
    const body = await buffer(req)
    received.push({ method: req.method!, path: req.url!, authorization: req.headers.authorization, body })
    const isDownload = req.method === 'GET' && req.url?.includes('/files?')
    res.setHeader('x-test-runner', id)
    res.setHeader('x-content-type-options', 'nosniff')
    res.setHeader('content-type', isDownload ? 'application/octet-stream' : 'text/plain; charset=utf-8')
    if (req.url?.endsWith('/executions/unavailable')) res.statusCode = 503
    res.end(isDownload ? download : id + ' ' + req.method + ' ' + req.url)
  })
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  const url = 'http://127.0.0.1:' + (server.address() as AddressInfo).port
  return { server, url, received, download, uploading, waiting, cancelled }
}

function beginUpload(url: string, id: string) {
  const bytes = Buffer.from([0, id.charCodeAt(0), 0xff, 0x80])
  const client = request(url, {
    method: 'PUT',
    headers: {
      authorization: 'Bearer caller',
      'content-type': 'application/octet-stream',
      'content-length': bytes.length,
    },
    signal: AbortSignal.timeout(8000),
  })
  const response = once(client, 'response').then(async ([res]: [IncomingMessage]) => ({
    status: res.statusCode,
    body: (await buffer(res)).toString(),
  }))
  client.write(bytes.subarray(0, 2))
  return { bytes, response, finish: () => client.end(bytes.subarray(2)) }
}

function operations(id: string): [method: string, path: string, body?: object][] {
  const execution = '/executions/exec-' + id
  return [
    ['POST', '/exec', { command: '/bin/echo', args: [id] }],
    ['GET', '/executions'],
    ['GET', execution],
    ['POST', execution + '/signal', { signal: id === 'a' ? 2 : 15 }],
    ['POST', execution + '/resize', { cols: id === 'a' ? 80 : 120, rows: 24 }],
    ['DELETE', execution],
    ['GET', '/files?path=%2Fdownload-' + id],
    ['GET', '/metrics'],
    ['POST', '/ssh', { accounts: [{ login: 'user-' + id }] }],
    ['GET', '/ssh'],
    ['POST', '/ssh/enable'],
    ['DELETE', '/ssh'],
  ]
}

describe('HTTP runner proxy isolation', () => {
  let app: INestApplication
  let root: string
  let findBox: jest.Mock
  const ids = ['a', 'b'] as const
  let runners: Record<string, Awaited<ReturnType<typeof startRunner>>>

  beforeEach(async () => {
    runners = { a: await startRunner('a'), b: await startRunner('b') }
    findBox = jest.fn(async (id: string) => ({
      id: 'internal-' + id,
      runnerId: id[0],
      state: 'started',
      desiredState: 'started',
      autoResume: false,
    }))
    const module = await Test.createTestingModule({
      controllers: [BoxliteProxyController],
      providers: [
        {
          provide: BoxService,
          useValue: {
            findStartedExecAdmissionById: async () => null,
            findOneByIdOrName: findBox,
            updateLastActivityAt: async () => undefined,
          },
        },
        {
          provide: RunnerService,
          useValue: {
            findOne: async (id: string) => ({ apiUrl: runners[id].url, apiKey: 'key-' + id }),
          },
        },
        { provide: BoxAutoResumeService, useValue: {} },
        { provide: TunnelService, useValue: {} },
        { provide: OrganizationService, useValue: { assertOrganizationIsNotSuspended: jest.fn() } },
        RunnerProxyAgents,
      ],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate(ctx: ExecutionContext) {
          ctx.switchToHttp().getRequest().user = { organizationId: 'org', organization: { id: 'org' } }
          return true
        },
      })
      .overrideGuard(OrganizationResourceActionGuard)
      .useValue({ canActivate: () => true })
      .compile()
    app = module.createNestApplication()
    app.setGlobalPrefix('api')
    app.useGlobalFilters(new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never))
    await app.listen(0, '127.0.0.1')
    root = (await app.getUrl()) + '/api/v1/boxes/'
  })

  afterEach(async () => {
    if (app) {
      const server: Server = app.getHttpServer()
      server.closeAllConnections()
      await app.close()
    }
    await Promise.all(
      Object.values(runners).map(({ server }) => {
        const closed = once(server, 'close')
        server.close()
        server.closeAllConnections()
        return closed
      }),
    )
  })

  it.each([
    [500, '', 500, 'internal'],
    [500, '-upstream_unavailable', 503, 'upstream_unavailable'],
    [503, '', 503, 'upstream_unavailable'],
    [504, '', 504, 'timeout'],
  ] as const)('normalizes Runner %s%s to %s with code %s', async (upstream, suffix, status, code) => {
    const result = await fetch(root + 'a/executions/error-' + upstream + suffix)
    expect(result.status).toBe(status)
    expect(result.headers.get('x-test-runner')).toBe('a')
    expect(await result.json()).toEqual({ error: result.statusText, message: 'Runner failed', code })
  })

  it('bounds a stalled file error body and closes the Runner response', async () => {
    const result = await fetch(root + 'a/files?path=stalled', { signal: AbortSignal.timeout(4000) })
    expect(result.status).toBe(404)
    expect(await result.json()).toMatchObject({ code: 'not_found' })
    await runners.a.cancelled.promise
  })

  it('keeps an explicit empty message ahead of the legacy error string', async () => {
    const result = await fetch(root + 'a/executions/empty-message')
    expect(result.status).toBe(409)
    expect(await result.json()).toMatchObject({ message: '', code: 'invalid_state' })
  })

  it('answers a Runner that refuses the platform credential as 502', async () => {
    const result = await fetch(root + 'a/executions/error-401')
    expect(result.status).toBe(502)
    expect(result.headers.get('x-test-runner')).toBe('a')
    expect(await result.json()).toMatchObject({ message: expect.any(String), code: 'upstream_unavailable' })
  })

  it.each(['reset', 'invalid-response'])('returns a JSON upstream error for %s', async (fault) => {
    const result = await fetch(root + 'a/executions/' + fault)
    expect(result.status).toBe(502)
    expect(await result.json()).toMatchObject({ error: 'Bad Gateway', code: 'upstream_unavailable' })
  })

  // Exec control keeps the hosted shape, whatever envelope the Runner used.
  it('preserves a Runner 400 refusal for resize', async () => {
    const result = await fetch(root + 'a/executions/no-resize/resize', { method: 'POST' })
    expect(result.status).toBe(400)
    expect(await result.json()).toEqual({
      error: 'Bad Request',
      message: 'TTY resize is unavailable',
      code: 'unsupported',
    })
  })

  it.each([
    ['PUT', '/files', ''],
    ['GET', '/files?path=%2Fsrc', '-unauthenticated'],
    ['GET', '/metrics', ''],
    ['POST', '/ssh', '-unauthenticated'],
    ['POST', '/ssh/enable', ''],
    ['DELETE', '/ssh', '-unauthenticated'],
  ])('answers a Runner that refuses the platform credential on %s %s%s as 502', async (method, path, code) => {
    const result = await fetch(root + 'a-error-401' + code + path, {
      method,
      ...(method === 'PUT' && { body: 'archive' }),
    })
    expect(result.status).toBe(502)
    expect(result.headers.get('x-test-runner')).toBe('a')
    // The Runner's own sentence ("Runner failed") stays with the platform, bare or in a valid envelope.
    const body = await result.text()
    expect(result.headers.get('content-length')).toBe(String(Buffer.byteLength(body)))
    expect(JSON.parse(body)).toEqual({ error: 'Bad Gateway', message: 'Bad Gateway', code: 'upstream_unavailable' })
  })

  // Files, metrics and SSH keep the envelope the Runner declared, where SDKs read the class of a copy
  // refusal, a reaped session or an unavailable Runner. A transient 503 still carries Retry-After.
  it.each([
    ['GET', '/files?path=%2Fsrc', 'error-400-unsupported', 400, 'unsupported', null],
    ['GET', '/files?path=%2Fsrc', 'error-409-already_exists', 409, 'already_exists', null],
    ['GET', '/files?path=%2Fsrc', 'error-410-session_reaped', 410, 'session_reaped', null],
    ['GET', '/metrics', 'error-503-upstream_unavailable', 503, 'upstream_unavailable', '5'],
    ['POST', '/ssh', 'error-503-upstream_unavailable', 503, 'upstream_unavailable', '5'],
    ['DELETE', '/ssh', 'error-409-already_exists', 409, 'already_exists', null],
  ])(
    'keeps the Runner envelope for %s %s %s as %s %s with Retry-After %s',
    async (method, path, staged, status, code, retryAfter) => {
      const result = await fetch(root + 'a-' + staged + path, { method })
      expect(result.status).toBe(status)
      expect(result.headers.get('x-test-runner')).toBe('a')
      expect(result.headers.get('retry-after')).toBe(retryAfter)
      expect(await result.json()).toEqual({
        error: { message: 'Runner failed', type: errorType(code), code, request_id: 'request-a' },
      })
    },
  )

  // A sentence, or an envelope naming no valid class, takes the hosted shape: the status supplies its
  // code, and a transient 503 its Retry-After.
  it.each([
    ['GET', '/metrics', 'error-404', 404, 'not_found', null],
    ['GET', '/files?path=%2Fsrc', 'error-503', 503, 'upstream_unavailable', '5'],
    ['GET', '/files?path=%2Fsrc', 'error-404-BadCode', 404, 'not_found', null],
  ])('answers Runner %s %s %s as %s %s with Retry-After %s', async (method, path, staged, status, code, retryAfter) => {
    const result = await fetch(root + 'a-' + staged + path)
    expect(result.status).toBe(status)
    expect(result.headers.get('retry-after')).toBe(retryAfter)
    expect(await result.json()).toEqual({ error: result.statusText, message: 'Runner failed', code })
  })

  it.each(['GET', 'PUT', 'DELETE', 'OPTIONS'])('forwards %s exec unchanged', async (method) => {
    const result = await fetch(root + 'a/exec', { method })
    expect(result.status).toBe(200)
    expect(await result.text()).toBe(`a ${method} /v1/boxes/internal-a/exec`)
  })

  it.each(['/executions/exec-a/signal', '/executions/exec-a/resize'])(
    'forwards GET %s to the Runner without changing the method',
    async (path) => {
      const result = await fetch(root + 'a' + path)
      expect(result.status).toBe(200)
      expect(await result.text()).toBe('a GET /v1/boxes/internal-a' + path)
    },
  )

  it('keeps the server close-listener count stable across 100 completed forwards', async () => {
    let first = 0
    for (let i = 0; i < 100; i++) {
      const id = ids[i % ids.length]
      const response = await fetch(root + id + '/metrics')
      expect(response.status).toBe(200)
      expect(await response.text()).toBe(id + ' GET /v1/boxes/internal-' + id + '/metrics')
      if (i === 0) first = app.getHttpServer().listenerCount('close')
    }
    expect(app.getHttpServer().listenerCount('close')).toBe(first)
  })

  it('isolates every HTTP route across two runners while both binary uploads are open', async () => {
    const uploads = ids.map((id) => beginUpload(root + id + '/files?path=%2Fupload-' + id, id))
    try {
      await Promise.all(ids.map((id) => runners[id].uploading.promise))
      await Promise.all(
        ids.flatMap((id) =>
          operations(id).map(async ([method, path, json]) => {
            const runner = runners[id]
            const upstream = '/v1/boxes/internal-' + id + path
            const body = json && JSON.stringify(json)
            const response = await fetch(root + id + path, {
              method,
              body,
              headers: { authorization: 'Bearer caller', ...(body ? { 'content-type': 'application/json' } : {}) },
            })
            expect(response.status).toBe(200)
            expect(response.headers.get('x-test-runner')).toBe(id)
            expect(response.headers.get('x-content-type-options')).toBe('nosniff')
            expect(response.headers.get('content-type')).toBe(
              path.startsWith('/files?') ? 'application/octet-stream' : 'text/plain; charset=utf-8',
            )
            const bytes = Buffer.from(await response.arrayBuffer())
            expect(bytes).toEqual(
              path.startsWith('/files?') ? runner.download : Buffer.from(id + ' ' + method + ' ' + upstream),
            )
            expect(runner.received).toContainEqual({
              method,
              path: upstream,
              authorization: 'Bearer key-' + id,
              body: Buffer.from(body ?? ''),
            })
          }),
        ),
      )
    } finally {
      uploads.forEach((upload) => upload.finish())
      await Promise.all(uploads.map((upload) => upload.response))
    }
    for (const [i, id] of ids.entries()) {
      const path = '/v1/boxes/internal-' + id + '/files?path=%2Fupload-' + id
      expect(await uploads[i].response).toEqual({ status: 200, body: id + ' PUT ' + path })
      expect(runners[id].received).toContainEqual({
        method: 'PUT',
        path,
        authorization: 'Bearer key-' + id,
        body: uploads[i].bytes,
      })
      expect(runners[id].received).toHaveLength(operations(id).length + 1)
    }
  })

  it('keeps an upload alive when a concurrent request fails or is cancelled', async () => {
    const upload = beginUpload(root + 'a/files?path=held', 'a')
    const controller = new AbortController()
    try {
      await runners.a.uploading.promise
      const pending = fetch(root + 'b/executions/cancel', { signal: controller.signal })
      await runners.b.waiting.promise
      const failure = await fetch(root + 'b/executions/unavailable')
      expect(failure.status).toBe(503)
      expect(failure.headers.get('content-type')).toContain('application/json')
      expect(await failure.json()).toMatchObject({ code: 'upstream_unavailable' })
      controller.abort()
      await expect(pending).rejects.toMatchObject({ name: 'AbortError' })
      await runners.b.cancelled.promise
    } finally {
      controller.abort()
      upload.finish()
      await upload.response
    }
    expect(await upload.response).toEqual({ status: 200, body: 'a PUT /v1/boxes/internal-a/files?path=held' })
    expect(runners.a.received[0].body).toEqual(upload.bytes)
  })
})
