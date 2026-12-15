/*
 * SPDX-License-Identifier: AGPL-3.0
 * Copyright (c) 2026 BoxLite AI
 */

import { EventEmitter, once } from 'node:events'
import { json } from 'node:stream/consumers'
import { createServer, type IncomingMessage, type Server } from 'node:http'
import type { AddressInfo, Socket } from 'node:net'
import { performance } from 'node:perf_hooks'
import { WebSocket, WebSocketServer } from 'ws'
import { Logger } from '@nestjs/common'
import { BoxliteWsProxyService } from './boxlite-ws-proxy.service'
import { RunnerProxyAgents } from './runner-proxy-agents'
import { AuditService } from '../audit/services/audit.service'
import { AuditLog } from '../audit/entities/audit-log.entity'
import { AuditAction } from '../audit/enums/audit-action.enum'
import { OrganizationService } from '../organization/services/organization.service'

const jwtTenant = '34924b60-2fd2-4ae2-ac1d-c934a5d55cc6'

// Keep the installed proxy's actual upgrade and error handling.
jest.mock('http-proxy-middleware', () =>
  process.getBuiltinModule('node:module').createRequire(__filename)('http-proxy-middleware'),
)

function deferred<T = void>() {
  let resolve!: (value: T) => void
  const promise = new Promise<T>((done) => (resolve = done))
  return { promise, resolve }
}

