/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ExecutionContext, INestApplication } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import type { Request } from 'express'
import { once } from 'node:events'
import { createServer, request as httpRequest, type Server, type ServerResponse } from 'node:http'
import type { AddressInfo } from 'node:net'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { BoxAutoResumeService } from '../box/services/box-auto-resume.service'
import { billingAdmission } from '../box/services/billing-admission'
import { BoxService } from '../box/services/box.service'
import { RunnerService } from '../box/services/runner.service'
import { TunnelService } from '../box/services/tunnel.service'
import { TypedConfigService } from '../config/typed-config.service'
import { useApiBodyParsers } from '../mcp/mcp-body'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { OrganizationService } from '../organization/services/organization.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { BoxliteProxyController } from './boxlite-proxy.controller'
import { replayPolicy } from './request-replay-policy'
import { RunnerProxyAgents } from './runner-proxy-agents'

jest.mock('http-proxy-middleware', () =>
  process.getBuiltinModule('node:module').createRequire(__filename)('http-proxy-middleware'),
)

describe('Hosted file upload sessions', () => {
  const uploadId = 'fc6a15e2-8242-465c-8705-659188297cac'
  const publicRoot = '/api/v1/org-1/boxes/alias/file-uploads'
  const canonicalRoot = '/api/v1/org-1/boxes/box-id/file-uploads'
  const unprefixedRoot = '/api/v1/boxes/alias/file-uploads'
  const unprefixedCanonicalRoot = '/api/v1/boxes/box-id/file-uploads'
  const privateRoot = '/v1/boxes/box-id/file-uploads'
  const exposedHeaders = ['Upload-Offset', 'Location', 'Retry-After']
  const findBox = jest.fn(async () => ({
    id: 'box-id',
    organizationId: 'org-1',
    runnerId: 'runner-id',
    autoResume: true,
    state: 'started',
    desiredState: 'started',
  }))
  const updateLastActivityAt = jest.fn(async () => undefined)
  const ensureReady = jest.fn(async () => undefined)
  const findRunner = jest.fn()
  let runner: Server
  let app: INestApplication
  let base: string
  let enabled: boolean
  let suspended: boolean
  let oldRunner: boolean
  let createResponse: ((response: ServerResponse) => void) | undefined
  let patchResponse: ((response: ServerResponse) => void) | undefined
  let notifyChunkStart: (() => void) | undefined
  const received: { path: string; body: Buffer; headers: Record<string, unknown> }[] = []

  beforeAll(async () => {
    runner = createServer(async (request, response) => {
      const chunks: Buffer[] = []
      for await (const chunk of request) {
        chunks.push(chunk)
        if (request.method === 'PATCH') notifyChunkStart?.()
      }
      received.push({
        path: request.url ?? '',
        body: Buffer.concat(chunks),
        headers: request.headers,
      })
      if (oldRunner) {
        response.writeHead(404, { 'Content-Type': 'text/plain; charset=utf-8' }).end('404 page not found')
      } else if (request.url === privateRoot) {
        if (createResponse) {
          createResponse(response)
        } else {
          response
            .writeHead(201, { 'Content-Type': 'application/json' })
            .end(JSON.stringify({ upload_id: uploadId, chunk_size_bytes: 1048576 }))
        }
      } else if (request.method === 'GET' || request.method === 'HEAD') {
        response
          .writeHead(200, {
            'Content-Type': 'application/json; charset=utf-8',
            'Cache-Control': 'no-store',
            ...(request.method === 'HEAD' ? { 'Upload-Offset': '3' } : {}),
          })
          .end(request.method === 'HEAD' ? undefined : JSON.stringify({ state: 'receiving', next_offset: 3 }))
      } else if (request.method === 'PATCH' && patchResponse) {
        patchResponse(response)
      } else {
        response.writeHead(204, request.method === 'PATCH' ? { 'Upload-Offset': '3' } : {}).end()
      }
    })
    runner.listen(0, '127.0.0.1')
    await once(runner, 'listening')
    const apiUrl = `http://127.0.0.1:${(runner.address() as AddressInfo).port}`
    findRunner.mockResolvedValue({ apiUrl, apiKey: 'runner-secret' })
    const module = await Test.createTestingModule({
      controllers: [BoxliteProxyController],
      providers: [
        {
          provide: BoxService,
          useValue: { findOneByIdOrName: findBox, updateLastActivityAt },
        },
        { provide: RunnerService, useValue: { findOne: findRunner } },
        { provide: BoxAutoResumeService, useValue: { ensureReady } },
        { provide: TunnelService, useValue: {} },
        RunnerProxyAgents,
        { provide: TypedConfigService, useValue: { get: () => enabled } },
        {
          provide: OrganizationService,
          useValue: {
            findOne: async (id: string) => ({ id, suspended }),
            assertOrganizationIsNotSuspended: OrganizationService.prototype.assertOrganizationIsNotSuspended,
          },
        },
        {
          provide: OrganizationUserService,
          useValue: {
            findOneCached: async (organizationId: string, userId: string) => ({
              organizationId,
              userId,
              role: 'member',
              assignedRoles: [],
            }),
          },
        },
        { provide: getRedisConnectionToken(), useValue: { get: async () => null, set: async () => 'OK' } },
      ],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate: (context: ExecutionContext) => {
          const req = context.switchToHttp().getRequest<Request>()
          const credential = req.headers.authorization
          if (credential !== 'Bearer caller' && credential !== 'Bearer reader') return false
          req.user = {
            organizationId: 'org-1',
            organization: { id: 'org-1', suspended },
            userId: 'user-1',
            role: 'user',
            apiKey: {
              organizationId: 'org-1',
              permissions: credential === 'Bearer caller' ? [OrganizationResourcePermission.WRITE_BOXES] : [],
            },
          }
          return true
        },
      })
      .compile()
    app = module.createNestApplication({ bodyParser: false, logger: false })
    app.setGlobalPrefix('api')
    useApiBodyParsers(app)
    app.enableCors({
      origin: true,
      methods: 'GET,HEAD,PUT,PATCH,POST,DELETE,OPTIONS',
      exposedHeaders,
      credentials: true,
    })
    await app.listen(0, '127.0.0.1')
    base = `http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}`
  })

  beforeEach(() => {
    enabled = true
    suspended = false
    oldRunner = false
    createResponse = undefined
    patchResponse = undefined
    notifyChunkStart = undefined
    billingAdmission.replace([])
    received.length = 0
    jest.clearAllMocks()
  })

  afterAll(async () => {
    billingAdmission.replace([])
    if (app) {
      const server: Server = app.getHttpServer()
      server.closeAllConnections()
      await app.close()
    }
    if (runner?.listening) {
      const closed = once(runner, 'close')
      runner.close()
      runner.closeAllConnections()
      await closed
    }
  })

  function create(metadata: Record<string, unknown>, extraHeaders: Record<string, string> = {}) {
    return fetch(base + publicRoot, {
      method: 'POST',
      body: JSON.stringify({ path: '/target', ...metadata }),
      headers: { Authorization: 'Bearer caller', 'Content-Type': 'application/json', ...extraHeaders },
    })
  }

  it.each([{}, { overwrite: true }, { overwrite: false }])(
    'creates a canonical session and forwards metadata %j',
    async (metadata) => {
      const response = await create(metadata)
      const uploadUrl = `${canonicalRoot}/${uploadId}`
      expect(response.status).toBe(201)
      expect(response.headers.get('location')).toBe(uploadUrl)
      expect(await response.json()).toEqual({ upload_id: uploadId, upload_url: uploadUrl, chunk_size_bytes: 1048576 })
      expect(received[0].path).toBe(privateRoot)
      expect(JSON.parse(received[0].body.toString())).toEqual({ path: '/target', ...metadata })
      expect(findBox.mock.calls).toEqual([['alias', 'org-1']])
      expect(ensureReady).toHaveBeenCalledTimes(1)
      expect(findRunner.mock.calls).toEqual([['runner-id', expect.any(Object)]])
      expect(ensureReady.mock.invocationCallOrder[0]).toBeLessThan(findRunner.mock.invocationCallOrder[0])
    },
  )

  it('forwards bytes to the Runner before the request body finishes', async () => {
    const firstBytes = new Promise<void>((resolve) => {
      notifyChunkStart = resolve
    })
    const req = httpRequest(`${base}${canonicalRoot}/${uploadId}`, {
      method: 'PATCH',
      signal: AbortSignal.timeout(2000),
      headers: {
        Authorization: 'Bearer caller',
        'Content-Type': 'application/octet-stream',
        'Content-Length': '3',
        'Upload-Offset': '0',
      },
    })
    const response = once(req, 'response')
    req.write(Buffer.from([0, 255]))
    await Promise.race([
      firstBytes,
      response.then(() => {
        throw new Error('completed before receiving the remaining byte')
      }),
    ])
    req.end(Buffer.from([31]))
    const [result] = await response
    expect(result.statusCode).toBe(204)
    result.resume()
    expect(received[0].body).toEqual(Buffer.from([0, 255, 31]))
  })

  it('forwards Expect: 100-continue PATCH chunks with trusted ownership and body', async () => {
    const chunk = Buffer.from([0, 255, 31])
    const req = httpRequest(`${base}${canonicalRoot}/${uploadId}`, {
      method: 'PATCH',
      signal: AbortSignal.timeout(2000),
      headers: {
        Authorization: 'Bearer caller',
        Expect: '100-continue',
        'Upload-Offset': '0',
        'Content-Type': 'application/octet-stream',
        'Content-Length': String(chunk.length),
        'X-Boxlite-Upload-Organization': 'evil-org',
        'X-Boxlite-Upload-Principal': 'evil-user',
      },
    })
    const response = once(req, 'response')
    req.once('continue', () => req.end(chunk))
    const [result] = await response
    expect(result.statusCode).toBe(204)
    expect(result.headers['upload-offset']).toBe('3')
    result.resume()
    expect(received).toHaveLength(1)
    expect(received[0]).toMatchObject({
      path: `${privateRoot}/${uploadId}`,
      body: chunk,
      headers: {
        authorization: 'Bearer runner-secret',
        'x-boxlite-upload-organization': 'org-1',
        'x-boxlite-upload-principal': 'user-1',
      },
    })
  })

  it('forwards Expect: 100-continue JSON complete requests without hanging', async () => {
    const payload = Buffer.from('{"total_bytes":3}')
    const req = httpRequest(`${base}${canonicalRoot}/${uploadId}/complete`, {
      method: 'POST',
      signal: AbortSignal.timeout(2000),
      headers: {
        Authorization: 'Bearer caller',
        Expect: '100-continue',
        'Content-Type': 'application/json',
        'Content-Length': String(payload.length),
        'X-Boxlite-Upload-Organization': 'evil-org',
        'X-Boxlite-Upload-Principal': 'evil-user',
      },
    })
    const response = once(req, 'response')
    req.once('continue', () => req.end(payload))
    const [result] = await response
    expect(result.statusCode).toBe(204)
    result.resume()
    expect(received).toHaveLength(1)
    expect(received[0]).toMatchObject({
      path: `${privateRoot}/${uploadId}/complete`,
      headers: {
        authorization: 'Bearer runner-secret',
        'x-boxlite-upload-organization': 'org-1',
        'x-boxlite-upload-principal': 'user-1',
      },
    })
    expect(received[0].body.toString('utf8')).toBe('{"total_bytes":3}')
  })

  it('forwards binary bytes and trusted ownership without resuming the box again', async () => {
    const url = `${base}${canonicalRoot}/${uploadId}`
    const headers = {
      Authorization: 'Bearer caller',
      'X-Boxlite-Upload-Organization': 'other-org',
      'X-Boxlite-Upload-Principal': 'other-user',
    }
    const chunk = Buffer.from([0, 255, 31])
    const append = await fetch(url, {
      method: 'PATCH',
      headers: { ...headers, 'Content-Type': 'Application/Octet-Stream\t; version=1', 'Upload-Offset': '0' },
      body: chunk,
    })
    expect(append.status).toBe(204)
    expect(append.headers.get('upload-offset')).toBe('3')
    expect(received[0]).toMatchObject({
      path: `${privateRoot}/${uploadId}`,
      body: chunk,
      headers: {
        authorization: 'Bearer runner-secret',
        'content-length': '3',
        'content-type': 'Application/Octet-Stream\t; version=1',
        'upload-offset': '0',
        'x-boxlite-upload-organization': 'org-1',
        'x-boxlite-upload-principal': 'user-1',
      },
    })
    enabled = false
    const status = await fetch(url, { headers })
    expect(status.headers.get('cache-control')).toBe('no-store')
    expect(await status.json()).toEqual({ state: 'receiving', next_offset: 3 })
    expect(
      (
        await fetch(`${url}/complete`, {
          method: 'POST',
          headers: { ...headers, 'Content-Type': 'application/json' },
          body: '{"total_bytes":3}',
        })
      ).status,
    ).toBe(204)
    expect(received[2].path).toBe(`${privateRoot}/${uploadId}/complete`)
    expect((await fetch(url, { method: 'DELETE', headers })).status).toBe(204)
    expect(ensureReady).not.toHaveBeenCalled()
  })

  it('preserves Upload-Offset, Location, and Retry-After in CORS proxy responses', async () => {
    const origin = 'https://dashboard.example.com'
    const created = await create({}, { Origin: origin })
    expect(created.status).toBe(201)
    expect(created.headers.get('access-control-expose-headers')).toBe(exposedHeaders.join(','))

    const patched = await fetch(`${base}${canonicalRoot}/${uploadId}`, {
      method: 'PATCH',
      headers: {
        Origin: origin,
        Authorization: 'Bearer caller',
        'Content-Type': 'application/octet-stream',
        'Upload-Offset': '0',
      },
      body: Buffer.from([0, 255, 31]),
    })
    expect(patched.status).toBe(204)
    expect(patched.headers.get('access-control-expose-headers')).toBe(exposedHeaders.join(','))
  })

  it('reuses singleton proxies without listener leaks across 16 upload sessions and chunks', async () => {
    const warnings: Error[] = []
    const onWarning = (warning: Error) => warnings.push(warning)
    process.on('warning', onWarning)
    try {
      const results = await Promise.all(
        Array.from({ length: 16 }, async () => {
          const created = await create({})
          const patched = await fetch(`${base}${canonicalRoot}/${uploadId}`, {
            method: 'PATCH',
            headers: {
              Authorization: 'Bearer caller',
              'Content-Type': 'application/octet-stream',
              'Upload-Offset': '0',
            },
            body: Buffer.from([0, 255, 31]),
          })
          return { createStatus: created.status, patchStatus: patched.status }
        }),
      )
      for (const result of results) {
        expect(result).toEqual({ createStatus: 201, patchStatus: 204 })
      }
      expect(warnings.filter((warning) => warning.name === 'MaxListenersExceededWarning')).toEqual([])
    } finally {
      process.off('warning', onWarning)
    }
  })

  it('rejects unsupported or unauthenticated data before dispatch', async () => {
    const url = `${base}${canonicalRoot}/${uploadId}`
    const request = (headers: Record<string, string>, body: string | Uint8Array = 'binary') =>
      fetch(url, {
        method: 'PATCH',
        headers: { 'Upload-Offset': '0', 'Content-Type': 'application/octet-stream', ...headers },
        body,
      })
    expect((await request({})).status).toBe(403)
    expect((await request({ Authorization: 'Bearer caller', 'Content-Type': 'application/json' })).status).toBe(415)
    expect((await request({ Authorization: 'Bearer caller' }, Buffer.alloc(1048577))).status).toBe(413)
    expect(received).toHaveLength(0)
  })

  it('distinguishes the disabled API and an old Runner before accepting chunks', async () => {
    enabled = false
    const disabled = await create({})
    expect(disabled.status).toBe(501)
    expect(await disabled.json()).toMatchObject({ code: 'file_upload_chunks_unavailable' })
    expect(received).toHaveLength(0)

    enabled = true
    oldRunner = true
    const unsupported = await create({})
    expect(unsupported.status).toBe(501)
    expect(await unsupported.json()).toMatchObject({ code: 'file_upload_chunks_unavailable' })
  })

  it('requires box write scope and matching organization at the resource guard', async () => {
    const sessionUrl = `${base}${canonicalRoot}/${uploadId}`
    expect((await fetch(sessionUrl, { headers: { Authorization: 'Bearer reader' } })).status).toBe(403)
    expect(
      (await fetch(sessionUrl.replace('/org-1/', '/org-2/'), { headers: { Authorization: 'Bearer caller' } })).status,
    ).toBe(403)
    expect(received).toHaveLength(0)
    expect(findBox).not.toHaveBeenCalled()
    expect((await fetch(sessionUrl, { headers: { Authorization: 'Bearer caller' } })).status).toBe(200)
  })

  it('returns a typed pre-session refusal for a stopped Box with auto-resume disabled', async () => {
    findBox.mockResolvedValueOnce({
      id: 'box-id',
      organizationId: 'org-1',
      runnerId: 'runner-id',
      state: 'stopped',
      desiredState: 'stopped',
      autoResume: false,
    })
    const response = await create({})
    expect(response.status).toBe(501)
    expect(await response.json()).toMatchObject({ code: 'file_upload_chunks_unavailable' })
    expect(received).toHaveLength(0)
    expect(ensureReady).not.toHaveBeenCalled()
  })

  it('excludes upload writes from request replay', () => {
    expect(replayPolicy('POST', canonicalRoot)).toBe('excluded')
    expect(replayPolicy('PATCH', `${canonicalRoot}/${uploadId}`)).toBe('excluded')
    expect(replayPolicy('POST', `${canonicalRoot}/${uploadId}/complete`)).toBe('excluded')
    expect(replayPolicy('DELETE', `${canonicalRoot}/${uploadId}`)).toBe('excluded')
    expect(replayPolicy('GET', `${canonicalRoot}/${uploadId}`)).toBe('read')
  })

  it('passes through upstream creation errors and rejects malformed 201 responses with 502', async () => {
    createResponse = (res) => {
      res
        .writeHead(429, { 'Content-Type': 'application/json', 'Retry-After': '5' })
        .end(JSON.stringify({ code: 'rate_limited' }))
    }
    const throttled = await create({})
    expect(throttled.status).toBe(429)
    expect(throttled.headers.get('retry-after')).toBe('5')
    expect(await throttled.json()).toEqual({ code: 'rate_limited' })

    createResponse = (res) => {
      res.writeHead(404, { 'Content-Type': 'application/json' }).end(JSON.stringify({ code: 'box_not_found' }))
    }
    const missing = await create({})
    expect(missing.status).toBe(404)
    expect(await missing.json()).toEqual({ code: 'box_not_found' })

    for (const badBody of [
      'not-json',
      JSON.stringify({ upload_id: uploadId, chunk_size_bytes: 0 }),
      JSON.stringify({ upload_id: uploadId, chunk_size_bytes: 1024, pad: 'x'.repeat(4096) }),
    ]) {
      createResponse = (res) => {
        res.writeHead(201, { 'Content-Type': 'application/json' }).end(badBody)
      }
      const bad = await create({})
      expect(bad.status).toBe(502)
    }
  })

  it('creates unprefixed sessions, allows PATCH when disabled, skips HEAD activity, and validates boundaries', async () => {
    const created = await fetch(base + unprefixedRoot, {
      method: 'POST',
      body: JSON.stringify({ path: '/target' }),
      headers: { Authorization: 'Bearer caller', 'Content-Type': 'application/json' },
    })
    const expectedUrl = `${unprefixedCanonicalRoot}/${uploadId}`
    expect(created.status).toBe(201)
    expect(created.headers.get('location')).toBe(expectedUrl)
    expect(await created.json()).toEqual({ upload_id: uploadId, upload_url: expectedUrl, chunk_size_bytes: 1048576 })

    enabled = false
    const chunked = await fetch(`${base}${canonicalRoot}/${uploadId}`, {
      method: 'PATCH',
      headers: {
        Authorization: 'Bearer caller',
        'Content-Type': 'application/octet-stream',
        'Upload-Offset': '0',
      },
      body: Buffer.from([1, 2, 3]),
    })
    expect(chunked.status).toBe(204)
    expect(chunked.headers.get('upload-offset')).toBe('3')

    updateLastActivityAt.mockClear()
    const head = await fetch(`${base}${canonicalRoot}/${uploadId}`, {
      method: 'HEAD',
      headers: { Authorization: 'Bearer caller' },
    })
    expect(head.status).toBe(200)
    expect(head.headers.get('cache-control')).toBe('no-store')
    expect(head.headers.get('upload-offset')).toBe('3')
    expect(await head.text()).toBe('')
    expect(updateLastActivityAt).not.toHaveBeenCalled()

    received.length = 0
    const badId = await fetch(`${base}${canonicalRoot}/not-a-uuid`, {
      method: 'PATCH',
      headers: {
        Authorization: 'Bearer caller',
        'Content-Type': 'application/octet-stream',
        'Upload-Offset': '0',
      },
      body: Buffer.from([1]),
    })
    expect(badId.status).toBe(404)

    const sessionUrl = `${base}${canonicalRoot}/${uploadId}`
    const missingOffset = await fetch(sessionUrl, {
      method: 'PATCH',
      headers: { Authorization: 'Bearer caller', 'Content-Type': 'application/octet-stream' },
      body: Buffer.from([1]),
    })
    expect(missingOffset.status).toBe(400)

    const badOffset = await fetch(sessionUrl, {
      method: 'PATCH',
      headers: { Authorization: 'Bearer caller', 'Content-Type': 'application/octet-stream', 'Upload-Offset': '-1' },
      body: Buffer.from([1]),
    })
    expect(badOffset.status).toBe(400)

    const compressed = await fetch(sessionUrl, {
      method: 'PATCH',
      headers: {
        Authorization: 'Bearer caller',
        'Content-Type': 'application/octet-stream',
        'Upload-Offset': '0',
        'Content-Encoding': 'gzip',
      },
      body: Buffer.from([1]),
    })
    expect(compressed.status).toBe(415)
    expect(received).toHaveLength(0)
  })

  it('enforces billing admission on upload create, chunk, and complete routes', async () => {
    billingAdmission.replace(['org-1'])

    const created = await create({})
    expect(created.status).toBe(403)

    const patched = await fetch(`${base}${canonicalRoot}/${uploadId}`, {
      method: 'PATCH',
      headers: {
        Authorization: 'Bearer caller',
        'Content-Type': 'application/octet-stream',
        'Upload-Offset': '0',
      },
      body: Buffer.from([1, 2, 3]),
    })
    expect(patched.status).toBe(403)

    const completed = await fetch(`${base}${canonicalRoot}/${uploadId}/complete`, {
      method: 'POST',
      headers: { Authorization: 'Bearer caller', 'Content-Type': 'application/json' },
      body: JSON.stringify({ total_bytes: 3 }),
    })
    expect(completed.status).toBe(403)
    expect(received).toHaveLength(0)

    const status = await fetch(`${base}${canonicalRoot}/${uploadId}`, {
      method: 'GET',
      headers: { Authorization: 'Bearer caller' },
    })
    expect(status.status).toBe(200)

    const cancelled = await fetch(`${base}${canonicalRoot}/${uploadId}`, {
      method: 'DELETE',
      headers: { Authorization: 'Bearer caller' },
    })
    expect(cancelled.status).toBe(204)

    // Billing becomes blocked while waiting for readiness before runner dispatch.
    billingAdmission.replace([])
    received.length = 0
    ensureReady.mockImplementationOnce(async () => {
      billingAdmission.replace(['org-1'])
    })
    const blockedMidReadiness = await create({})
    expect(blockedMidReadiness.status).toBe(403)
    expect(received).toHaveLength(0)
  })

  it('rejects suspended organizations on create, chunk append, and complete while keeping GET, HEAD, and DELETE available', async () => {
    suspended = true
    findBox.mockResolvedValueOnce({
      id: 'box-id',
      organizationId: 'org-1',
      runnerId: 'runner-id',
      autoResume: false,
      state: 'started',
      desiredState: 'started',
    })

    const created = await create({})
    expect(created.status).toBe(403)
    expect(await created.json()).toMatchObject({ code: 'permission_denied', message: 'Organization is suspended' })

    const patched = await fetch(`${base}${canonicalRoot}/${uploadId}`, {
      method: 'PATCH',
      headers: {
        Authorization: 'Bearer caller',
        'Content-Type': 'application/octet-stream',
        'Upload-Offset': '0',
      },
      body: Buffer.from([1, 2, 3]),
    })
    expect(patched.status).toBe(403)
    expect(await patched.json()).toMatchObject({ code: 'permission_denied', message: 'Organization is suspended' })

    const completed = await fetch(`${base}${canonicalRoot}/${uploadId}/complete`, {
      method: 'POST',
      headers: { Authorization: 'Bearer caller', 'Content-Type': 'application/json' },
      body: JSON.stringify({ total_bytes: 3 }),
    })
    expect(completed.status).toBe(403)
    expect(await completed.json()).toMatchObject({ code: 'permission_denied', message: 'Organization is suspended' })
    expect(received).toHaveLength(0)
    expect(updateLastActivityAt).not.toHaveBeenCalled()

    const status = await fetch(`${base}${canonicalRoot}/${uploadId}`, {
      method: 'GET',
      headers: { Authorization: 'Bearer caller' },
    })
    expect(status.status).toBe(200)

    const head = await fetch(`${base}${canonicalRoot}/${uploadId}`, {
      method: 'HEAD',
      headers: { Authorization: 'Bearer caller' },
    })
    expect(head.status).toBe(200)
    expect(head.headers.get('cache-control')).toBe('no-store')
    expect(head.headers.get('upload-offset')).toBe('3')
    expect(await head.text()).toBe('')

    const cancelled = await fetch(`${base}${canonicalRoot}/${uploadId}`, {
      method: 'DELETE',
      headers: { Authorization: 'Bearer caller' },
    })
    expect(cancelled.status).toBe(204)
  })

  it('sanitizes runner 401 platform credential rejections to 502 on create and Expect: 100-continue PATCH', async () => {
    const secretBody = JSON.stringify({ message: 'invalid runner token: internal-secret' })
    createResponse = (res) => {
      res.writeHead(401, { 'Content-Type': 'application/json' }).end(secretBody)
    }
    const created = await create({})
    expect(created.status).toBe(502)
    const createdText = await created.text()
    expect(createdText).not.toContain('internal-secret')
    expect(JSON.parse(createdText)).toEqual({
      error: 'Bad Gateway',
      message: 'Bad Gateway',
      code: 'upstream_unavailable',
    })

    patchResponse = (res) => {
      res.writeHead(401, { 'Content-Type': 'application/json' }).end(secretBody)
    }
    const chunk = Buffer.from([0, 255, 31])
    const req = httpRequest(`${base}${canonicalRoot}/${uploadId}`, {
      method: 'PATCH',
      signal: AbortSignal.timeout(2000),
      headers: {
        Authorization: 'Bearer caller',
        Expect: '100-continue',
        'Upload-Offset': '0',
        'Content-Type': 'application/octet-stream',
        'Content-Length': String(chunk.length),
      },
    })
    const responsePromise = once(req, 'response')
    req.once('continue', () => req.end(chunk))
    const [result] = await responsePromise
    const chunks: Buffer[] = []
    for await (const part of result) chunks.push(part)
    const patchText = Buffer.concat(chunks).toString('utf8')
    expect(result.statusCode).toBe(502)
    expect(patchText).not.toContain('internal-secret')
    expect(JSON.parse(patchText)).toEqual({
      error: 'Bad Gateway',
      message: 'Bad Gateway',
      code: 'upstream_unavailable',
    })
  })
})
