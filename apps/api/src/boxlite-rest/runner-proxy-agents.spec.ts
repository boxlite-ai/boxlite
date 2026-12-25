/*
 * SPDX-License-Identifier: AGPL-3.0
 * Copyright (c) 2026 BoxLite AI
 */

import { execFileSync } from 'node:child_process'
import { EventEmitter, once } from 'node:events'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import http, { type Server } from 'node:http'
import https from 'node:https'
import type { AddressInfo, Socket } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { rootCertificates } from 'node:tls'
import { WebSocket, WebSocketServer } from 'ws'
import { BoxliteProxyController } from './boxlite-proxy.controller'
import { BoxliteWsProxyService } from './boxlite-ws-proxy.service'
import { RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS, RunnerProxyAgents } from './runner-proxy-agents'

jest.mock('http-proxy-middleware', () =>
  process.getBuiltinModule('node:module').createRequire(__filename)('http-proxy-middleware'),
)

// Exercise real chain and hostname verification without publishing a reusable key.
function loopbackTls() {
  const cwd = mkdtempSync(join(tmpdir(), 'runner-proxy-'))
  const openssl = (...args: string[]) => execFileSync('openssl', args, { cwd, stdio: 'pipe' })
  try {
    const key = ['-newkey', 'rsa:2048', '-nodes']
    openssl('req', '-x509', ...key, '-days', '1', '-subj', '/CN=Test CA', '-keyout', 'ca.key', '-out', 'ca.crt')
    openssl('req', '-new', ...key, '-subj', '/CN=127.0.0.1', '-keyout', 'leaf.key', '-out', 'leaf.csr')
    writeFileSync(join(cwd, 'leaf.ext'), 'subjectAltName=IP:127.0.0.1,DNS:localhost\\nextendedKeyUsage=serverAuth\\n')
    const cert = openssl(
      'x509', '-req', '-in', 'leaf.csr', '-CA', 'ca.crt', '-CAkey', 'ca.key',
      '-set_serial', '1', '-days', '1', '-extfile', 'leaf.ext',
    )
    return {
      TEST_CA: readFileSync(join(cwd, 'ca.crt'), 'utf8'),
      TEST_KEY: readFileSync(join(cwd, 'leaf.key')),
      TEST_CERT: cert,
    }
  } finally {
    rmSync(cwd, { recursive: true, force: true })
  }
}

const { TEST_CA, TEST_KEY, TEST_CERT } = loopbackTls()

type TestAgentPool = RunnerProxyAgents

