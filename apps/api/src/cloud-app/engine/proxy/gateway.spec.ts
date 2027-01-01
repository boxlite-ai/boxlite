import { createHmac } from 'node:crypto'
import { createServer } from 'node:http'
import { once } from 'node:events'
import { json, text } from 'node:stream/consumers'
import { billingAdmission } from '../../../box/services/billing-admission'
import type { AddressInfo } from 'node:net'
import WebSocket, { WebSocketServer } from 'ws'
import { forward, type ForwardRequest } from './forward'
import { handleUpgrade } from './upgrade'
import type { Ctx } from '../ctx'
import type { AppRow, EnvRow } from '../db'

const proof = createHmac('sha256', 'gateway').update('port_closed').digest('hex')
const stoppedResponse = () => new Response(null, { status: 409, headers: { 'x-boxlite-error-code': 'stopped' } })

function site() {
  const app = { id: 'app-one', name: 'one', org_id: 'org-one' } as AppRow
  const env = {
    id: 'env-one',
    app_id: app.id,
    name: 'main',
    active_box_id: 'box',
    live_deployment: 1,
    public_url: 'https://one.example.test',
    box_url: 'http://tunnel.example.test',
    forward_secret: 'gateway',
  } as EnvRow
  const resources = {
    boxStatus: jest.fn().mockResolvedValue('running'),
    wake: jest.fn(),
    recentlyWoken: jest.fn(),
    appUrl: () => env.public_url,
    currentSpec: async () => ({}),
    effectiveAccess: async () => 'public',
  }
  const ctx = {
    resources,
    store: { envById: async () => env, appById: async () => app },
    origins: { consoleUrl: () => 'https://dashboard.example.test' },
  } as unknown as Ctx
  const request = (options: Partial<ForwardRequest> = {}) =>
    forward(ctx, app, env, { path: '/hello', method: 'GET', headers: new Headers(), body: null, ...options })
  return { request, ctx, env, resources }
}

