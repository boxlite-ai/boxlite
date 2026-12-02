import { once } from 'node:events'
import { createServer as createHttpServer, type Server } from 'node:http'
import { createServer as createTcpServer, type AddressInfo, type Socket } from 'node:net'
import { Client } from 'pg'
import WebSocket, { createWebSocketStream } from 'ws'
import { createCloudAppStore } from '../../../../test/cloud-app-store'
import type { Ctx } from '../ctx'
import { createApp } from '../services/apps'
import { principalStorage } from '../platform-principal'
import { ensureSqlParser } from '../sqlguard'
import { handleDbConnect, MAX_CONNECTIONS_PER_ENV } from './index'

const describeDatabase = process.env.DB_HOST ? describe : describe.skip
jest.setTimeout(90000)

describeDatabase('PostgreSQL sessions over the App WebSocket endpoint', () => {
  let fixture: Awaited<ReturnType<typeof createCloudAppStore>>
  let server: Server
  let url: string
  let ctx: Ctx
  let appId: string
  const loginUrl = jest.fn()
  beforeAll(async () => {
    await ensureSqlParser()
    fixture = await createCloudAppStore()
    ctx = { store: fixture.store, appdb: { loginUrl } } as unknown as Ctx
    const app = await createApp(ctx, 'database')
    appId = app.id
    const env = (await fixture.store.envByName(appId, 'main'))!
    const upstream = new URL('postgresql://localhost')
    upstream.hostname = process.env.DB_HOST!
    upstream.port = process.env.DB_PORT ?? '5432'
    upstream.username = process.env.DB_USERNAME!
    upstream.password = process.env.DB_PASSWORD!
    upstream.pathname = '/' + process.env.DB_DATABASE!
    loginUrl.mockResolvedValue(upstream.href)
    await fixture.store.updateEnv(env.id, { db_url: upstream.href })
    server = createHttpServer()
    const member = {
      organizationId: fixture.organizationId,
      userId: 'db-user',
      actor: 'test-member',
      permissions: ['read:apps', 'write:apps'],
    }
    server.on('upgrade', (req, socket, head) => {
      const upgrade = () => handleDbConnect(ctx, req, socket, head)
      if (req.headers.authorization === 'Bearer test-member') void principalStorage.run(member, upgrade)
      else void upgrade()
    })
    server.listen(0, '127.0.0.1')
    await once(server, 'listening')
    url = 'ws://127.0.0.1:' + (server.address() as AddressInfo).port + '/v1/apps/database/envs/main/db/connect'
  })
  afterAll(async () => {
    if (server?.listening) await new Promise<void>((r) => server.close(() => r()))
    await fixture?.close()
  })
  it('requires the platform identity and resolves the environment before the handshake', async () => {
    async function status(path: string, headers: Record<string, string>) {
      const socket = new WebSocket(path, { headers })
      const [error] = await once(socket, 'error')
      return (error as Error).message
    }
    expect(await status(url, {})).toContain('401')
    const headers = { authorization: 'Bearer test-member' }
    expect(await status(url.replace('/database/', '/unknown/'), headers)).toContain('404')
    const withoutDatabase = await createApp(ctx, 'empty-db')
    expect(await status(url.replace('/database/', '/' + withoutDatabase.id + '/'), headers)).toContain('404')
    const target = ctx.appdb.loginUrl
    ctx.appdb.loginUrl = undefined
    try {
      expect(await status(url, headers)).toContain('503')
    } finally {
      ctx.appdb.loginUrl = target
    }

    expect(await status(url.replace('/main/', '/staging/'), { authorization: 'Bearer test-member' })).toContain('404')
  })
  it.each(['reader', 'owner'])('carries simple and extended queries and records %s session activity', async (role) => {
    const sockets = new Set<Socket>()
    const ingress = createTcpServer((socket) => {
      sockets.add(socket)
      const ws = new WebSocket(url + (role === 'owner' ? '?write=1' : ''), {
        headers: { authorization: 'Bearer test-member', 'x-boxlite-proxy-session': 'test-session-' + role },
      })
      const tunnel = createWebSocketStream(ws)
      socket.pipe(tunnel).pipe(socket)
      tunnel.on('error', (e) => socket.destroy(e))
      socket.on('error', () => tunnel.destroy())
      socket.on('close', () => {
        sockets.delete(socket)
        tunnel.destroy()
      })
    })
    ingress.listen(0, '127.0.0.1')
    await once(ingress, 'listening')
    const pg = new Client({
      host: '127.0.0.1',
      port: (ingress.address() as AddressInfo).port,
      user: 'local',
      database: 'local',
      application_name: 'integration',
      connectionTimeoutMillis: 10000,
    })
    try {
      await pg.connect()
      const response = await pg.query("SELECT current_setting('application_name') AS name")
      expect(response.rows[0].name).toBe('boxlite-proxy:integration')
      for (const n of [100, 1000, 70000]) {
        const value = 'x'.repeat(n)
        expect((await pg.query('SELECT $1::text AS echo', [value])).rows[0].echo).toBe(value)
      }
      if (role === 'reader') {
        await expect(pg.query('INSERT INTO sample VALUES (1)')).rejects.toMatchObject({ code: '42501' })
        await expect(pg.query('INSERT INTO sample VALUES ($1)', [2])).rejects.toMatchObject({ code: '42501' })
      }
      expect((await pg.query('SELECT 1 AS ok')).rows[0].ok).toBe(1)
      expect(loginUrl).toHaveBeenCalledWith(expect.any(String), role, { refresh: false })
    } finally {
      await pg.end()
      for (const socket of sockets) socket.destroy()
      await new Promise<void>((r) => ingress.close(() => r()))
    }
    // Closing the local socket starts an asynchronous activity update at the control plane.
    let detail: Record<string, unknown> = {}
    for (let attempt = 0; attempt < 60; attempt++) {
      const row = await fixture.store.get<{ detail: string }>(
        "SELECT detail FROM activity WHERE app_id = ? AND action = ? AND detail->>'session' = ? ORDER BY id DESC LIMIT 1",
        appId,
        'db.proxy',
        'test-session-' + role,
      )
      if (row) detail = JSON.parse(row.detail)
      if (detail.ended_at) break
      await new Promise((r) => setTimeout(r, 50))
    }
    expect(detail).toMatchObject({
      role,
      connections: 1,
      open: 0,
      refused: role === 'reader' ? 2 : 0,
      statements: role === 'reader' ? 7 : 5,
    })
  })
  it('releases the environment connection budget when idle WebSockets disconnect before login', async () => {
    const headers = { authorization: 'Bearer test-member' }
    const connections: WebSocket[] = []
    try {
      for (let i = 0; i < MAX_CONNECTIONS_PER_ENV; i++) {
        const socket = new WebSocket(url, { headers })
        connections.push(socket)
        await once(socket, 'open')
      }
      const full = new WebSocket(url, { headers })
      const [error] = await once(full, 'error')
      expect(error.message).toContain('429')
      const freed = connections.pop()!
      const closed = once(freed, 'close')
      freed.close()
      await closed
      const replacement = new WebSocket(url, { headers })
      connections.push(replacement)
      await once(replacement, 'open')
      expect(replacement.readyState).toBe(WebSocket.OPEN)
    } finally {
      await Promise.all(
        connections.map(async (ws) => {
          if (ws.readyState === WebSocket.CLOSED) return
          const closed = once(ws, 'close')
          ws.close()
          await closed
        }),
      )
    }
  })
})