describe('attach audit over real WebSocket connections', () => {
  let frontend: Server
  let runner: Server
  let sockets: Set<Socket>
  let runnerWs: WebSocketServer
  let clients: WebSocket[]
  let rows: Map<string, AuditLog>
  let changed: EventEmitter
  let audit: AuditService
  let runnerConfig: { apiUrl: string; apiKey: string }
  let proxyAgents: RunnerProxyAgents
  let upgrades: IncomingMessage[]
  let downstream: Socket[]
  let refusal:
    | number
    | 'reset'
    | 'hold'
    | { status: number; body: string; code?: string; truncate?: boolean }
    | undefined
  let retryAfter: string | undefined
  let authorized: boolean
  let base: string

  const snapshot = (row: AuditLog): AuditLog => ({ ...row, metadata: { ...row.metadata } })
  const attached = () => [...rows.values()].filter((row) => row.action === 'attach')
  const detached = () => [...rows.values()].filter((row) => row.action === 'detach')

  async function until(condition: () => boolean) {
    while (!condition()) await once(changed, 'change')
  }

  function openClient(mode = 'key', executionId = 'exec-1', extraHeaders = {}) {
    const query = mode === 'ticket' ? `?ticket=${'a'.repeat(43)}` : ''
    const tenant = mode === 'jwt' ? jwtTenant : 'org-1'
    const client = new WebSocket(
      `${base}/api/v1/${tenant}/boxes/public-name/executions/${executionId}/attach${query}`,
      {
        headers: mode === 'ticket' ? extraHeaders : { ...extraHeaders, authorization: `Bearer ${mode}-secret` },
      },
    )
    client.on('error', () => undefined)
    clients.push(client)
    return client
  }

  const closed = (client: WebSocket) => new Promise<void>((resolve) => client.once('close', () => resolve()))

  beforeEach(async () => {
    sockets = new Set()
    clients = []
    rows = new Map()
    changed = new EventEmitter()
    upgrades = []
    downstream = []
    refusal = undefined
    retryAfter = undefined
    authorized = true
    // Late writes from a previous test's session must land in that test's rows,
    // not in the fresh map the next test is asserting on.
    const currentRows = rows
    const currentChanged = changed
    const repo = {
      insert: async (row: AuditLog) => {
        currentRows.set(row.id, snapshot(row))
        currentChanged.emit('change')
      },
      findOne: async ({ where }: { where: { id: string } }) => {
        const row = currentRows.get(where.id)
        if (!row) throw new Error('Audit row not found')
        return snapshot(row)
      },
      save: async (row: AuditLog) => {
        currentRows.set(row.id, snapshot(row))
        currentChanged.emit('change')
        return row
      },
    }
    Object.assign(repo, {
      manager: {
        connection: {
          createQueryRunner: () => ({
            connect: async () => ({ end: async () => undefined, connection: { stream: { destroy: () => undefined } } }),
            startTransaction: async () => undefined,
            query: async () => [],
            commitTransaction: async () => undefined,
            rollbackTransaction: async () => undefined,
            release: async () => undefined,
            manager: { getRepository: () => repo },
          }),
        },
      },
    })
    audit = new AuditService(repo as never, { get: () => false } as never, {} as never, {} as never, {} as never)
    runnerWs = new WebSocketServer({ noServer: true })
    runner = createServer()
    runner.on('upgrade', (req, socket, head) => {
      upgrades.push(req)
      changed.emit('change')
      if (refusal === 'reset') return socket.destroy()
      if (refusal === 'hold') return
      if (refusal) {
        const retry = retryAfter ? `Retry-After: ${retryAfter}\r\n` : ''
        if (typeof refusal === 'object') {
          const payload = Buffer.from(refusal.body)
          const codeHeader = refusal.code ? `X-BoxLite-Error-Code: ${refusal.code}\r\n` : ''
          if (refusal.truncate) {
            socket.write(
              `HTTP/1.1 ${refusal.status} Rejected\r\n${retry}${codeHeader}Content-Type: application/json\r\nContent-Length: ${payload.length + 32}\r\nConnection: close\r\n\r\n${refusal.body}`,
            )
            return socket.destroy()
          }
          return socket.end(
            `HTTP/1.1 ${refusal.status} Rejected\r\n${retry}${codeHeader}Content-Type: application/json\r\nContent-Length: ${payload.length}\r\nConnection: close\r\n\r\n${refusal.body}`,
          )
        }
        return socket.end(`HTTP/1.1 ${refusal} Rejected\r\n${retry}Content-Length: 0\r\nConnection: close\r\n\r\n`)
      }
      runnerWs.handleUpgrade(req, socket, head, (ws) => {
        ws.on('message', (message) => ws.send(message))
        runnerWs.emit('connection', ws, req)
      })
    })
    await new Promise<void>((resolve) => runner.listen(0, '127.0.0.1', resolve))
    runnerConfig = { apiUrl: `http://127.0.0.1:${(runner.address() as AddressInfo).port}`, apiKey: 'runner-secret' }
    proxyAgents = new RunnerProxyAgents()
    const service = new BoxliteWsProxyService(
      {
        findApiKey: async (value: string) =>
          value === 'key-secret' ? { userId: 'key-user', organizationId: 'org-1', permissions: ['write:boxes'] } : null,
        findUser: async (id: string) => ({ userId: id, email: `${id}@example.test`, role: 'user' }),
      } as never,
      { findOne: async () => (authorized ? { role: 'owner' } : null) } as never,
      {
        findOne: async (id: string) => ({ id }),
        assertOrganizationIsNotSuspended: OrganizationService.prototype.assertOrganizationIsNotSuspended,
      } as never,
      {
        findOneByIdOrName: async () => ({ id: 'canonical-box', runnerId: 'runner' }),
        updateLastActivityAt: async () => undefined,
      } as never,
      { findOne: async () => runnerConfig } as never,
      {} as never,
      { verifyToken: async () => ({ sub: 'jwt-user' }) } as never,
      {
        consume: async () => ({
          userId: 'ticket-user',
          organizationId: 'org-1',
          boxId: 'canonical-box',
          execId: 'exec-1',
        }),
      } as never,
      audit,
      proxyAgents,
    )
    Object.assign(service, { redis: { get: async () => null, eval: async () => 1 } })
    frontend = createServer()
    frontend.on('upgrade', (req, socket, head) => {
      downstream.push(socket as Socket)
      void service.upgrade(req, socket as Socket, head)
    })
    // A test emits a synthetic close while the socket can still be open.
    for (const server of [frontend, runner]) server.on('connection', (socket) => sockets.add(socket))
    await new Promise<void>((resolve) => frontend.listen(0, '127.0.0.1', resolve))
    base = `ws://127.0.0.1:${(frontend.address() as AddressInfo).port}`
  })

  afterEach(async () => {
    jest.restoreAllMocks()
    for (const client of clients) client.terminate()
    for (const ws of runnerWs.clients) ws.terminate()
    for (const socket of sockets) socket.destroy()
    proxyAgents.onModuleDestroy()
    await Promise.all([frontend, runner].map((server) => new Promise<void>((resolve) => server.close(() => resolve()))))
    runnerWs.close()
  })

  it.each(['key', 'jwt', 'ticket'])(
    'records %s identity, canonical box and lifecycle without credentials or frames',
    async (mode) => {
      const client = openClient(mode)
      await once(client, 'open')
      await until(() => attached()[0]?.statusCode === 101)
      expect(detached()).toHaveLength(0)
      const attach = attached()[0]
      expect(attach.metadata?.connectionId).toMatch(/^[0-9a-f-]{36}$/)
      expect(attach).toMatchObject({
        actorId: `${mode}-user`,
        actorEmail: `${mode}-user@example.test`,
        organizationId: mode === 'jwt' ? jwtTenant : 'org-1',
        targetId: 'canonical-box',
        targetType: 'box',
        metadata: { executionId: 'exec-1', connectedAt: expect.any(String) },
      })
      expect(upgrades[0].url).toBe('/v1/boxes/canonical-box/executions/exec-1/attach')
      const echo = once(client, 'message')
      client.send('terminal-private-sentinel')
      expect((await echo)[0].toString()).toBe('terminal-private-sentinel')
      const done = closed(client)
      client.close()
      await done
      await until(() => detached().length === 1)
      expect(detached()[0]).toMatchObject({
        actorId: attach.actorId,
        statusCode: 200,
        targetId: attach.targetId,
        metadata: {
          connectionId: attach.metadata?.connectionId,
          executionId: 'exec-1',
          connectedAt: attach.metadata?.connectedAt,
          disconnectedAt: expect.any(String),
          durationMs: expect.any(Number),
          hadError: false,
        },
      })
      expect(detached()[0].metadata?.durationMs).toBeGreaterThanOrEqual(0)
      expect(rows.size).toBe(2)
      expect(JSON.stringify([...rows.values()])).not.toMatch(/secret|terminal-private-sentinel/)
    },
  )

  it('records Runner closure exactly once despite errors and duplicate close events', async () => {
    const client = openClient()
    await once(client, 'open')
    const socket = downstream[0]
    socket.emit('error', new Error('transport-secret'))
    for (const ws of runnerWs.clients) ws.terminate()
    await until(() => detached().length === 1)
    socket.emit('close', true)
    expect(detached()).toHaveLength(1)
    expect(detached()[0].metadata?.hadError).toBe(true)
    expect(JSON.stringify([...rows.values()])).not.toContain('transport-secret')
  })

  it.each([
    [404, 404, 'not_found', undefined],
    [403, 403, 'permission_denied', undefined],
    [401, 502, 'upstream_unavailable', undefined],
    ['reset', 502, 'upstream_unavailable', undefined],
    ['invalid-url', 500, 'internal', undefined],
    ['empty-url', 500, 'internal', undefined],
    [410, 410, 'session_reaped', undefined],
    [503, 503, 'upstream_unavailable', '12'],
    [503, 503, 'upstream_unavailable', undefined],
  ] as const)('exposes a typed refusal for %s (case %#)', async (failure, status, code, hint) => {
    retryAfter = hint
    if (failure === 'invalid-url') runnerConfig.apiUrl = 'not a valid URL'
    else if (failure === 'empty-url') runnerConfig.apiUrl = ''
    else refusal = failure
    const client = openClient('key', 'exec-1', { 'x-boxlite-authorization': 'caller-only' })
    const [, response] = (await once(client, 'unexpected-response')) as [unknown, IncomingMessage]
    expect(response.statusCode).toBe(status)
    expect(response.headers['x-boxlite-error-code']).toBe(code)
    if (failure === 503) expect(response.headers['retry-after']).toBe(hint ?? '5')
    expect(await json(response)).toMatchObject({
      message: failure === 404 ? 'Execution not found' : expect.any(String),
      code,
    })

    await until(() => attached()[0]?.statusCode !== undefined)
    expect(attached()[0].statusCode).toBe(typeof failure === 'number' ? failure : 0)
    expect(detached()).toHaveLength(0)
    if (failure === 401) {
      expect(upgrades[0].headers.authorization).toBe('Bearer runner-secret')
      expect(upgrades[0].headers['x-boxlite-authorization']).toBe('caller-only')
    }
  })

  it('preserves Runner error message and code on non-101 attach conflicts', async () => {
    refusal = {
      status: 409,
      code: 'invalid_state',
      body: JSON.stringify({ message: 'execution exec-1 already attached', code: 'invalid_state' }),
    }
    const client = openClient('key', 'exec-1')
    const [, response] = (await once(client, 'unexpected-response')) as [unknown, IncomingMessage]
    expect(response.statusCode).toBe(409)
    expect(response.headers['x-boxlite-error-code']).toBe('invalid_state')
    expect(await json(response)).toEqual({
      error: 'Conflict',
      message: 'execution exec-1 already attached',
      code: 'invalid_state',
    })
  })

  it('settles cleanly when the Runner closes mid-body on a non-101 refusal', async () => {
    refusal = {
      status: 409,
      code: 'invalid_state',
      body: '{"message":"partial',
      truncate: true,
    }
    const client = openClient('key', 'exec-1')
    const [, response] = (await once(client, 'unexpected-response')) as [unknown, IncomingMessage]
    expect(response.statusCode).toBe(409)
    expect(response.headers['x-boxlite-error-code']).toBe('invalid_state')
    expect(await json(response)).toEqual({
      error: 'Conflict',
      message: 'Conflict',
      code: 'invalid_state',
    })
  })

  it('continues forwarding when the initial audit insert fails', async () => {
    jest.spyOn(audit, 'createLog').mockRejectedValueOnce(new Error('database-secret'))
    const client = openClient()
    await once(client, 'open')
    expect(upgrades).toHaveLength(1)
    expect(rows.size).toBe(0)
    const echo = once(client, 'message')
    client.send('still-connected')
    expect((await echo)[0].toString()).toBe('still-connected')
  })

  it.each(['key', 'jwt', 'ticket'])('denies a %s without membership before auditing or forwarding', async (mode) => {
    authorized = false
    const client = openClient(mode)
    await closed(client)
    expect(upgrades).toHaveLength(0)
    expect(rows.size).toBe(0)
  })

  it('records unknown when a forwarded client disconnects before Runner accepts', async () => {
    refusal = 'hold'
    const client = openClient()
    await until(() => upgrades.length === 1)
    client.terminate()
    await until(() => attached()[0]?.statusCode === 0)
    expect(detached()).toHaveLength(0)
  })

  it('forwards the upgrade while the initial audit insertion is pending', async () => {
    const inserted = deferred()
    const release = deferred()
    const create = audit.createLog.bind(audit)
    jest.spyOn(audit, 'createLog').mockImplementationOnce(async (dto) => {
      inserted.resolve()
      await release.promise
      return create(dto)
    })
    const client = openClient()
    await inserted.promise
    await until(() => upgrades.length === 1)

    expect(upgrades).toHaveLength(1)
    release.resolve()
    await once(client, 'open')
    await until(() => attached()[0]?.statusCode === 101)
  })

  it('cleans up an early client close while insertion is pending without losing completion order', async () => {
    refusal = 'hold'
    const inserted = deferred()
    const release = deferred()
    const create = audit.createLog.bind(audit)
    jest.spyOn(audit, 'createLog').mockImplementationOnce(async (dto) => {
      inserted.resolve()
      await release.promise
      return create(dto)
    })
    const client = openClient()
    await inserted.promise
    await until(() => upgrades.length === 1)
    const done = new Promise<void>((resolve) => downstream[0].once('close', () => resolve()))
    client.terminate()
    await done
    expect(attached()).toHaveLength(0)
    release.resolve()
    for (let attempt = 0; attached()[0]?.statusCode !== 0 && attempt < 10; attempt++) {
      await new Promise(setImmediate)
    }
    expect(attached()[0]?.statusCode).toBe(0)
    expect(detached()).toHaveLength(0)
  })

  it('serializes detach after a delayed attach completion', async () => {
    const release = deferred()
    const completing = deferred()
    const update = audit.updateLog.bind(audit)
    jest.spyOn(audit, 'updateLog').mockImplementationOnce(async (id, dto) => {
      completing.resolve()
      await release.promise
      return update(id, dto)
    })
    const client = openClient()
    await once(client, 'open')
    client.close()
    await completing.promise
    expect(detached()).toHaveLength(0)
    expect(attached()[0].statusCode).toBeUndefined()
    release.resolve()
    await until(() => detached().length === 1)
    expect(attached()[0].statusCode).toBe(101)
    expect(detached()[0].metadata?.connectedAt).toEqual(expect.any(String))
    expect(attached()[0].metadata?.connectedAt).toBe(detached()[0].metadata?.connectedAt)
  })

  it('still records detach when completing attach fails', async () => {
    jest.spyOn(audit, 'updateLog').mockRejectedValueOnce(new Error('database-secret'))
    const client = openClient()
    await once(client, 'open')
    client.close()
    await until(() => detached().length === 1)
    expect(detached()[0].statusCode).toBe(200)
    expect(attached()[0].statusCode).toBeUndefined()
  })

  it('logs a fixed diagnostic once when detach insertion fails', async () => {
    const client = openClient()
    await once(client, 'open')
    const warned = deferred()
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => warned.resolve())
    const create = jest.spyOn(audit, 'createLog').mockRejectedValueOnce(new Error('database-secret'))
    client.close()
    await warned.promise
    downstream[0].emit('close', false)
    expect(create).toHaveBeenCalledTimes(1)
    expect(warn).toHaveBeenCalledWith('Failed to persist attach disconnect audit')
    expect(detached()).toHaveLength(0)
  })

  it('isolates concurrent sessions and completes attach before a session exceeds 30 minutes', async () => {
    const clock = jest.spyOn(performance, 'now').mockReturnValue(100)
    const first = openClient('key', 'exec-first')
    const second = openClient('jwt', 'exec-second')
    await Promise.all([once(first, 'open'), once(second, 'open')])
    await until(() => attached().filter((row) => row.statusCode === 101).length === 2)
    clock.mockReturnValue(31 * 60 * 1000 + 100)
    const connectedRows = attached()
    expect(new Set(connectedRows.map((row) => row.metadata?.connectionId)).size).toBe(2)
    second.close()
    await until(() => detached().length === 1)
    expect(detached()[0]).toMatchObject({
      actorId: 'jwt-user',
      metadata: { executionId: 'exec-second', durationMs: 31 * 60 * 1000 },
    })
    expect(first.readyState).toBe(WebSocket.OPEN)
    first.close()
    await until(() => detached().length === 2)
    for (const attach of connectedRows) {
      const detach = detached().find((row) => row.metadata?.connectionId === attach.metadata?.connectionId)
      expect(detach).toMatchObject({ actorId: attach.actorId, metadata: { executionId: attach.metadata?.executionId } })
    }
  })
})

