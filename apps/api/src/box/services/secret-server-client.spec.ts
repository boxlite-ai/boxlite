/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { boxApiFailure } from '../../../test/http-failure'
import { createServer, Server, ServerResponse } from 'node:http'
import { AddressInfo } from 'node:net'
import { Logger } from '@nestjs/common'
import { GoogleAuth } from 'google-auth-library'
import { TypedConfigService } from '../../config/typed-config.service'
import { SecretServerClient } from './secret-server-client'
import { context, SpanStatusCode, trace } from '@opentelemetry/api'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import { BasicTracerProvider, InMemorySpanExporter, SimpleSpanProcessor } from '@opentelemetry/sdk-trace-base'

const ids = ['11111111-1111-4111-8111-111111111111', '22222222-2222-4222-8222-222222222222']
const secrets = [
  { name: 'first', value: 'value-marker', hosts: ['first.example'], headers: { Authorization: 'Bearer {value}' } },
  {
    name: 'second',
    value: 'second-marker',
    hosts: ['second.example'],
    headers: { 'x-key': '{value}' },
    placeholder: 'dummy-marker',
  },
]

function client(url: string, overrides: Record<string, unknown> = {}) {
  const values = {
    'secretServer.enabled': true,
    'secretServer.url': url,
    'secretServer.devToken': 'dev-token',
    ...overrides,
  }
  return new SecretServerClient({ get: (key: string) => values[key] } as TypedConfigService)
}

const spanExporter = new InMemorySpanExporter()
const tracerProvider = new BasicTracerProvider({ spanProcessors: [new SimpleSpanProcessor(spanExporter)] })