describe('App origin gateway', () => {
  afterEach(() => {
    billingAdmission.replace([])
    jest.restoreAllMocks()
    jest.useRealTimers()
  })
  it('returns the billing error before checking or waking a deployed Box and resumes after recharge', async () => {
    const { request, resources } = site()
    const upstream = jest.spyOn(globalThis, 'fetch').mockResolvedValue(new Response('ok'))
    billingAdmission.replace(['org-one'])
    const response = await request()
    expect(response.status).toBe(403)
    expect(await response.json()).toEqual({
      error: {
        code: 'insufficient_balance',
        message: 'Insufficient balance. Top up your organization to continue.',
        next: 'Top up the organization, wait for the balance to sync, then retry.',
      },
    })
    expect(resources.boxStatus).not.toHaveBeenCalled()
    expect(resources.wake).not.toHaveBeenCalled()
    expect(upstream).not.toHaveBeenCalled()
    billingAdmission.replace(['org-two'])
    expect((await request()).status).toBe(200)
  })
  it('forwards the body, origin and application cookies and rewrites a redirect from the Box', async () => {
    const { request } = site()
    const headers = new Headers({
      location: 'http://tunnel.example.test/profile',
      'content-encoding': 'gzip',
      'x-app': 'hello',
    })
    for (const cookie of ['theme=dark; Path=/', 'bxl_session=internal', 'locale=en; Domain=example.test'])
      headers.append('set-cookie', cookie)
    const upstream = jest.spyOn(globalThis, 'fetch').mockResolvedValue(new Response(null, { status: 303, headers }))
    const response = await request({
      method: 'POST',
      body: new Response('form-data').body,
      headers: new Headers({ cookie: 'bxl_session=private; theme=dark', 'x-forwarded-for': '192.0.2.1' }),
      clientIp: '192.0.2.2',
    })
    const options = upstream.mock.calls[0][1]!
    expect(await new Response(options.body).text()).toBe('form-data')
    const sent = new Headers(options.headers)
    expect(sent.get('cookie')).toBe('theme=dark')
    expect(sent.get('x-forwarded-for')).toBe('192.0.2.1, 192.0.2.2')
    expect(sent.get('x-forwarded-host')).toBe('one.example.test')
    expect(response.status).toBe(303)
    expect(response.headers.get('location')).toBe('https://one.example.test/profile')
    expect(response.headers.getSetCookie()).toEqual(['theme=dark; Path=/'])
    expect(response.headers.get('content-encoding')).toBeNull()
  })
  it.each(['running', 'stopped'])('rechecks billing after resolving a %s Box', async (status) => {
    const { request, resources } = site()
    const upstream = jest.spyOn(globalThis, 'fetch')
    resources.boxStatus.mockImplementationOnce(async () => {
      billingAdmission.replace(['org-one'])
      return status
    })
    const response = await request()
    expect(response.status).toBe(403)
    expect(response.headers.get('X-BoxLite-Error-Code')).toBe('insufficient_balance')
    expect(resources.wake).not.toHaveBeenCalled()
    expect(upstream).not.toHaveBeenCalled()
  })

  it('does not wake a Box if the balance drops before the tunnel reports it stopped', async () => {
    const { request, resources } = site()
    jest.spyOn(globalThis, 'fetch').mockImplementationOnce(async () => {
      billingAdmission.replace(['org-one'])
      return stoppedResponse()
    })
    const response = await request()
    expect(response.status).toBe(403)
    expect(await response.json()).toMatchObject({ error: { code: 'insufficient_balance' } })
    expect(resources.wake).not.toHaveBeenCalled()
  })
  it.each(['json', 'html'])('renders unavailable, missing and sleeping App responses as %s', async (format) => {
    const { request, resources, env } = site()
    const headers = new Headers({ accept: format === 'html' ? 'text/html' : 'application/json' })
    async function check(status: number, code: string) {
      const res = await request({ headers })
      expect(res.status).toBe(status)
      if (format === 'html') expect(await res.text()).toContain('<h1>')
      else expect(await res.json()).toMatchObject({ error: { code } })
    }
    resources.boxStatus.mockResolvedValue('missing')
    await check(503, 'unavailable')
    resources.boxStatus.mockResolvedValue('stopped')
    resources.wake.mockResolvedValue('started')
    resources.recentlyWoken.mockResolvedValue(true)
    jest.spyOn(globalThis, 'fetch').mockRejectedValue(new Error('tunnel not up yet'))
    await check(503, 'starting')
    expect(resources.wake).toHaveBeenCalledWith('box')
    resources.wake.mockResolvedValue('failed')
    await check(503, 'unavailable')
    env.live_deployment = null
    await check(503, 'not_deployed')
  })
  it('returns the billing error when the wake itself is refused for balance', async () => {
    const { request, resources } = site()
    resources.boxStatus.mockResolvedValue('stopped')
    resources.wake.mockResolvedValue('insufficient_balance')
    const stopped = await request()
    expect(stopped.status).toBe(403)
    expect(await stopped.json()).toMatchObject({ error: { code: 'insufficient_balance' } })
    resources.boxStatus.mockResolvedValue('running')
    jest.spyOn(globalThis, 'fetch').mockResolvedValueOnce(stoppedResponse())
    const reported = await request()
    expect(reported.status).toBe(403)
    expect(await reported.json()).toMatchObject({ error: { code: 'insufficient_balance' } })
    expect(resources.wake).toHaveBeenCalledTimes(2)
  })
  it('wakes a Box reported stopped by the tunnel despite a cached running state', async () => {
    const { request, resources } = site()
    resources.wake.mockResolvedValue('started')
    resources.recentlyWoken.mockResolvedValue(true)
    jest
      .spyOn(globalThis, 'fetch')
      .mockResolvedValueOnce(
        Response.json({ code: 'stopped' }, { status: 409, headers: { 'X-BoxLite-Error-Code': 'stopped' } }),
      )
      .mockRejectedValueOnce(new Error('tunnel not up yet'))
    expect(await (await request({ readyMs: 0 })).json()).toMatchObject({ error: { code: 'starting' } })
    expect(resources.wake).toHaveBeenCalledWith('box')
  })

  it.each([409, 503])('preserves an application %i that mentions startup', async (status) => {
    const { request, resources } = site()
    const body = { code: 'custom_error', message: 'box_starting dependency failed' }
    jest.spyOn(globalThis, 'fetch').mockResolvedValueOnce(Response.json(body, { status }))
    expect(await (await request()).json()).toEqual(body)
    expect(resources.wake).not.toHaveBeenCalled()
  })

  it('returns a stalled 503 stream with its prefix and later bytes intact', async () => {
    const { request } = site()
    const stream = new TransformStream<Uint8Array, Uint8Array>()
    const writer = stream.writable.getWriter()
    jest.spyOn(globalThis, 'fetch').mockResolvedValueOnce(new Response(stream.readable, { status: 503 }))
    const response = await request()
    const bytes = response.arrayBuffer()
    await writer.write(new TextEncoder().encode('BOX_STOPPED'))
    await writer.write(new Uint8Array([0x80]))
    await writer.close()
    expect(new Uint8Array(await bytes)).toEqual(new Uint8Array([...new TextEncoder().encode('BOX_STOPPED'), 0x80]))
  }, 2000)

  it('passes through a large 503 without interpreting a truncated startup message', async () => {
    const { request } = site()
    const text = 'BOX_STOPPED' + ' '.repeat(8192)
    jest.spyOn(globalThis, 'fetch').mockResolvedValueOnce(new Response(text, { status: 503 }))
    expect(await (await request()).text()).toBe(text)
  })

  it('shows startup while the supervisor waits for the service to listen', async () => {
    const { request, resources } = site()
    jest
      .spyOn(globalThis, 'fetch')
      .mockResolvedValueOnce(
        new Response(null, { status: 503, headers: { 'x-boxlite-port-closed': proof, 'Retry-After': '3' } }),
      )
    expect(await (await request({ readyMs: 0 })).json()).toMatchObject({ error: { code: 'starting' } })
    expect(resources.wake).not.toHaveBeenCalled()
  })

  it.each([{ code: 'BOX_STOPPED' }, { code: 'box_starting' }, { error: 'service_unavailable' }])(
    'preserves app 503 %j despite a retry hint',
    async (body) => {
      const { request, resources } = site()
      const upstream = jest
        .spyOn(globalThis, 'fetch')
        .mockResolvedValueOnce(
          Response.json(body, { status: 503, headers: { 'retry-after': '3', 'x-boxlite-port-closed': 'forged' } }),
        )
      const response = await request()
      expect(await response.json()).toEqual(body)
      expect(response.headers.has('x-boxlite-port-closed')).toBe(false)
      expect(resources.wake).not.toHaveBeenCalled()
      expect(upstream).toHaveBeenCalledTimes(1)
    },
  )
  it('recognizes a tunnel readiness marker on HEAD without a response body', async () => {
    const { request, resources } = site()
    jest
      .spyOn(globalThis, 'fetch')
      .mockResolvedValueOnce(new Response(null, { status: 503, headers: { 'x-boxlite-error-code': 'box_starting' } }))
    expect((await request({ method: 'HEAD', readyMs: 0 })).headers.get('x-boxlite-starting')).toBe('1')
    expect(resources.wake).not.toHaveBeenCalled()
  })
  it('keeps a pending join from reaching the application', async () => {
    const { request, resources } = site()
    resources.boxStatus.mockResolvedValue('stopped')
    resources.wake.mockResolvedValue('starting')
    const upstream = jest.spyOn(globalThis, 'fetch')
    expect((await request()).headers.get('x-boxlite-starting')).toBe('1')
    expect(upstream).not.toHaveBeenCalled()
  })
  it('distinguishes wake-up responses, an App-provided 503, a gateway failure and a timeout', async () => {
    const { request, resources } = site()
    const upstream = jest.spyOn(globalThis, 'fetch')
    upstream.mockResolvedValueOnce(stoppedResponse())
    expect(await (await request({ readyMs: 0 })).json()).toMatchObject({ error: { code: 'starting' } })
    expect(resources.wake).toHaveBeenCalled()
    upstream.mockResolvedValueOnce(new Response('maintenance', { status: 503 }))
    expect(await (await request()).text()).toBe('maintenance')
    upstream.mockRejectedValueOnce(new Error('tunnel unavailable'))
    expect(await (await request()).json()).toMatchObject({ error: { code: 'bad_gateway' } })
    upstream.mockImplementationOnce(
      (_url, init) =>
        new Promise((_resolve, reject) => init!.signal!.addEventListener('abort', () => reject(new Error('deadline')))),
    )
    expect((await request({ timeoutMs: 5 })).status).toBe(504)
  })
  it.each([502, 504])('preserves an application %i immediately after wake', async (status) => {
    const { request, resources } = site()
    resources.boxStatus.mockResolvedValue('stopped')
    resources.wake.mockResolvedValue('started')
    const upstream = jest.spyOn(globalThis, 'fetch').mockResolvedValueOnce(new Response('maintenance', { status }))
    const response = await request()
    expect([response.status, await response.text()]).toEqual([status, 'maintenance'])
    expect(upstream).toHaveBeenCalledTimes(1)
  })
  it('forwards to the app once its port opens after a wake instead of a startup page', async () => {
    jest.useFakeTimers()
    const { request, resources } = site()
    resources.boxStatus.mockResolvedValue('stopped')
    resources.wake.mockResolvedValue('started')
    resources.recentlyWoken.mockResolvedValue(true)
    const upstream = jest
      .spyOn(globalThis, 'fetch')
      .mockResolvedValueOnce(
        new Response(null, { status: 502, headers: { 'x-boxlite-error-code': 'guest_unreachable' } }),
      )
      .mockResolvedValueOnce(
        new Response(null, { status: 503, headers: { 'x-boxlite-port-closed': proof, 'Retry-After': '3' } }),
      )
      .mockResolvedValueOnce(new Response('<h1>app</h1>', { status: 200 }))
    const pending = request()
    await jest.advanceTimersByTimeAsync(1_000)
    const response = await pending
    expect(response.status).toBe(200)
    expect(await response.text()).toBe('<h1>app</h1>')
    expect(upstream).toHaveBeenCalledTimes(3)
  })

  it('keeps the startup page with its retry hint when the port does not open within the window', async () => {
    jest.useFakeTimers()
    const { request, resources } = site()
    resources.boxStatus.mockResolvedValue('stopped')
    resources.wake.mockResolvedValue('started')
    resources.recentlyWoken.mockResolvedValue(true)
    jest
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(null, { status: 502, headers: { 'x-boxlite-error-code': 'guest_unreachable' } }))
    const pending = request({ readyMs: 1_000 })
    await jest.advanceTimersByTimeAsync(1_500)
    const response = await pending
    expect(response.status).toBe(503)
    expect(response.headers.get('retry-after')).toBe('3')
    expect(response.headers.get('x-boxlite-starting')).toBe('1')
    expect(await response.json()).toMatchObject({ error: { code: 'starting' } })
  })

  it('tells a failed wake at once and does not retry a request with a body', async () => {
    jest.useFakeTimers()
    const { request, resources } = site()
    resources.boxStatus.mockResolvedValue('stopped')
    resources.wake.mockResolvedValue('failed')
    const unavailable = await request()
    expect(unavailable.status).toBe(503)
    expect(unavailable.headers.get('retry-after')).toBe('60')
    expect(await unavailable.json()).toMatchObject({ error: { code: 'unavailable' } })
    resources.wake.mockResolvedValue('started')
    const upstream = jest
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(null, { status: 502, headers: { 'x-boxlite-error-code': 'guest_unreachable' } }))
    resources.recentlyWoken.mockResolvedValue(true)
    const posted = request({ method: 'POST', body: new Response('form').body })
    await jest.advanceTimersByTimeAsync(100)
    expect((await posted).status).toBe(503)
    expect(upstream).not.toHaveBeenCalled()
  })

  it.each(['POST', 'DELETE'])('does not replay a bodyless %s on a startup marker', async (method) => {
    const { request } = site()
    const upstream = jest
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(null, { status: 503, headers: { 'x-boxlite-error-code': 'box_starting' } }))
    expect((await request({ method })).headers.get('retry-after')).toBe('3')
    expect(upstream).toHaveBeenCalledTimes(1)
  })

  it('bounds repeated stopped responses and wakes only once', async () => {
    jest.useFakeTimers()
    const { request, resources } = site()
    const upstream = jest
      .spyOn(globalThis, 'fetch')
      .mockImplementation(
        async () => new Response(null, { status: 409, headers: { 'x-boxlite-error-code': 'stopped' } }),
      )
    const result = request({ readyMs: 500 })
    await jest.advanceTimersByTimeAsync(1000)
    expect((await result).headers.get('retry-after')).toBe('3')
    expect(resources.wake).toHaveBeenCalledTimes(1)
    expect(upstream.mock.calls.length).toBeLessThanOrEqual(3)
  })

  it('strips platform markers an application sets and vouches for the public host to the proxy', async () => {
    const { request, ctx } = site()
    Object.assign(ctx, { config: { proxyApiKey: 'proxy-key' } })
    const upstream = jest
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(
        new Response('ok', { status: 200, headers: { 'x-boxlite-starting': '1', 'X-BoxLite-Error-Code': 'stopped' } }),
      )
    const response = await request({ headers: new Headers({ 'x-boxlite-public-host': 'forged' }) })
    expect(response.status).toBe(200)
    expect(response.headers.get('x-boxlite-starting')).toBeNull()
    expect(response.headers.get('x-boxlite-error-code')).toBeNull()
    const sent = new Headers(upstream.mock.calls[0][1]?.headers)
    const proof = sent.get('x-boxlite-public-host') ?? ''
    expect(proof).toMatch(/^\d+\.[0-9a-f]{64}\./)
    const [expiry, rest] = [proof.slice(0, proof.indexOf('.')), proof.slice(proof.indexOf('.') + 1)]
    const [mac, host] = [rest.slice(0, rest.indexOf('.')), rest.slice(rest.indexOf('.') + 1)]
    expect(host).toBe('one.example.test')
    expect(sent.get('x-boxlite-gateway')).toBe('gateway')
    expect(
      createHmac('sha256', 'proxy-key').update(`boxlite-public-host-v1\n${expiry}\none.example.test`).digest('hex'),
    ).toBe(mac)
  })

  it('relays an upgraded connection and wakes a sleeping Box on reconnect', async () => {
    const { ctx, env, resources } = site()
    const upstream = createServer(),
      gateway = createServer()
    const echo = new WebSocketServer({ server: upstream })
    const headers = jest.fn()
    echo.on('connection', (ws, req) => {
      headers(req.url, req.headers)
      ws.on('message', (bytes) => ws.send(bytes))
    })
    gateway.on('upgrade', (req, socket, head) => void handleUpgrade(ctx, req, socket, head, env.id))
    upstream.listen(0, '127.0.0.1')
    gateway.listen(0, '127.0.0.1')
    await Promise.all([once(upstream, 'listening'), once(gateway, 'listening')])
    env.box_url = 'http://127.0.0.1:' + (upstream.address() as AddressInfo).port
    const url = 'ws://127.0.0.1:' + (gateway.address() as AddressInfo).port + '/socket?room=one'
    const client = new WebSocket(url, { headers: { cookie: 'bxl_session=app; theme=dark' } })
    try {
      await once(client, 'open')
      const received = once(client, 'message')
      client.send('hello')
      expect((await received)[0].toString()).toBe('hello')
      expect(headers).toHaveBeenCalledWith(
        '/socket?room=one',
        expect.objectContaining({ cookie: 'theme=dark', 'x-boxlite-gateway': 'gateway' }),
      )
      billingAdmission.replace(['org-one'])
      const refused = new WebSocket(url)
      expect((await once(refused, 'error'))[0].message).toContain('403')
      expect(resources.wake).not.toHaveBeenCalled()
      billingAdmission.replace([])
      resources.boxStatus.mockResolvedValue('stopped')
      const sleeping = new WebSocket(url)
      expect((await once(sleeping, 'error'))[0].message).toContain('503')
      expect(resources.wake).toHaveBeenCalledWith(env.active_box_id)
    } finally {
      client.terminate()
      for (const ws of echo.clients) ws.terminate()
      echo.close()
      await Promise.all([upstream, gateway].map((s) => new Promise<void>((resolve) => s.close(() => resolve()))))
    }
  }, 15_000)

  it('gives a WebSocket the retry hints an HTTP request gets, and keeps real upstream statuses', async () => {
    const { ctx, env, resources } = site()
    const gateway = createServer()
    const upstream = createServer()
    gateway.on('upgrade', (req, socket, head) => void handleUpgrade(ctx, req, socket, head, env.id))
    upstream.listen(0, '127.0.0.1')
    gateway.listen(0, '127.0.0.1')
    await Promise.all([once(upstream, 'listening'), once(gateway, 'listening')])
    env.box_url = 'http://127.0.0.1:' + (upstream.address() as AddressInfo).port
    const url = 'ws://127.0.0.1:' + (gateway.address() as AddressInfo).port + '/socket'
    const answer = async () => {
      const client = new WebSocket(url)
      client.on('error', () => undefined)
      const [, response] = await once(client, 'unexpected-response')
      const raw = await text(response)
      client.terminate()
      return [response.statusCode, response.headers, raw ? JSON.parse(raw) : undefined] as const
    }
    const reply = (statusLine: string, headers: string, body = '') =>
      upstream.once('upgrade', (_req, socket) =>
        socket.end(`HTTP/1.1 ${statusLine}\r\n${headers}Content-Length: ${Buffer.byteLength(body)}\r\n\r\n${body}`),
      )
    try {
      resources.boxStatus.mockResolvedValue('stopped')
      resources.wake.mockResolvedValue('started')
      let [status, headers, body] = await answer()
      expect([status, headers['retry-after'], headers['x-boxlite-starting']]).toEqual([503, '3', '1'])
      expect(body).toMatchObject({ error: { code: 'starting' } })
      resources.wake.mockResolvedValue('failed')
      ;[status, headers, body] = await answer()
      expect([status, headers['retry-after'], headers['x-boxlite-starting']]).toEqual([503, '60', undefined])
      expect(body).toMatchObject({ error: { code: 'unavailable' } })
      resources.boxStatus.mockResolvedValue('running')
      resources.recentlyWoken.mockResolvedValue(false)
      resources.recentlyWoken.mockRejectedValueOnce(new Error('wake lookup failed'))
      upstream.once('upgrade', (_req, socket) => socket.destroy())
      expect((await answer())[0]).toBe(502)
      reply('502 Bad Gateway', '')
      ;[status, headers] = await answer()
      expect([status, headers['retry-after']]).toEqual([502, undefined])
      reply('503 Service Unavailable', 'Retry-After: 30\r\nContent-Type: application/json\r\n', '{"maintenance":true}')
      ;[status, headers] = await answer()
      expect([status, headers['retry-after'], headers['x-boxlite-starting']]).toEqual([503, undefined, undefined])
      // The gateway's own startup marker and a 502 right after a wake both ask for a retry in 3 s.
      const marker = JSON.stringify({ error: 'service_unavailable' })
      resources.wake.mockClear()
      reply('503 Service Unavailable', 'Retry-After: 3\r\n', '{"code":"BOX_STOPPED"}')
      ;[status, headers] = await answer()
      expect([status, headers['x-boxlite-starting']]).toEqual([503, undefined])
      expect(resources.wake).not.toHaveBeenCalled()
      reply('503 Service Unavailable', `Retry-After: 3\r\nX-BoxLite-Port-Closed: ${proof}\r\n`, marker)
      ;[status, headers, body] = await answer()
      expect([status, headers['retry-after'], headers['x-boxlite-starting']]).toEqual([503, '3', '1'])
      expect(body).toMatchObject({ error: { code: 'starting' } })
      resources.recentlyWoken.mockResolvedValue(true)
      reply('502 Bad Gateway', '')
      ;[status, headers] = await answer()
      expect([status, headers['retry-after']]).toEqual([502, undefined])
      reply('502 Bad Gateway', 'X-BoxLite-Error-Code: guest_unreachable\r\n')
      ;[status, headers, body] = await answer()
      expect([status, headers['retry-after'], body]).toMatchObject([503, '3', { error: { code: 'starting' } }])
      reply('403 Forbidden', 'Content-Type: text/plain\r\n', 'no')
      ;[status] = await answer()
      expect(status).toBe(403)
    } finally {
      await Promise.all(
        [upstream, gateway].map((server) => new Promise<void>((resolve) => server.close(() => resolve()))),
      )
    }
  }, 15_000)

  it('returns the billing error if admission changes during a WebSocket upgrade', async () => {
    const { ctx, env, resources } = site()
    const gateway = createServer()
    const upstream = createServer()
    gateway.on('upgrade', (req, socket, head) => void handleUpgrade(ctx, req, socket, head, env.id))
    upstream.listen(0, '127.0.0.1')
    gateway.listen(0, '127.0.0.1')
    await Promise.all([once(upstream, 'listening'), once(gateway, 'listening')])
    env.box_url = 'http://127.0.0.1:' + (upstream.address() as AddressInfo).port
    const url = 'ws://127.0.0.1:' + (gateway.address() as AddressInfo).port + '/socket'
    async function expectDenied() {
      const client = new WebSocket(url)
      const [, response] = await once(client, 'unexpected-response')
      expect(response.statusCode).toBe(403)
      expect(response.headers['x-boxlite-error-code']).toBe('insufficient_balance')
      expect(await json(response)).toMatchObject({
        error: { code: 'insufficient_balance', message: 'Insufficient balance. Top up your organization to continue.' },
      })
    }
    try {
      for (const state of ['stopped', 'running']) {
        resources.boxStatus.mockImplementationOnce(async () => {
          billingAdmission.replace(['org-one'])
          return state
        })
        await expectDenied()
        billingAdmission.replace([])
      }
      expect(resources.wake).not.toHaveBeenCalled()

      resources.boxStatus.mockResolvedValueOnce('stopped')
      resources.wake.mockResolvedValueOnce('insufficient_balance')
      await expectDenied()
      expect(resources.wake).toHaveBeenCalledTimes(1)

      upstream.once('upgrade', (_req, socket) => {
        socket.end('HTTP/1.1 403 Forbidden\r\nX-BoxLite-Error-Code: insufficient_balance\r\nContent-Length: 0\r\n\r\n')
      })
      await expectDenied()

      upstream.once('upgrade', (_req, socket) => {
        billingAdmission.replace(['org-one'])
        socket.end('HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n')
      })
      await expectDenied()
    } finally {
      await Promise.all(
        [upstream, gateway].map((server) => new Promise<void>((resolve) => server.close(() => resolve()))),
      )
    }
  })
})
