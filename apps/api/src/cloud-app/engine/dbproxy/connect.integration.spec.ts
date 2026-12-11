import { once } from 'node:events'
import { createServer as createHttpServer, type Server } from 'node:http'
import { createServer as createTcpServer, type AddressInfo, type Socket } from 'node:net'
import { Client } from 'pg'
import WebSocket, { createWebSocketStream } from 'ws'
import { createCloudAppStore } from '../../../../test/cloud-app-store'
import type { Ctx } from '../ctx'
import type { SQLInputValue, Store } from '../db'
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
  /** The control plane's side of every connection, so a test can wait for one to be handled. */
  const serverSockets = new Set<Socket>()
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
    server.on('connection', (socket: Socket) => {
      serverSockets.add(socket)
      socket.on('close', () => serverSockets.delete(socket))
    })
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
  /** Carries the queries of one reader or owner session through a local TCP ingress, then closes the session. */
  async function carryQueries(role: 'reader' | 'owner', session: string) {
    const sockets = new Set<Socket>()
    const ingress = createTcpServer((socket) => {
      sockets.add(socket)
      const ws = new WebSocket(url + (role === 'owner' ? '?write=1' : ''), {
        headers: { authorization: 'Bearer test-member', 'x-boxlite-proxy-session': session },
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
      // The control plane handles the close asynchronously and records the end of the session there;
      // its side of the connection being gone means that has started.
      await Promise.all([...serverSockets].map((socket) => new Promise<void>((r) => socket.once('close', r))))
    }
  }
  /** The Activity row of a session once the control plane has recorded that it ended (3 s at the most). */
  async function closedActivity(session: string) {
    let detail: Record<string, unknown> = {}
    for (let attempt = 0; attempt < 60; attempt++) {
      const row = await fixture.store.get<{ detail: string }>(
        "SELECT detail FROM activity WHERE app_id = ? AND action = ? AND detail->>'session' = ? ORDER BY id DESC LIMIT 1",
        appId,
        'db.proxy',
        session,
      )
      if (row) detail = JSON.parse(row.detail)
      if (detail.ended_at) break
      await new Promise((r) => setTimeout(r, 50))
    }
    return detail
  }
  const closedReader = { role: 'reader', connections: 1, open: 0, refused: 2, statements: 7 }
  it.each(['reader', 'owner'] as const)(
    'carries simple and extended queries and records %s session activity',
    async (role) => {
      await carryQueries(role, 'test-session-' + role)
      expect(await closedActivity('test-session-' + role)).toMatchObject({
        role,
        connections: 1,
        open: 0,
        refused: role === 'reader' ? 2 : 0,
        statements: role === 'reader' ? 7 : 5,
      })
    },
  )
  it('records the end of a session that closes before the Activity row of its run exists', async () => {
    // A short session can be over while the control plane is still inserting that row.
    const store = fixture.store
    const recordActivity = store.recordActivity.bind(store)
    let release!: () => void
    const inserted = new Promise<void>((r) => (release = r))
    store.recordActivity = async (...args: Parameters<Store['recordActivity']>) => {
      await inserted
      return recordActivity(...args)
    }
    try {
      await carryQueries('reader', 'test-session-slow-insert')
    } finally {
      store.recordActivity = recordActivity
      release()
    }
    expect(await closedActivity('test-session-slow-insert')).toMatchObject(closedReader)
  })
  it('records the end of a session that closes while its opening state is still being written', async () => {
    const store = fixture.store
    const run = store.run.bind(store)
    let release!: () => void
    const released = new Promise<void>((r) => (release = r))
    let updates = 0
    let first!: () => void
    let second!: () => void
    const firstWritten = new Promise<void>((r) => (first = r))
    const secondWritten = new Promise<void>((r) => (second = r))
    store.run = async (sql: string, ...params: SQLInputValue[]) => {
      const update = sql.startsWith('UPDATE activity SET detail') ? ++updates : 0
      if (update === 1) await released
      const out = await run(sql, ...params)
      if (update === 1) first()
      if (update === 2) second()
      return out
    }
    try {
      await carryQueries('reader', 'test-session-slow-update')
      // Writes that wait for each other queue the closing state behind the held opening one.
      await Promise.race([secondWritten, new Promise<void>((r) => setTimeout(r, 300))])
      release()
      await firstWritten
    } finally {
      store.run = run
    }
    expect(await closedActivity('test-session-slow-update')).toMatchObject(closedReader)
  })
  // Sessions that start together race the control plane on two fronts: the
  // first connection's row is still being inserted when the others arrive, and
  // a row found by "latest of this app" belongs to whichever run inserted last.
  it('records every session of a burst that starts together', async () => {
    const sessions = Array.from({ length: 16 }, (_, index) => `burst-session-${index}`)
    await Promise.all(sessions.map((session) => carryQueries('reader', session)))
    for (const session of sessions) {
      expect(await closedActivity(session)).toMatchObject(closedReader)
    }
  }, 120_000)
  it('records one session that a connection pool opens at once', async () => {
    const shared = 'burst-session-shared'
    await Promise.all(Array.from({ length: 16 }, () => carryQueries('reader', shared)))
    expect(await closedActivity(shared)).toMatchObject({
      role: 'reader',
      connections: 16,
      open: 0,
      refused: 32,
      statements: 112,
    })
  }, 120_000)
  it('survives a failing Activity insert and lets the next connection record a fresh row', async () => {
    const store = fixture.store
    const recordActivity = store.recordActivity.bind(store)
    let release!: () => void
    const failed = new Promise<void>((r) => (release = r))
    let inserts = 0
    store.recordActivity = async (...args: Parameters<Store['recordActivity']>) => {
      // The run's insert hangs while a second connection joins it; it then fails.
      if (++inserts === 1) {
        await failed
        throw new Error('activity store down')
      }
      return recordActivity(...args)
    }
    // session.ts fires the tracker without awaiting it, so a failing write must be
    // contained by the tracker's caller: an escaped rejection exits the Node process.
    const rejections: unknown[] = []
    const onRejected = (reason: unknown) => rejections.push(reason)
    process.on('unhandledRejection', onRejected)
    try {
      await carryQueries('reader', 'failure-session-a')
      await carryQueries('reader', 'failure-session-a')
      release()
      await carryQueries('reader', 'failure-session-b')
    } finally {
      store.recordActivity = recordActivity
      process.off('unhandledRejection', onRejected)
      await new Promise<void>((r) => setImmediate(r))
      expect(rejections).toEqual([])
    }
    expect(
      await fixture.store.all(
        "SELECT id FROM activity WHERE app_id = ? AND action = 'db.proxy' AND detail->>'session' = ?",
        appId,
        'failure-session-a',
      ),
    ).toEqual([])
    expect(await closedActivity('failure-session-b')).toMatchObject(closedReader)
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
