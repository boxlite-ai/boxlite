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

async function startRunner(id: string) {
  const uploading = Promise.withResolvers<void>()
  const waiting = Promise.withResolvers<void>()
  const cancelled = Promise.withResolvers<void>()
  const received: { method: string; path: string; authorization?: string; body: Buffer }[] = []
  const download = Buffer.from([0xff, id.charCodeAt(0), 0])
  const server = createServer(async (req, res) => {
    if (req.url?.endsWith('/executions/reset')) return req.socket.destroy()
    if (req.url?.endsWith('/executions/invalid-response')) return req.socket.end('invalid HTTP response')
    if (req.url?.endsWith('/executions/no-resize/resize')) {
      res.writeHead(400, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ error: { message: 'TTY resize is unavailable', code: 'unsupported' } }))
      return
    }
    const failure = /\/executions\/error-(\d+)(?:-([a-z_]+))?$/.exec(req.url ?? '')
    if (failure) {
      res.writeHead(Number(failure[1]), { 'content-type': 'application/json', 'x-test-runner': id })
      res.end(
        JSON.stringify(
          failure[2] ? { error: { message: 'Runner failed', code: failure[2] } } : { error: 'Runner failed' },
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
  const ids = ['a', 'b'] as const
  let runners: Record<string, Awaited<ReturnType<typeof startRunner>>>

  beforeEach(async () => {
    runners = { a: await startRunner('a'), b: await startRunner('b') }
    const module = await Test.createTestingModule({
      controllers: [BoxliteProxyController],
      providers: [
        {
          provide: BoxService,
          useValue: {
            findStartedExecAdmissionById: async () => null,
            findOneByIdOrName: async (id: string) => ({
              id: 'internal-' + id,
              runnerId: id,
              state: 'started',
              desiredState: 'started',
              autoResume: false,
            }),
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
  ] as const)('[R061] normalizes Runner %s%s to %s with code %s', async (upstream, suffix, status, code) => {
    const result = await fetch(root + 'a/executions/error-' + upstream + suffix)
    expect(result.status).toBe(status)
    expect(result.headers.get('x-test-runner')).toBe('a')
    expect(await result.json()).toMatchObject({ message: expect.any(String), code })
  })

  it('[R065] answers a Runner that refuses the platform credential as 502', async () => {
    const result = await fetch(root + 'a/executions/error-401')
    expect(result.status).toBe(502)
    expect(result.headers.get('x-test-runner')).toBe('a')
    expect(await result.json()).toMatchObject({ message: expect.any(String), code: 'upstream_unavailable' })
  })

  it.each([
    ['R072', 'reset'],
    ['R082', 'invalid-response'],
  ])('[%s] returns a JSON upstream error for %s', async (_row, fault) => {
    const result = await fetch(root + 'a/executions/' + fault)
    expect(result.status).toBe(502)
    expect(await result.json()).toMatchObject({ code: 'upstream_unavailable' })
  })

  it('[R079] reports an unsupported TTY resize as 501', async () => {
    const result = await fetch(root + 'a/executions/no-resize/resize', { method: 'POST' })
    expect(result.status).toBe(501)
    expect(await result.json()).toMatchObject({ code: 'unsupported' })
  })

  it.each(['/exec', '/executions/exec-a/signal', '/executions/exec-a/resize'])(
    '[R075] rejects GET %s with Allow: POST',
    async (path) => {
      const result = await fetch(root + 'a' + path)
      expect(result.status).toBe(405)
      expect(result.headers.get('allow')).toBe('POST')
      expect(await result.json()).toMatchObject({ code: 'invalid_argument' })
      expect(runners.a.received).toHaveLength(0)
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
