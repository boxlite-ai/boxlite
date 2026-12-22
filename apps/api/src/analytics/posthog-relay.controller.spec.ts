/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { createServer, type IncomingHttpHeaders } from 'node:http'
import { AddressInfo } from 'node:net'
import { ForbiddenException, INestApplication, ServiceUnavailableException } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import type Redis from 'ioredis'
import type { DataSource } from 'typeorm'
import { ConfigService } from '@nestjs/config'
import { generateKeyPair, exportJWK, SignJWT } from 'jose'
import { JwtStrategy } from '../auth/jwt.strategy'
import { useApiBodyParsers } from '../mcp/mcp-body'
import { TypedConfigService } from '../config/typed-config.service'
import { AnalyticsConsentService } from './services/analytics-consent.service'
import { PostHogRelayController, posthogUpstream, relayBodyLimitBytes } from './posthog-relay.controller'

describe('PostHog relay', () => {
  const org = 'a98b01ab-0a84-4b06-955a-2cfacf733f09'
  const received: { url: string; headers: IncomingHttpHeaders; body: Buffer }[] = []
  const consent = {
    consolePreference: jest.fn(async (id: string, organization: string) => {
      if (id !== 'member' || organization !== org) throw new ForbiddenException()
      return { recordingEnabled: true, reportsEnabled: true }
    }),
    requireMember: jest.fn(async (id: string, organization: string) => {
      if (id !== 'member' || organization !== org) throw new ForbiddenException()
    }),
  }
  let rateLimited = false
  const upstream = createServer((req, res) => {
    const chunks: Buffer[] = []
    req.on('data', (chunk: Buffer) => chunks.push(chunk))
    req.on('end', () => {
      received.push({ url: req.url ?? '', headers: req.headers, body: Buffer.concat(chunks) })
      if (rateLimited) res.writeHead(429, { 'Retry-After': '30' }).end()
      else if (req.url?.startsWith('/array/') || req.url?.startsWith('/flags/'))
        res.writeHead(200, { 'Content-Type': 'application/json' }).end('{"ok":1}')
      else res.writeHead(200).end('{"status":1}')
    })
  })
  const jwks = createServer()
  let app: INestApplication
  let base: string
  let bearer: string
  const redacted = { 'X-BoxLite-Error-Format': 'redacted-v1' }
  const post = (path: string, body: BodyInit, headers: Record<string, string> = {}) =>
    fetch(`${base}/analytics/organizations/${path}`, {
      method: 'POST',
      headers: { 'Content-Type': 'text/plain', Authorization: 'Bearer ' + bearer, ...headers },
      body,
      duplex: 'half',
    } as RequestInit)

  beforeAll(async () => {
    await new Promise<void>((r) => upstream.listen(0, '127.0.0.1', r))
    const keys = await generateKeyPair('RS256')
    const jwk = { ...(await exportJWK(keys.publicKey)), kid: 'test', alg: 'RS256', use: 'sig' }
    jwks.on('request', (_req, res) =>
      res.writeHead(200, { 'Content-Type': 'application/json' }).end(JSON.stringify({ keys: [jwk] })),
    )
    await new Promise<void>((r) => jwks.listen(0, '127.0.0.1', r))
    const issuer = 'http://127.0.0.1:' + (jwks.address() as AddressInfo).port + '/'
    const strategy = new JwtStrategy(
      { issuer, audience: 'api', jwksUri: issuer + 'jwks' },
      { findOne: async () => ({ id: 'member', emailVerified: true }) } as never,
      { get: () => undefined } as never,
      { recordFirstUse: async () => {} } as never,
    )
    bearer = await new SignJWT({})
      .setProtectedHeader({ alg: 'RS256', kid: 'test' })
      .setSubject('member')
      .setAudience('api')
      .setIssuer(issuer)
      .setExpirationTime('5m')
      .sign(keys.privateKey)
    const settings: Record<string, string> = {
      'posthog.apiKey': 'phc_project',
      'posthog.host': 'http://127.0.0.1:' + (upstream.address() as AddressInfo).port,
    }
    const module = await Test.createTestingModule({
      controllers: [PostHogRelayController],
      providers: [
        { provide: JwtStrategy, useValue: strategy },
        { provide: AnalyticsConsentService, useValue: consent },
        { provide: TypedConfigService, useValue: { get: (key: string) => settings[key] } },
      ],
    }).compile()
    // Mirror the API bootstrap: global prefix and the shared body parsers.
    app = module.createNestApplication({ bodyParser: false })
    app.setGlobalPrefix('api')
    useApiBodyParsers(app)
    await app.listen(0, '127.0.0.1')
    base = (await app.getUrl()) + '/api'
  })
  beforeEach(() => {
    rateLimited = false
    received.length = 0
    consent.consolePreference.mockClear()
  })
  afterAll(async () => {
    await app?.close()
    await new Promise<void>((r) => upstream.close(() => r()))
    await new Promise<void>((r) => jwks.close(() => r()))
  })

  it('forwards snapshots with reports off, without credentials, cookies or the client address', async () => {
    consent.consolePreference.mockResolvedValueOnce({ recordingEnabled: true, reportsEnabled: false })
    const body = Buffer.from([0x1f, 0x8b, 0x08, 0x00, 0xff, 0x00, 0x7f])
    const res = await post(`${org}/posthog/s/?compression=gzip-js&ver=1.373.5`, body, {
      Cookie: 'session=secret; ph_x=1',
      'X-Forwarded-For': '203.0.113.9',
    })
    expect(res.status).toBe(200)
    expect(consent.consolePreference).toHaveBeenLastCalledWith('member', org)
    expect(received).toHaveLength(1)
    expect(received[0].url).toBe('/s/?ip=0&compression=gzip-js')
    expect(received[0].body).toEqual(body)
    expect(received[0].headers['content-type']).toBe('text/plain')
    expect(received[0].headers).not.toHaveProperty('cookie')
    expect(received[0].headers).not.toHaveProperty('authorization')
    expect(received[0].headers).not.toHaveProperty('x-forwarded-for')
  })

  it.each(['s', 'e'])('discards authenticated %s batches from stale tabs during a rollout pause', async (endpoint) => {
    const eligible = { usage: true, recordable: true, reportable: true, attributable: true }
    const db = { options: {}, query: async () => [eligible] } as unknown as DataSource
    const settings = new TypedConfigService(new ConfigService({ posthog: { consentBacklogLimit: 10 } }))
    const paused = new AnalyticsConsentService(db, {} as Redis, settings)
    consent.consolePreference.mockImplementationOnce((user, organization) =>
      paused.consolePreference(user, organization),
    )
    expect((await post(`${org}/posthog/${endpoint}/`, 'from an old tab', redacted)).status).toBe(204)
    expect(received).toHaveLength(0)
  })

  it.each(['s', 'e'])('rechecks membership and preferences before every %s batch', async (endpoint) => {
    const path = `${org}/posthog/${endpoint}/`
    expect((await post(path, 'first', redacted)).status).toBe(200)
    consent.consolePreference.mockResolvedValueOnce({ recordingEnabled: false, reportsEnabled: false })
    expect((await post(path, 'second', redacted)).status).toBe(204)
    consent.consolePreference.mockRejectedValueOnce(new ForbiddenException())
    expect((await post(path, 'third', redacted)).status).toBe(403)
    consent.consolePreference.mockRejectedValueOnce(new ServiceUnavailableException())
    expect((await post(path, 'fourth', redacted)).status).toBe(503)
    expect(consent.consolePreference).toHaveBeenCalledTimes(4)
    expect(received.map((r) => r.body.toString())).toEqual(['first'])
  })

  it('drops unmarked or unknown error formats even when reports are enabled', async () => {
    const path = `${org}/posthog/e/?ver=1.373.5`
    const body = JSON.stringify([{ event: '$exception', properties: { $exception_list: [{ value: 'private' }] } }])
    expect((await post(path, body)).status).toBe(204)
    expect((await post(path, body, { 'X-BoxLite-Error-Format': 'unknown' })).status).toBe(204)
    expect(received).toHaveLength(0)
  })

  it('forwards only known query parameters with known values', async () => {
    const res = await post(
      `${org}/posthog/e/?compression=gzip-js&ip=1&_=1&ver=1.373.5&next=//evil.example`,
      '{}',
      redacted,
    )
    expect(res.status).toBe(200)
    await post(`${org}/posthog/flags/?v=2&only_evaluate_survey_feature_flags=true&compression=evil`, '{}')
    expect(received.map((r) => r.url)).toEqual([
      '/e/?ip=0&compression=gzip-js',
      '/flags/?ip=0&v=2&only_evaluate_survey_feature_flags=true',
    ])
  })

  it('forwards an uncompressed JSON batch untouched by the API body parsers', async () => {
    const body = '{"event":"$exception","properties":{"$exception_list":[]}}'
    const res = await post(`${org}/posthog/e/`, body, { ...redacted, 'Content-Type': 'application/json' })
    expect(res.status).toBe(200)
    expect(received[0].headers).not.toHaveProperty('x-boxlite-error-format')
    expect(received.map((r) => [r.url, r.headers['content-type'], r.body.toString()])).toEqual([
      ['/e/?ip=0', 'application/json', body],
    ])
  })

  it('drops errors when only recording is enabled', async () => {
    consent.consolePreference.mockResolvedValueOnce({ recordingEnabled: true, reportsEnabled: false })
    const res = await post(`${org}/posthog/e/`, '{"event":"$exception"}', redacted)
    expect(res.status).toBe(204)
    expect(consent.consolePreference).toHaveBeenCalledWith('member', org)
    expect(received).toHaveLength(0)
  })

  it('forwards only errors when recording is disabled', async () => {
    const decision = { recordingEnabled: false, reportsEnabled: true }
    consent.consolePreference.mockResolvedValueOnce(decision).mockResolvedValueOnce(decision)
    expect((await post(`${org}/posthog/e/`, '{"event":"$exception"}', redacted)).status).toBe(200)
    expect((await post(`${org}/posthog/s/`, '{}')).status).toBe(204)
    expect(received.map((r) => r.url)).toEqual(['/e/?ip=0'])
  })

  it('rejects another organization before forwarding', async () => {
    const res = await post('b1c2d3e4-0a84-4b06-955a-2cfacf733f09/posthog/e/', '{}')
    expect(res.status).toBe(403)
    expect(received).toHaveLength(0)
  })

  it('rejects an unauthenticated request', async () => {
    const res = await fetch(`${base}/analytics/organizations/${org}/posthog/e/`, { method: 'POST', body: '{}' })
    expect(res.status).toBe(401)
    expect(received).toHaveLength(0)
  })

  it('refuses a declared body over the limit without forwarding', async () => {
    const res = await post(`${org}/posthog/s/`, Buffer.alloc(relayBodyLimitBytes + 1))
    expect(res.status).toBe(413)
    expect(received).toHaveLength(0)
  })

  it('stops a streamed body at the limit', async () => {
    let sent = 0
    const chunk = new Uint8Array(1024 * 1024)
    const stream = new ReadableStream<Uint8Array>({
      pull(controller) {
        if (sent > relayBodyLimitBytes) return controller.close()
        sent += chunk.length
        controller.enqueue(chunk)
      },
    })
    const res = await post(`${org}/posthog/s/`, stream)
    expect(res.status).toBe(413)
    expect(received.every((r) => r.body.length <= relayBodyLimitBytes)).toBe(true)
  })

  it.each(['s', 'e', 'flags'])('passes a PostHog rate limit on %s back with its Retry-After', async (path) => {
    rateLimited = true
    const res = await post(`${org}/posthog/${path}/`, '{}', { ...redacted, 'Content-Type': 'application/json' })
    expect(res.status).toBe(429)
    expect(res.headers.get('retry-after')).toBe('30')
  })

  it('relays flags for members without consent or credentials', async () => {
    const res = await post(`${org}/posthog/flags/?v=2`, '{"distinct_id":"member"}', {
      'Content-Type': 'application/json',
    })
    expect(res.status).toBe(200)
    expect(await res.json()).toEqual({ ok: 1 })
    expect(consent.consolePreference).not.toHaveBeenCalled()
    expect(received.map((r) => [r.url, r.body.toString()])).toEqual([['/flags/?ip=0&v=2', '{"distinct_id":"member"}']])
    expect(received[0].headers).not.toHaveProperty('authorization')
  })

  it('serves remote config only for the configured project', async () => {
    const wrong = await fetch(`${base}/analytics/organizations/${org}/posthog/array/phc_other/config`, {
      headers: { Authorization: 'Bearer ' + bearer },
    })
    expect(wrong.status).toBe(404)
    const res = await fetch(`${base}/analytics/organizations/${org}/posthog/array/phc_project/config?ip=0`, {
      headers: { Authorization: 'Bearer ' + bearer },
    })
    expect(res.status).toBe(200)
    expect(await res.json()).toEqual({ ok: 1 })
    expect(received.map((r) => r.url)).toEqual(['/array/phc_project/config?ip=0'])
  })

  it('routes PostHog Cloud hosts the way posthog-js does', () => {
    expect(posthogUpstream('https://us.posthog.com', 'api')).toBe('https://us.i.posthog.com')
    expect(posthogUpstream('https://us.posthog.com/', 'assets')).toBe('https://us-assets.i.posthog.com')
    expect(posthogUpstream('https://eu.i.posthog.com', 'api')).toBe('https://eu.i.posthog.com')
    expect(posthogUpstream('https://app.posthog.com', 'api')).toBe('https://us.i.posthog.com')
    expect(posthogUpstream('https://posthog.example.com', 'assets')).toBe('https://posthog.example.com')
  })
})