describe.each(['http', 'https'] as const)('shared runner proxy agents over %s', (protocol) => {
  let runner: Server
  let otherRunner: Server
  let frontend: Server
  let runnerWs: WebSocketServer
  let otherRunnerWs: WebSocketServer
  let clients: WebSocket[]
  let sockets: Set<Socket>
  let target: string
  let otherTarget: string
  let connections: number
  let otherConnections: number
  let requestPorts: Array<number | undefined>
  let upgradePorts: Array<number | undefined>
  let upgradeSockets: Socket[]
  let upgradeMode: 'accept' | 'reset' | 'hold'
  let holdResponses: boolean
  let heldResponse: http.ServerResponse | undefined
  let responseHeld: Promise<void>
  let announceHeld!: () => void
  let agents: TestAgentPool

  const listen = async (server: Server) => {
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    return `http://127.0.0.1:${(server.address() as AddressInfo).port}`
  }

  const createRunner = async (isOther = false) => {
    const requests: Array<number | undefined> = []
    const upgrades: Array<number | undefined> = []
    const upgradedSockets: Socket[] = []
    const wss = new WebSocketServer({ noServer: true })
    const server = protocol === 'https' ? https.createServer({ key: TEST_KEY, cert: TEST_CERT }) : http.createServer()
    server.on('request', (req, res) => {
      requests.push(req.socket.remotePort)
      if (holdResponses && !heldResponse) {
        heldResponse = res
        announceHeld()
        return
      }
      res.writeHead(200, { 'content-type': 'application/json' }).end('{}')
    })
    server.on('upgrade', (req, socket, head) => {
      upgrades.push(req.socket.remotePort)
      upgradedSockets.push(socket as Socket)
      if (upgradeMode === 'reset') return socket.destroy()
      if (upgradeMode === 'hold') return
      wss.handleUpgrade(req, socket, head, (ws) => {
        ws.on('message', (message) => ws.send(message))
        wss.emit('connection', ws, req)
      })
    })
    server.on('connection', (socket) => {
      const netSocket = socket as Socket
      sockets.add(netSocket)
      if (isOther) otherConnections++
      else connections++
      socket.once('close', () => sockets.delete(netSocket))
    })
    const httpBase = await listen(server)
    return { server, wss, requests, upgrades, upgradedSockets, target: httpBase.replace('http:', `${protocol}:`) }
  }

  beforeEach(async () => {
    sockets = new Set()
    clients = []
    connections = 0
    otherConnections = 0
    upgradeMode = 'accept'
    holdResponses = false
    heldResponse = undefined
    responseHeld = new Promise<void>((resolve) => (announceHeld = resolve))
    agents = new RunnerProxyAgents(protocol === 'https' ? { ca: TEST_CA } : {})
    const first = await createRunner()
    runner = first.server
    runnerWs = first.wss
    target = first.target
    requestPorts = first.requests
    upgradePorts = first.upgrades
    upgradeSockets = first.upgradedSockets
    const second = await createRunner(true)
    otherRunner = second.server
    otherRunnerWs = second.wss
    otherTarget = second.target

    const controller = buildController(agents)
    const wsProxy = buildWsProxy(agents)

    frontend = http.createServer((req, res) => {
      Object.assign(req, {
        user: { userId: 'user-1', role: 'user', email: 'user@example.test', organizationId: 'org-1' },
        get: (name: string) => req.headers[name.toLowerCase()],
      })
      void controller
        .proxyExec({ organizationId: 'org-1', organization: { id: 'org-1' } }, 'public-box', req, res, () => undefined)
        .catch(() => res.writeHead(500).end())
    })
    frontend.on('upgrade', (req, socket, head) => void wsProxy.upgrade(req, socket, head))
    frontend.on('connection', (socket) => {
      sockets.add(socket)
      socket.once('close', () => sockets.delete(socket))
    })
    await listen(frontend)
  })

  afterEach(async () => {
    for (const client of clients) client.terminate()
    for (const wss of [runnerWs, otherRunnerWs]) {
      for (const client of wss.clients) client.terminate()
      wss.close()
    }
    for (const socket of sockets) socket.destroy()
    agents.onModuleDestroy()
    await Promise.all(
      [frontend, runner, otherRunner].map((server) => new Promise<void>((resolve) => server.close(() => resolve()))),
    )
  })

  const buildController = (proxyAgents: RunnerProxyAgents) =>
    new (BoxliteProxyController as any)(
      {
        findStartedExecAdmissionById: async () => null,
        findOneByIdOrName: async () => ({
          id: 'canonical-box',
          organizationId: 'org-1',
          runnerId: 'runner',
          autoResume: false,
          autoStop: 0,
          state: 'started',
          desiredState: 'started',
        }),
        updateLastActivityAt: async () => undefined,
      },
      { findOne: async () => ({ apiUrl: target, apiKey: 'runner-key' }) },
      {},
      {},
      proxyAgents,
      { assertOrganizationIsNotSuspended: () => undefined },
    )

  const buildWsProxy = (proxyAgents: RunnerProxyAgents) => {
    const wsProxy = new (BoxliteWsProxyService as any)(
      {
        findApiKey: async () => ({
          organizationId: 'org-1',
          userId: 'user-1',
          permissions: ['write:boxes'],
          expiresAt: null,
        }),
        findUser: async () => ({ userId: 'user-1', role: 'user', email: 'user@example.test' }),
      },
      { findOne: async () => ({ role: 'owner' }) },
      { findOne: async () => ({ id: 'org-1' }), assertOrganizationIsNotSuspended: () => undefined },
      {
        findOneByIdOrName: async () => ({ id: 'canonical-box', runnerId: 'runner', autoResume: false }),
        updateLastActivityAt: async () => undefined,
      },
      { findOne: async () => ({ apiUrl: target, apiKey: 'runner-key' }) },
      {},
      undefined,
      { consume: async () => null },
      { createLog: async () => ({ id: 'audit' }), updateLog: async () => undefined },
      proxyAgents,
    )
    Object.assign(wsProxy, {
      redis: {
        get: async () => null,
        eval: async () => 1,
      },
    })
    return wsProxy
  }

  const post = async () => {
    const address = frontend.address() as AddressInfo
    const response = await fetch(`http://127.0.0.1:${address.port}/api/v1/boxes/public-box/exec`, { method: 'POST' })
    expect(response.status).toBe(200)
    await response.arrayBuffer()
  }

  const attach = () => {
    const address = frontend.address() as AddressInfo
    const client = new WebSocket(
      `ws://127.0.0.1:${address.port}/api/v1/org-1/boxes/public-box/executions/exec-1/attach`,
      { headers: { authorization: 'Bearer key' } },
    )
    client.on('error', () => undefined)
    clients.push(client)
    return client
  }

  it('reuses the POST connection for WS upgrade without pooling the upgraded socket or crossing origins', async () => {
    await post()
    expect(requestPorts).toHaveLength(1)
    const client = attach()
    await once(client, 'open')

    if (protocol === 'http') {
      expect(upgradePorts).toEqual([requestPorts[0]])
      expect(connections).toBe(1)
    } else {
      // The REST leg does not verify the runner certificate while this upgrade
      // does, and Node keeps TLS sockets with different verification policies
      // apart, so over HTTPS the upgrade opens its own connection.
      expect(upgradePorts).toHaveLength(1)
      expect(upgradePorts[0]).not.toBe(requestPorts[0])
      expect(connections).toBe(2)
    }
    const agent = agents.forTarget(target)
    const free = Object.values(agent.freeSockets).flat()
    expect(free).not.toContain(upgradeSockets[0])
    // Over HTTPS the REST socket stays pooled; over HTTP the one socket was upgraded.
    expect(free).toHaveLength(protocol === 'https' ? 1 : 0)

    const echo = once(client, 'message')
    client.send('active')
    expect((await echo)[0].toString()).toBe('active')

    // Posting to another Runner origin must not touch this Runner's sockets.
    target = otherTarget
    const connectionsHere = connections
    await post()
    expect(otherConnections).toBe(1)
    expect(connections).toBe(connectionsHere)
  })

  it('releases a failed handshake without leaving an active or free upstream socket', async () => {
    await post()
    upgradeMode = 'reset'
    const client = attach()
    await new Promise<void>((resolve) => client.once('close', () => resolve()))

    const agent = agents.forTarget(target)
    expect(Object.values(agent.sockets).flat()).toHaveLength(0)
    // Over HTTPS the REST socket remains pooled; the failed upgrade left nothing behind.
    expect(Object.values(agent.freeSockets).flat()).toHaveLength(protocol === 'https' ? 1 : 0)
  })

  it('does not return a server-closed WebSocket to the free pool', async () => {
    await post()
    const client = attach()
    await once(client, 'open')
    const closed = once(client, 'close')
    for (const upstream of runnerWs.clients) upstream.terminate()
    await closed

    const agent = agents.forTarget(target)
    expect(Object.values(agent.sockets).flat()).toHaveLength(0)
    expect(Object.values(agent.freeSockets).flat()).toHaveLength(protocol === 'https' ? 1 : 0)
  })

  it('applies the total socket bound across different Runner origins', async () => {
    const agent = agents.forTarget(target)
    agent.maxTotalSockets = 1
    holdResponses = true
    const first = post()
    await responseHeld
    expect(heldResponse).toBeDefined()

    target = otherTarget
    let secondFinished = false
    const second = post().then(() => {
      secondFinished = true
    })
    for (let attempt = 0; attempt < 5; attempt++) await new Promise(setImmediate)
    expect(secondFinished).toBe(false)
    expect(otherConnections).toBe(0)

    holdResponses = false
    if (!heldResponse) throw new Error('expected the first response to be held')
    heldResponse.writeHead(200, { 'content-type': 'application/json' }).end('{}')
    await first
    await second
    expect(otherConnections).toBe(1)
  }, 15_000)
  if (protocol === 'https') {
    it('refuses the upgrade when the runner certificate is not trusted', async () => {
      // The same runner, but an agent that trusts only the platform store: the
      // leaf is signed by the test CA, which this agent was not given.
      const untrusted = new RunnerProxyAgents()
      const wsProxy = buildWsProxy(untrusted)
      const gateway = http.createServer()
      gateway.on('upgrade', (req, socket, head) => void wsProxy.upgrade(req, socket, head))
      gateway.on('connection', (socket) => {
        sockets.add(socket)
        socket.once('close', () => sockets.delete(socket))
      })
      await listen(gateway)
      try {
        const address = gateway.address() as AddressInfo
        const client = new WebSocket(
          `ws://127.0.0.1:${address.port}/api/v1/org-1/boxes/public-box/executions/exec-1/attach`,
          { headers: { authorization: 'Bearer key' }, handshakeTimeout: 3_000 },
        )
        clients.push(client)
        const outcome = await new Promise<string>((resolve) => {
          client.on('open', () => resolve('open'))
          client.on('error', () => resolve('error'))
          client.on('close', () => resolve('close'))
          client.on('unexpected-response', () => resolve('rejected'))
        })
        expect(outcome).not.toBe('open')
        // The TLS handshake fails before any upgrade request reaches the runner.
        expect(upgradePorts).toHaveLength(0)
      } finally {
        untrusted.onModuleDestroy()
        gateway.closeAllConnections()
        await new Promise<void>((resolve) => gateway.close(() => resolve()))
      }
    })
  }
})

