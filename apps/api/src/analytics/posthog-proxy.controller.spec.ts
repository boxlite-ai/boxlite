/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { createServer, type IncomingHttpHeaders } from 'node:http'
import { AddressInfo } from 'node:net'
import { INestApplication } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { useApiBodyParsers } from '../mcp/mcp-body'
import { TypedConfigService } from '../config/typed-config.service'
import { POSTHOG_PROXY_ROUTES, PostHogProxyController } from './posthog-proxy.controller'
import { relayBodyLimitBytes } from './posthog-relay.controller'

describe('PostHog first-party proxy', () => {
  const received: { method: string; url: string; headers: IncomingHttpHeaders; body: Buffer }[] = []
  let reply: { status: number; headers: Record<string, string> } = { status: 200, headers: {} }
  const upstream = createServer((req, res) => {
    const chunks: Buffer[] = []
    req.on('data', (chunk: Buffer) => chunks.push(chunk))
    req.on('end', () => {
      received.push({ method: req.method ?? '', url: req.url ?? '', headers: req.headers, body: Buffer.concat(chunks) })
      res.writeHead(reply.status, { 'Content-Type': 'application/json', ...reply.headers }).end('{"status":1}')
    })
  })
  let app: INestApplication
  let base: string
  const post = (path: string, body: BodyInit, headers: Record<string, string> = {}) =>
    fetch(`${base}/ingest/${path}`, {
      method: 'POST',
      headers: { 'Content-Type': 'text/plain', ...headers },
      body,
      duplex: 'half',
    } as RequestInit)

  beforeAll(async () => {
    await new Promise<void>((r) => upstream.listen(0, '127.0.0.1', r))
    const settings: Record<string, string> = {
      'posthog.apiKey': 'phc_project',
      'posthog.host': 'http://127.0.0.1:' + (upstream.address() as AddressInfo).port,
    }
    const module = await Test.createTestingModule({
      controllers: [PostHogProxyController],
      providers: [{ provide: TypedConfigService, useValue: { get: (key: string) => settings[key] } }],
    }).compile()
    // Mirror the API bootstrap: the proxy stays outside the global prefix, past the shared body parsers.
    app = module.createNestApplication({ bodyParser: false })
    app.setGlobalPrefix('api', { exclude: POSTHOG_PROXY_ROUTES })
    useApiBodyParsers(app)
    await app.listen(0, '127.0.0.1')
    base = await app.getUrl()
  })
  beforeEach(() => {
    received.length = 0
    reply = { status: 200, headers: {} }
  })
  afterAll(async () => {
    await app?.close()
    await new Promise<void>((r) => upstream.close(() => r()))
  })

  it.each(['e', 'i/v0/e', 'batch', 'flags'])(
    'forwards %s byte for byte without cookies, credentials or the client address',
    async (path) => {
      const body = Buffer.from([0x1f, 0x8b, 0x08, 0x00, 0xff])
      const res = await post(`${path}/?compression=gzip-js&ver=1.373.5`, body, {
        Cookie: 'session=secret',
        Authorization: 'Bearer token',
        'X-Forwarded-For': '203.0.113.9',
      })
      expect(res.status).toBe(200)
      expect(res.headers.get('retry-after')).toBeNull()
      expect(received).toHaveLength(1)
      expect(received[0]).toMatchObject({ method: 'POST', url: `/${path}/?ip=0&compression=gzip-js`, body })
      expect(received[0].headers['content-type']).toBe('text/plain')
      for (const header of ['cookie', 'authorization', 'x-forwarded-for']) {
        expect(received[0].headers).not.toHaveProperty(header)
      }
    },
  )

  it('forwards the flags protocol version and discards unknown versions', async () => {
    await post('flags/?v=4&ip=1', '{}')
    await post('flags/?v=99', '{}')
    expect(received.map(({ url }) => url)).toEqual(['/flags/?ip=0&v=4', '/flags/?ip=0'])
  })

  it('serves remote config only for the configured project', async () => {
    expect((await fetch(`${base}/ingest/array/phc_project/config`)).status).toBe(200)
    expect(received.map(({ url }) => url)).toEqual(['/array/phc_project/config?ip=0'])
    expect((await fetch(`${base}/ingest/array/phc_other/config`)).status).toBe(404)
    expect(received).toHaveLength(1)
  })

  it('refuses recordings, other paths and the prefixed route without contacting PostHog', async () => {
    for (const path of ['s', 'decide', 'api/projects', '../flags']) {
      expect((await post(`${path}/`, 'x')).status).toBe(404)
    }
    expect((await fetch(`${base}/api/ingest/e/`, { method: 'POST', body: 'x' })).status).toBe(404)
    expect(received).toHaveLength(0)
  })

  it('passes PostHog rate limits back with their Retry-After', async () => {
    reply = { status: 429, headers: { 'Retry-After': '30' } }
    const res = await post('batch/', 'x')
    expect(res.status).toBe(429)
    expect(res.headers.get('retry-after')).toBe('30')
  })

  it('refuses a declared body over the limit without forwarding', async () => {
    const res = await post('e/', 'x', { 'Content-Length': String(relayBodyLimitBytes + 1) }).catch(() => undefined)
    expect(res?.status ?? 413).toBe(413)
    expect(received).toHaveLength(0)
  })
})
