/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ExecutionContext, INestApplication } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import type { Request } from 'express'
import { once } from 'node:events'
import { createServer, request as httpRequest, type Server } from 'node:http'
import type { AddressInfo } from 'node:net'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { BoxAutoResumeService } from '../box/services/box-auto-resume.service'
import { BoxService } from '../box/services/box.service'
import { RunnerService } from '../box/services/runner.service'
import { TunnelService } from '../box/services/tunnel.service'
import { TypedConfigService } from '../config/typed-config.service'
import { useApiBodyParsers } from '../mcp/mcp-body'
import { McpCatalog } from '../mcp/mcp-catalog'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { OrganizationService } from '../organization/services/organization.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { BoxliteProxyController } from './boxlite-proxy.controller'
import { replayPolicy } from './request-replay-policy'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { parse } from 'yaml'

jest.mock('http-proxy-middleware', () =>
  process.getBuiltinModule('node:module').createRequire(__filename)('http-proxy-middleware'),
)

describe('Hosted file upload sessions', () => {
  const uploadId = 'fc6a15e2-8242-465c-8705-659188297cac'
  const publicRoot = '/api/v1/org-1/boxes/alias/file-uploads'
  const canonicalRoot = '/api/v1/org-1/boxes/box-id/file-uploads'
  const privateRoot = '/v1/boxes/box-id/file-uploads'
  const findBox = jest.fn(async () => ({
    id: 'box-id',
    runnerId: 'runner-id',
    autoResume: true,
    state: 'started',
    desiredState: 'started',
  }))
  const ensureReady = jest.fn(async () => undefined)
  const findRunnerByBox = jest.fn()
  let runner: Server
  let app: INestApplication
  let base: string
  let enabled: boolean
  let oldRunner: boolean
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
        path: request.url!,
        body: Buffer.concat(chunks),
        headers: request.headers,
      })
      if (oldRunner) {
        response.writeHead(404, { 'Content-Type': 'text/plain; charset=utf-8' }).end('404 page not found')
      } else if (request.url === privateRoot) {
        response
          .writeHead(201, { 'Content-Type': 'application/json' })
          .end(JSON.stringify({ upload_id: uploadId, chunk_size_bytes: 1048576 }))
      } else if (request.method === 'GET') {
        response
          .writeHead(200, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store' })
          .end(JSON.stringify({ state: 'receiving', next_offset: 3 }))
      } else {
        response.writeHead(204, request.method === 'PATCH' ? { 'Upload-Offset': '3' } : {}).end()
      }
    })
    runner.listen(0, '127.0.0.1')
    await once(runner, 'listening')
    const apiUrl = `http://127.0.0.1:${(runner.address() as AddressInfo).port}`
    findRunnerByBox.mockResolvedValue({ apiUrl, apiKey: 'runner-secret' })
    const module = await Test.createTestingModule({
      controllers: [BoxliteProxyController],
      providers: [
        {
          provide: BoxService,
          useValue: { findOneByIdOrName: findBox, updateLastActivityAt: jest.fn(async () => undefined) },
        },
        { provide: RunnerService, useValue: { findByBoxId: findRunnerByBox } },
        { provide: BoxAutoResumeService, useValue: { ensureReady } },
        { provide: TunnelService, useValue: {} },
        { provide: TypedConfigService, useValue: { get: () => enabled } },
        { provide: OrganizationService, useValue: { findOne: async (id: string) => ({ id }) } },
        {
          provide: OrganizationUserService,
          useValue: { findOne: async () => ({ role: 'member', assignedRoles: [] }) },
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
    await app.listen(0, '127.0.0.1')
    base = `http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}`
  })

  beforeEach(() => {
    enabled = true
    oldRunner = false
    notifyChunkStart = undefined
    received.length = 0
    jest.clearAllMocks()
  })

  afterAll(async () => {
    await app?.close()
    if (runner?.listening) await new Promise<void>((done) => runner.close(() => done()))
  })

  function create(metadata: Record<string, unknown>) {
    return fetch(base + publicRoot, {
      method: 'POST',
      body: JSON.stringify({ path: '/target', ...metadata }),
      headers: { Authorization: 'Bearer caller', 'Content-Type': 'application/json' },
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
      expect(findRunnerByBox).toHaveBeenCalledWith('box-id')
      expect(ensureReady.mock.invocationCallOrder[0]).toBeLessThan(findRunnerByBox.mock.invocationCallOrder[0])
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

  it('excludes writes from request replay and every upload session route from MCP discovery', () => {
    const spec = parse(readFileSync(resolve(__dirname, '../../../../openapi/box.openapi.yaml'), 'utf8'))
    const catalog = new McpCatalog({ box: spec, admin: {}, dashboard: {}, served: () => true, delegable: () => true })
    expect(catalog.get('uploadFiles')).toBeDefined()
    for (const id of [
      'createFileUpload',
      'getFileUpload',
      'appendFileUploadChunk',
      'completeFileUpload',
      'cancelFileUpload',
    ]) {
      expect(catalog.get(id)).toBeUndefined()
    }
    expect(replayPolicy('PATCH', `${canonicalRoot}/${uploadId}`)).toBe('excluded')
    expect(replayPolicy('GET', `${canonicalRoot}/${uploadId}`)).toBe('read')
  })
})