describe('SecretServerClient HTTP boundary', () => {
  let server: Server
  let url: string
  let requests: { path: string; authorization: string; body: any }[]
  let respond: (response: ServerResponse, body: any) => void
  let successStatus: number
  let logs: jest.SpyInstance

  beforeAll(async () => {
    context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable())
    trace.setGlobalTracerProvider(tracerProvider)
    server = createServer(async (request, response) => {
      const chunks: Buffer[] = []
      for await (const chunk of request) chunks.push(chunk)
      const body = chunks.length ? JSON.parse(Buffer.concat(chunks).toString()) : undefined
      requests.push({ path: request.url, authorization: request.headers.authorization, body })
      respond(response, body)
    })
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    url = `http://127.0.0.1:${(server.address() as AddressInfo).port}`
  })

  beforeEach(() => {
    spanExporter.reset()
    requests = []
    successStatus = 201
    logs = jest.spyOn(Logger.prototype, 'log').mockImplementation(() => undefined)
    respond = (response, body) => {
      response.writeHead(successStatus, { 'content-type': 'application/json' })
      response.end(
        JSON.stringify({
          secrets: body.secrets
            .map(({ name }, i) => ({ name, secret_id: ids[i], value: 'ignored-upstream-marker' }))
            .reverse(),
        }),
      )
    }
  })

  afterEach(() => jest.restoreAllMocks())
  afterAll(async () => {
    server.closeAllConnections()
    await new Promise<void>((resolve) => server.close(() => resolve()))
    await tracerProvider.shutdown()
    trace.disable()
    context.disable()
  })

  it('creates an organization secret and returns its identity', async () => {
    respond = (response) => {
      response.writeHead(201)
      response.end(JSON.stringify({ id: ids[0], name: secrets[0].name }))
    }
    await expect(client(url).createOrganizationSecret('org-a', 'creator', secrets[0])).resolves.toEqual({
      id: ids[0],
      name: secrets[0].name,
    })
    expect(requests).toEqual([
      {
        path: '/internal/v1/organizations/org-a/secrets',
        authorization: 'Bearer dev-token',
        body: { created_by: 'creator', secret: { ...secrets[0], placeholder: '<BOXLITE_SECRET:first>' } },
      },
    ])
  })

  const listItem = {
    id: ids[1],
    name: 'second',
    hosts: ['api.example'],
    headers: { Authorization: 'Bearer {value}' },
    placeholder: 'custom-marker',
  }
  it('returns only the stored identity, hosts, header templates and placeholder', async () => {
    respond = (res) => res.end(JSON.stringify({ secrets: [{ ...listItem, value: 'extra' }] }))
    const store = client(url)
    await expect(store.listOrganizationSecrets('org-a', ids[0], 2)).resolves.toEqual([listItem])
    expect(requests[0]).toEqual({
      path: '/internal/v1/organizations/org-a/secrets?limit=2&after=' + ids[0],
      authorization: 'Bearer dev-token',
      body: undefined,
    })
  })

  it.each([
    { id: 'invalid' },
    { name: '' },
    { hosts: undefined },
    { hosts: [1] },
    { headers: null },
    { headers: [] },
    { headers: { Authorization: 1 } },
    { placeholder: undefined },
  ])('rejects malformed list metadata (%j)', async (invalid) => {
    respond = (res) => res.end(JSON.stringify({ secrets: [{ ...listItem, ...invalid }] }))
    await expect(client(url).listOrganizationSecrets('org-a', undefined, 2)).rejects.toThrow(
      'Invalid secret store response',
    )
  })

  it.each([
    [409, 409, 'Secret name is already in use', 'invalid_state'],
    [422, 400, 'Invalid organization secret', 'invalid_argument'],
    [500, 503, 'Secret store unavailable', 'upstream_unavailable'],
  ] as const)('maps organization creation failure %i to HTTP %i', async (upstream, status, message, code) => {
    respond = (res) => res.writeHead(upstream).end('upstream details')
    const creation = client(url).createOrganizationSecret('org-a', 'creator', secrets[0])
    expect(await boxApiFailure(creation)).toMatchObject({ status, response: { code, message } })
  })

  it.each([
    { id: 'not-a-uuid', name: 'first' },
    { id: ids[0], name: 'different' },
  ])('rejects mismatched identities in a successful create response (%j)', async (identity) => {
    respond = (res) => res.writeHead(201).end(JSON.stringify(identity))
    await expect(client(url).createOrganizationSecret('org-a', 'creator', secrets[0])).rejects.toMatchObject({
      status: 503,
      message: 'Invalid secret store response',
    })
  })

  it('rejects a list response that exceeds the requested limit', async () => {
    const items = ids.map((id, i) => ({ ...listItem, id, name: secrets[i].name }))
    respond = (res) => res.end(JSON.stringify({ secrets: items }))
    await expect(client(url).listOrganizationSecrets('org-a', undefined, 1)).rejects.toMatchObject({
      status: 503,
      message: 'Invalid secret store response',
    })
  })

  it('resolves only names and preserves mixed input order and saved policy', async () => {
    const ref = {
      id: ids[0],
      name: 'Service-Key',
      hosts: ['auth.example'],
      headers: { 'X-Key': '{value}' },
      placeholder: 'shared-marker',
    }
    respond = (response) => response.end(JSON.stringify({ secrets: [ref] }))
    const values = await client(url).resolveForBox('org-a', [secrets[0], { secret: 'service_key' }, secrets[1]])
    expect(requests[0]).toEqual({
      path: '/internal/v1/organizations/org-a/secrets/resolve',
      authorization: 'Bearer dev-token',
      body: { names: ['service_key'] },
    })
    const { id, ...policy } = ref
    expect(values).toEqual([secrets[0], { ...policy, secretId: id }, secrets[1]])
  })

  it('rejects unavailable names, colliding mixed names and caller-supplied IDs', async () => {
    respond = (response) => {
      response.writeHead(404)
      response.end()
    }
    await expect(client(url).resolveForBox('org-b', [{ secret: 'absent' }])).rejects.toThrow('Secret not found')
    await expect(client(url).resolveForBox('org-a', [secrets[0], { secret: 'FIRST' }])).rejects.toThrow('duplicate')
    await expect(client(url).resolveForBox('org-a', [{ ...secrets[0], secretId: ids[0] }])).rejects.toThrow(
      'server-assigned',
    )
    expect(requests).toHaveLength(1)
  })

  it('rejects extra fields and oversized mixed batches before requesting secret IDs', async () => {
    const store = client(url)
    const override = { secret: 'shared', value: 'override' }
    await expect(store.resolveForBox('org-a', [override])).rejects.toThrow('accepts only a name')
    const names = Array.from({ length: 64 }, (_, i) => ({ secret: 'shared_' + i }))
    await expect(store.resolveForBox('org-a', [secrets[0], ...names])).rejects.toThrow('at most 64')
    expect(requests).toHaveLength(0)
  })

  describe('organization secret resolution responses', () => {
    const policy = { hosts: ['api.example'], headers: { 'X-Key': '{value}' }, placeholder: 'dummy' }
    const first = { ...policy, id: ids[0], name: 'first' }
    const second = { ...policy, id: ids[1], name: 'second' }
    it.each([
      ['missing result', [first]],
      ['different order', [second, first]],
      ['repeated ID', [first, { ...second, id: first.id }]],
      ['empty host', [first, { ...second, hosts: [''] }]],
      ['missing placeholder', [first, { ...second, placeholder: '' }]],
      ['missing headers', [first, { ...second, headers: null }]],
    ])('rejects a %s instead of returning a partial binding', async (_, entries) => {
      respond = (res) => res.end(JSON.stringify({ secrets: entries }))
      const resolution = client(url).resolveForBox('org-a', [{ secret: 'first' }, { secret: 'second' }])
      expect(await boxApiFailure(resolution)).toMatchObject({
        status: 502,
        response: { code: 'upstream_unavailable', message: 'Invalid secret store response' },
      })
    })
  })

  it.each([200, 201])('matches a reordered %s response without copying values', async (status) => {
    successStatus = status
    const result = await client(url).storeBoxSecrets('Ab12Cd34Ef56', 'org-id', 'user-id', secrets)
    expect(requests).toEqual([
      {
        path: '/internal/v1/boxes/Ab12Cd34Ef56/secrets',
        authorization: 'Bearer dev-token',
        body: {
          org_id: 'org-id',
          created_by: 'user-id',
          secrets: secrets.map((s) => ({ ...s, placeholder: s.placeholder ?? `<BOXLITE_SECRET:${s.name}>` })),
        },
      },
    ])
    expect(result).toEqual(
      secrets.map(({ name, hosts, headers, placeholder }, i) => ({
        name,
        hosts,
        headers,
        placeholder: placeholder ?? `<BOXLITE_SECRET:${name}>`,
        secretId: ids[i],
      })),
    )
    expect(result.every((secret) => !Object.hasOwn(secret, 'value'))).toBe(true)
    expect(JSON.stringify(logs.mock.calls)).not.toMatch(
      /value-marker|dummy-marker|Bearer \{value\}|ignored-upstream-marker|dev-token/,
    )
  })

  it('preserves disabled input exactly and skips empty batches', async () => {
    expect(await client(url, { 'secretServer.enabled': false }).storeBoxSecrets('id', 'org', undefined, secrets)).toBe(
      secrets,
    )
    expect(await client(url).storeBoxSecrets('id', 'org', undefined, [])).toEqual([])
    expect(requests).toHaveLength(0)
  })

  it('rejects conflicting input names before acquiring an identity', async () => {
    const identity = jest.spyOn(GoogleAuth.prototype, 'getIdTokenClient')
    const conflicting = secrets.map((secret) => ({ ...secret, name: 'same' }))
    await expect(
      client(url, { 'secretServer.devToken': undefined }).storeBoxSecrets('id', 'org', 'user', conflicting),
    ).rejects.toMatchObject({ status: 400 })
    expect(identity).not.toHaveBeenCalled()
    expect(requests).toHaveLength(0)
  })

  it('normalizes only ASCII letters and preserves distinct raw names in the transfer', async () => {
    const distinct = secrets.map((secret, i) => ({ ...secret, name: ['ß', 'ss'][i] }))
    const result = await client(url).storeBoxSecrets('id', 'org', 'user', distinct)
    expect(requests[0].body.secrets.map(({ name }) => name)).toEqual(['ß', 'ss'])
    expect(result.map(({ name, secretId }) => ({ name, secretId }))).toEqual([
      { name: 'ß', secretId: ids[0] },
      { name: 'ss', secretId: ids[1] },
    ])
  })

  describe('write contract limits', () => {
    const batch = (count: number) => Array.from({ length: count }, (_, i) => ({ ...secrets[0], name: `key_${i}` }))

    it.each([
      ['secrets', batch(65)],
      ['secrets[0].name', [{ ...secrets[0], name: 'a'.repeat(65) }]],
      ['secrets[0].name', [{ ...secrets[0], name: '' }]],
      ['secrets[0].value', [{ ...secrets[0], value: 'x'.repeat(65537) }]],
      ['secrets[0].value', [{ ...secrets[0], value: 'é'.repeat(32768) + 'x' }]],
      ['secrets[0].value', [{ ...secrets[0], value: '' }]],
      ['secrets[0].placeholder', [{ ...secrets[0], placeholder: '' }]],
      ['secrets[1].placeholder', [secrets[0], { ...secrets[1], placeholder: '' }]],
    ])('rejects invalid %s before authentication or POST', async (field, input) => {
      const identity = jest.spyOn(GoogleAuth.prototype, 'getIdTokenClient').mockResolvedValue({
        getRequestHeaders: async () => new Headers({ authorization: 'Bearer test-token' }),
      } as any)
      await expect(
        client(url, { 'secretServer.devToken': undefined }).storeBoxSecrets('id', 'org', 'user', input),
      ).rejects.toMatchObject({ status: 400, response: expect.stringContaining(field) })
      expect(identity).not.toHaveBeenCalled()
      expect(requests).toHaveLength(0)
    })

    it.each([
      ['64 secrets', batch(64)],
      ['one-character name and one-byte value', [{ ...secrets[0], name: 'a', value: 'x' }]],
      ['64-character name', [{ ...secrets[0], name: 'a'.repeat(64) }]],
      ['64 normalized Unicode characters', [{ ...secrets[0], name: '😀'.repeat(64) }]],
      ['65536 ASCII bytes', [{ ...secrets[0], value: 'x'.repeat(65536) }]],
      ['65536 UTF-8 bytes', [{ ...secrets[0], value: 'é'.repeat(32768) }]],
      ['explicit placeholder', [{ ...secrets[0], placeholder: 'custom-placeholder' }]],
      ['omitted placeholder', [secrets[0]]],
    ])('accepts %s and transfers the effective placeholder', async (_label, input) => {
      respond = (response, body) =>
        response.end(
          JSON.stringify({
            secrets: body.secrets.map(({ name }, i) => ({
              name,
              secret_id: `11111111-1111-4111-8111-${i.toString(16).padStart(12, '0')}`,
            })),
          }),
        )
      const result = await client(url).storeBoxSecrets('id', 'org', 'user', input)
      expect(result).toHaveLength(input.length)
      expect(requests).toHaveLength(1)
      expect(requests[0].body.secrets).toEqual(
        input.map((secret) => ({
          ...secret,
          placeholder: secret.placeholder ?? `<BOXLITE_SECRET:${secret.name}>`,
        })),
      )
    })

    it('preserves previously accepted input when forwarding is disabled', async () => {
      const input = batch(65).map((secret) => ({
        ...secret,
        name: 'a'.repeat(65),
        value: 'x'.repeat(65537),
        placeholder: '',
      }))
      expect(await client(url, { 'secretServer.enabled': false }).storeBoxSecrets('id', 'org', undefined, input)).toBe(
        input,
      )
      expect(requests).toHaveLength(0)
    })
  })

  it.each([401, 503, 307, 204])(
    'fails status %s without retrying, redirecting, or exposing upstream detail',
    async (status) => {
      respond = (response) => {
        response.writeHead(status, { location: `${url}/redirected` })
        response.end('value-marker dummy-marker dev-token')
      }
      const failure = await client(url)
        .storeBoxSecrets('Ab12Cd34Ef56', 'org', 'user', secrets)
        .catch((error) => error)
      expect(failure.getStatus()).toBe(503)
      expect(failure.getResponse()).toEqual({ code: 'upstream_unavailable', message: 'Secret store unavailable' })
      expect(requests).toHaveLength(1)
      expect(JSON.stringify(logs.mock.calls)).not.toMatch(/value-marker|dummy-marker|dev-token/)
    },
  )

  it.each([
    {},
    { secrets: [] },
    { secrets: [{ name: 'first', secret_id: ids[0] }] },
    {
      secrets: [
        { name: 'first', secret_id: ids[0] },
        { name: 'first', secret_id: ids[1] },
      ],
    },
    {
      secrets: [
        { name: 'first', secret_id: ids[0] },
        { name: 'other', secret_id: ids[1] },
      ],
    },
    {
      secrets: [
        { name: 'first', secret_id: ids[0] },
        { name: 'second', secret_id: ids[0] },
      ],
    },
    {
      secrets: [
        { name: 'first', secret_id: 'invalid' },
        { name: 'second', secret_id: ids[1] },
      ],
    },
    { secrets: [null, null] },
  ])('rejects incomplete or ambiguous success mapping %j', async (body) => {
    respond = (response) => response.end(JSON.stringify(body))
    await expect(client(url).storeBoxSecrets('Ab12Cd34Ef56', 'org', 'user', secrets)).rejects.toMatchObject({
      status: 503,
    })
  })

  it.each([
    ['aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa', 'AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA'],
    ['AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA', 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa'],
  ])('rejects the same UUID with different casing: %s and %s', async (firstId, secondId) => {
    respond = (response) =>
      response.end(
        JSON.stringify({
          secrets: [
            { name: 'first', secret_id: firstId },
            { name: 'second', secret_id: secondId },
          ],
        }),
      )
    await expect(client(url).storeBoxSecrets('Ab12Cd34Ef56', 'org', 'user', secrets)).rejects.toMatchObject({
      status: 503,
    })
  })

  it('accepts distinct UUIDs with uppercase spelling', async () => {
    const firstId = 'AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA'
    respond = (response) =>
      response.end(
        JSON.stringify({
          secrets: [
            { name: 'first', secret_id: firstId },
            { name: 'second', secret_id: ids[1] },
          ],
        }),
      )
    const references = await client(url).storeBoxSecrets('Ab12Cd34Ef56', 'org', 'user', secrets)
    expect(references.map(({ secretId }) => secretId)).toEqual([firstId, ids[1]])
  })

  it('rejects malformed JSON', async () => {
    respond = (response) => response.end('value-marker')
    await expect(client(url).storeBoxSecrets('Ab12Cd34Ef56', 'org', 'user', secrets)).rejects.toMatchObject({
      status: 503,
    })
  })

  it('does not export malformed response contents through secret spans', async () => {
    respond = (response) => response.end('value-marker')
    await expect(client(url).storeBoxSecrets('Ab12Cd34Ef56', 'org', 'user', secrets)).rejects.toMatchObject({
      status: 503,
    })

    const telemetry = spanExporter.getFinishedSpans().map((span) => ({
      name: span.name,
      status: span.status,
      attributes: span.attributes,
      events: span.events,
    }))
    expect(telemetry.some((span) => span.name === 'secret.store_transfer')).toBe(true)
    expect(telemetry.find((span) => span.name === 'secret.store_transfer')?.status.code).toBe(SpanStatusCode.ERROR)
    expect(JSON.stringify(telemetry)).not.toContain('value-marker')
  })

  it('bounds a stalled response body', async () => {
    respond = (response) => {
      response.writeHead(201)
      response.write('{')
    }
    await expect(client(url).storeBoxSecrets('Ab12Cd34Ef56', 'org', 'user', secrets)).rejects.toMatchObject({
      status: 503,
    })
    expect(requests).toHaveLength(1)
    server.closeAllConnections()
  }, 10000)

  it('uses an ID token for the base audience independently of the transfer path', async () => {
    const identity = jest.spyOn(GoogleAuth.prototype, 'getIdTokenClient').mockResolvedValue({
      getRequestHeaders: async () => new Headers({ authorization: 'Bearer google-token' }),
    } as any)
    await client(url, { 'secretServer.devToken': undefined }).storeBoxSecrets('Ab12Cd34Ef56', 'org', 'user', secrets)
    expect(identity).toHaveBeenCalledWith(url)
    expect(requests[0].authorization).toBe('Bearer google-token')
  })

  it('fails identity acquisition before POST', async () => {
    jest.spyOn(GoogleAuth.prototype, 'getIdTokenClient').mockRejectedValue(new Error('value-marker'))
    await expect(
      client(url, { 'secretServer.devToken': undefined }).storeBoxSecrets('id', 'org', 'user', secrets),
    ).rejects.toMatchObject({ status: 503 })
    await expect(client(url).storeBoxSecrets('id', 'org', undefined, secrets)).rejects.toMatchObject({ status: 503 })
    expect(requests).toHaveLength(0)
  })

  it('does not export identity acquisition errors through secret spans', async () => {
    jest.spyOn(GoogleAuth.prototype, 'getIdTokenClient').mockRejectedValue(new Error('value-marker'))
    await expect(
      client(url, { 'secretServer.devToken': undefined }).storeBoxSecrets('id', 'org', 'user', secrets),
    ).rejects.toMatchObject({ status: 503 })

    const telemetry = spanExporter.getFinishedSpans().map((span) => ({
      name: span.name,
      status: span.status,
      attributes: span.attributes,
      events: span.events,
    }))
    expect(telemetry.find((span) => span.name === 'secret.store_auth')?.status.code).toBe(SpanStatusCode.ERROR)
    expect(JSON.stringify(telemetry)).not.toContain('value-marker')
  })

  it('refuses identity headers without authorization before POST', async () => {
    jest.spyOn(GoogleAuth.prototype, 'getIdTokenClient').mockResolvedValue({
      getRequestHeaders: async () => new Headers(),
    } as any)
    await expect(
      client(url, { 'secretServer.devToken': undefined }).storeBoxSecrets('id', 'org', 'user', secrets),
    ).rejects.toMatchObject({ status: 503, message: 'Secret store unavailable' })
    expect(requests).toHaveLength(0)
  })

  it('times out identity acquisition and never posts after a late completion', async () => {
    jest.useFakeTimers({ doNotFake: ['nextTick', 'setImmediate'] })
    let release: (value: any) => void
    jest.spyOn(GoogleAuth.prototype, 'getIdTokenClient').mockReturnValue(
      new Promise((resolve) => {
        release = resolve
      }),
    )
    const fetchSpy = jest.spyOn(global, 'fetch')
    try {
      const pending = expect(
        client(url, { 'secretServer.devToken': undefined }).storeBoxSecrets('id', 'org', 'user', secrets),
      ).rejects.toMatchObject({ status: 503 })
      await jest.advanceTimersByTimeAsync(6000)
      await pending
      release({ getRequestHeaders: async () => new Headers({ authorization: 'Bearer late' }) })
      await new Promise(setImmediate)
      expect(fetchSpy).not.toHaveBeenCalled()
    } finally {
      jest.useRealTimers()
    }
  })

  it('supports an explicit same-ID repeat against an idempotent fake', async () => {
    const service = client(url)
    const first = await service.storeBoxSecrets('Ab12Cd34Ef56', 'org', 'user', secrets)
    const second = await service.storeBoxSecrets('Ab12Cd34Ef56', 'org', 'user', secrets)
    expect(second).toEqual(first)
    expect(requests[1].body).toEqual(requests[0].body)
  })
})