describe('RunnerProxyAgents trust store', () => {
  it('adds the runner CA to the bundled roots instead of replacing them', () => {
    const plain = new RunnerProxyAgents()
    expect(plain.https.options.ca).toBeUndefined()
    const withCa = new RunnerProxyAgents({ ca: TEST_CA })
    expect(withCa.https.options.ca).toEqual([...rootCertificates, TEST_CA])
    withCa.onModuleDestroy()
    plain.onModuleDestroy()
  })
})

describe('RunnerProxyAgents idle socket lifecycle', () => {
  beforeEach(() => jest.useFakeTimers())
  afterEach(() => jest.useRealTimers())

  function idleSocket() {
    return Object.assign(new EventEmitter(), {
      writable: true,
      _httpMessage: { shouldKeepAlive: true },
      setKeepAlive: jest.fn(),
      setTimeout: jest.fn(),
      unref: jest.fn(),
      ref: jest.fn(),
      destroy: jest.fn(function (this: EventEmitter) {
        this.emit('close')
      }),
    }) as unknown as Socket
  }

  function setFreeSockets(agent: http.Agent, sockets: Socket[]) {
    ;(agent.freeSockets as Record<string, Socket[]>)[agent.getName({})] = sockets
  }

  function emitFree(agent: http.Agent, socket: Socket) {
    Object.assign(socket, { writable: true, _httpMessage: { shouldKeepAlive: true } })
    agent.emit('free', socket, {})
  }

  it('bounds per-origin and per-protocol capacity and expires only sockets still free', () => {
    const agents = new RunnerProxyAgents()
    expect((agents.http as any).options).toMatchObject({ keepAlive: true })
    expect((agents.https as any).options).toMatchObject({ keepAlive: true })
    expect(agents.http.maxSockets).toBe(64)
    expect(agents.https.maxSockets).toBe(64)
    expect(agents.http.maxFreeSockets).toBe(16)
    expect(agents.https.maxFreeSockets).toBe(16)
    expect(agents.http.maxTotalSockets).toBe(512)
    expect(agents.https.maxTotalSockets).toBe(512)
    expect(agents.transferHttp.maxSockets).toBe(64)
    expect(agents.transferHttps.maxSockets).toBe(64)
    expect(agents.transferHttp.maxFreeSockets).toBe(16)
    expect(agents.transferHttp.maxTotalSockets).toBe(512)

    const socket = idleSocket()
    setFreeSockets(agents.http, [socket])
    emitFree(agents.http, socket)
    jest.advanceTimersByTime(RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS - 1)
    expect(socket.destroy).not.toHaveBeenCalled()
    // Node reuses a free socket without emitting anything: it simply leaves the pool.
    setFreeSockets(agents.http, [])
    jest.advanceTimersByTime(RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS * 2)
    expect(socket.destroy).not.toHaveBeenCalled()

    setFreeSockets(agents.http, [socket])
    emitFree(agents.http, socket)
    jest.advanceTimersByTime(RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS)
    expect(socket.destroy).toHaveBeenCalledTimes(1)
    setFreeSockets(agents.http, [])
    agents.onModuleDestroy()
  })

  it('keeps file transfers on their own pool, with the runner CA trusted for HTTPS', () => {
    const agents = new RunnerProxyAgents({ ca: 'runner-ca' })
    expect(agents.forTransfer('http://runner.local')).toBe(agents.transferHttp)
    expect(agents.forTransfer('https://runner.local')).toBe(agents.transferHttps)
    expect(agents.forTarget('http://runner.local')).toBe(agents.http)
    expect(agents.forTarget('https://runner.local')).toBe(agents.https)
    expect((agents.transferHttps as any).options.ca).toEqual([...rootCertificates, 'runner-ca'])

    const pooled = idleSocket()
    setFreeSockets(agents.transferHttp, [pooled])
    agents.onModuleDestroy()
    expect(pooled.destroy).toHaveBeenCalledTimes(1)
  })

  it('schedules no idle timer for a socket Node evicted at the free cap', () => {
    const agents = new RunnerProxyAgents()
    const socket = idleSocket()
    // Over maxFreeSockets the agent destroys the socket instead of parking it.
    Object.assign(socket, { destroyed: true })
    emitFree(agents.http, socket)
    setFreeSockets(agents.http, [])
    jest.advanceTimersByTime(RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS * 2)
    expect(socket.destroy).not.toHaveBeenCalled()
    agents.onModuleDestroy()
  })

  it('keeps a reused socket alive across the idle deadline and reaps it once freed again', () => {
    const agents = new RunnerProxyAgents()
    const socket = idleSocket()
    setFreeSockets(agents.http, [socket])
    emitFree(agents.http, socket)
    jest.advanceTimersByTime(RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS - 1_000)
    // Handed to a long request: out of the pool, no event, timer still pending.
    setFreeSockets(agents.http, [])
    jest.advanceTimersByTime(RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS * 2)
    expect(socket.destroy).not.toHaveBeenCalled()

    // The request ends and the socket is parked again: a fresh deadline starts.
    setFreeSockets(agents.http, [socket])
    emitFree(agents.http, socket)
    jest.advanceTimersByTime(RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS - 1)
    expect(socket.destroy).not.toHaveBeenCalled()
    jest.advanceTimersByTime(1)
    expect(socket.destroy).toHaveBeenCalledTimes(1)
    agents.onModuleDestroy()
  })

  it('tears down pooled sockets on module shutdown and leaves in-flight ones alone', () => {
    const agents = new RunnerProxyAgents()
    const pooled = idleSocket()
    setFreeSockets(agents.https, [pooled])
    emitFree(agents.https, pooled)
    // A socket handed to a request is no longer in the pool and must finish its response.
    const inFlight = idleSocket()
    setFreeSockets(agents.https, [pooled, inFlight])
    emitFree(agents.https, inFlight)
    setFreeSockets(agents.https, [pooled])
    agents.onModuleDestroy()
    expect(pooled.destroy).toHaveBeenCalledTimes(1)
    expect(inFlight.destroy).not.toHaveBeenCalled()
    jest.advanceTimersByTime(RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS * 2)
    expect(pooled.destroy).toHaveBeenCalledTimes(1)
    expect(inFlight.destroy).not.toHaveBeenCalled()
  })
})