describe('completed audit insertion console output', () => {
  it.each([200, 0, undefined])('prints only completed inserts (status %s)', async (statusCode) => {
    const log = jest.spyOn(Logger.prototype, 'log').mockImplementation(() => undefined)
    try {
      const service = new AuditService(
        { insert: async () => undefined } as never,
        { get: () => true } as never,
        {} as never,
        {} as never,
        {} as never,
      )
      const row = await service.createLog({ actorId: 'user', actorEmail: '', action: AuditAction.DETACH, statusCode })
      expect(log).toHaveBeenCalledTimes(statusCode === undefined ? 0 : 1)
      if (statusCode !== undefined) expect(log).toHaveBeenCalledWith(`AUDIT_ENTRY: ${JSON.stringify(row)}`)
    } finally {
      log.mockRestore()
    }
  })

  it('does not print completed records when disabled or insertion fails', async () => {
    const log = jest.spyOn(Logger.prototype, 'log').mockImplementation(() => undefined)
    try {
      const insert = jest.fn().mockResolvedValue(undefined)
      const config = { get: jest.fn().mockReturnValue(false) }
      const service = new AuditService({ insert } as never, config as never, {} as never, {} as never, {} as never)
      const dto = { actorId: 'user', actorEmail: '', action: AuditAction.DETACH, statusCode: 200 }
      await service.createLog(dto)
      config.get.mockReturnValue(true)
      insert.mockRejectedValue(new Error('insert failed'))
      await expect(service.createLog(dto)).rejects.toThrow('insert failed')
      expect(log).not.toHaveBeenCalled()
    } finally {
      log.mockRestore()
    }
  })
})
