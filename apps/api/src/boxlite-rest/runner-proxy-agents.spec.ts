/*
 * SPDX-License-Identifier: AGPL-3.0
 * Copyright (c) 2026 BoxLite AI
 */

import { EventEmitter, once } from 'node:events'
import http, { type Server } from 'node:http'
import https from 'node:https'
import type { AddressInfo, Socket } from 'node:net'
<<<<<<< HEAD
import { rootCertificates } from 'node:tls'
import { WebSocket, WebSocketServer } from 'ws'
import { BoxliteProxyController } from './boxlite-proxy.controller'
import { BoxliteWsProxyService } from './boxlite-ws-proxy.service'
import { RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS, RunnerProxyAgents } from './runner-proxy-agents'
=======
import { WebSocket, WebSocketServer } from 'ws'
import { BoxliteProxyController } from './boxlite-proxy.controller'
import { BoxliteWsProxyService } from './boxlite-ws-proxy.service'
import {
  RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS,
  RunnerProxyAgents,
} from './runner-proxy-agents'
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)

jest.mock('http-proxy-middleware', () =>
  process.getBuiltinModule('node:module').createRequire(__filename)('http-proxy-middleware'),
)

<<<<<<< HEAD
// A throwaway CA and a leaf it signed for 127.0.0.1, so the HTTPS cases prove
// verification against a trusted CA instead of disabling it.
const TEST_CA = `-----BEGIN CERTIFICATE-----
MIIC6DCCAdCgAwIBAgIJAMhaYYpko+cRMA0GCSqGSIb3DQEBCwUAMCExHzAdBgNV
BAMMFkJveExpdGUgUnVubmVyIFRlc3QgQ0EwHhcNMjYxMjA0MDExNTUyWhcNMzYx
MjAxMDExNTUyWjAhMR8wHQYDVQQDDBZCb3hMaXRlIFJ1bm5lciBUZXN0IENBMIIB
IjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAp/7rsK8hNSylWbZZoVt5FQtg
dDlh1NB/R6bJ0nl8KuolOr7L+epk83eT/2RPQPvUEFtPkzNCsO7kfm59ZaHI/GIO
Z3yXcQbdah2jXduXHTfpPBq/ahavguEEu8dApzpNc9rhIb1R5cLaSBsW/n0K3DqN
XRCN+t9GGf6DGrChoQ74dIhkWwtxW89W5j5SmbWWYwh3sE50erLYkUxZubXg5pdf
RPcEXhBYXhtGbp01lG1hO5vD5pgDGabP6JxH5zqsIvDac1Il4AtK/odzp9jJbiIw
bL+tPhl1aMyZpy7olDovYGYwjPY7tD0MSL7u8EhyInQWpMab1epslXHmtIQ4kwID
AQABoyMwITAPBgNVHRMBAf8EBTADAQH/MA4GA1UdDwEB/wQEAwIBBjANBgkqhkiG
9w0BAQsFAAOCAQEAkcyJEyiS39yB9L47TB+eYtHp3BOfbSqGE8dX216hfQceTxF1
ea1O+akCVjgwIUUWoIin/jiMBFqvzO1nAKJbcRp2wyd5Iix2XUMjTXDwCxg1LZmS
b8AzGIm6wPFQz+fgmU78ew/iKjCnHck93ugJ0jRmzwRQpe+eBIxTEx7ljQQwVigJ
SjXd37rb9Wb0pDTE9J+YEiUmvGmx3s0ur4+LnIgkuWvIJrjR82UrDClhcdJ2QdA/
IfoDBFuC5nTWhy9dgjVBVy7T0ysOf2fgpIiL/qrufvbprNUJfBWRnbtr1E7HMUL5
kqQVN4T9B0kXew/Z3tEME0JXOm8+oxum6wkSQw==
-----END CERTIFICATE-----`

const TEST_KEY = `-----BEGIN PRIVATE KEY-----
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDTLKcGqleiOyFW
kzwB0v+yWBkHdbQ9HQOsrSQQGtItR6Gc3Kgx+ussEDCpDaJUiLoSSVKoOp1Hmq1P
x0GSHUldEIOyA97wT6kcf6QbT6LMJ+YvJJCbtL7GfMOnalwr83v0vyXOW8/JfiU3
PkhLe9JVauR78kdluq4t2bZL3qRfqAAT7ZZl8bdqdcVQWj6S1D+/n8I1clm/ZzOB
E+v5ATaNR+NygeMX+YyqRVTW8XyPttPylyHUUWVV8r+6XVekPkS5EmjRsiutXHbh
TjKNl0V3t3rRLVLawlAFwQTH0IzN69nxXR9xxkdtbwHv3iHdG4SJErK17dh5LGsy
YwgdpL4FAgMBAAECggEBALfZmzz5VrxeIINAQjEQYx8BBiFxf07pkMZoIwqGX0+e
mnx3u1NwMgi1u7eisB5Kvzyma3kdNssdRiA7yMGOD84fT5jPN+weXov6MIS6i3CU
mBmZCvEUpjcmbiy2M7LsE5IcTKzhUAELexkid0yIa7GEE5I5d6GAqp4uekCJgK/p
fTqI57g/yirXzLAfdsmNbwiUE4B9L3yGpPJv/RsL8+8IBy9ELtKsl2ZGLeJuhnd9
EWJp246+vCgwJCXQQfBWapxrDzgWTTqYPTk6nCox0TnAoNDImxZwdZrBs6J4dDbJ
Uknvl9igRULeWNLsJcGVFKziRnEDVFSstzPMBIZiVKECgYEA9uEQMpOHEeHzRat9
qsqGVpvqATl8q2rGEe5HrWQMRkctOd7G7fVGV0q/FORIK4CPT8zy/WZGnYX+VteP
/jyJ0cTeVdU0a6yPaBnltGRBv94EUDuz4zzxPC6+7PK847Bz7/PjoNrwLwQODtFv
hdgdNJ3iTGUtPxFY/gZvG9An5G0CgYEA2vnmiYlrZN85o/k2MP0ifWiFy3Hb9EDV
VQ70iZYospzVQYvRix1PQcwrEvKXne0Nf4csQbdyyJtYqhiwyapJWcsDGl7tkAt5
DaRF873r64g4Xb1nix/d77GXhIy+4pI86bzbaN0JDBu97OGPgfdZltvV7XRtbU4s
yz4udKTb0PkCgYBRq0JgeM1F7Sk88u4vga/PFuTiYtILItdDN0Ae6+njlcgwTLIi
JfGPDvsHPj1hprXCAFqh2SOjGKB6ufS4de5hpm6mllExDXSjS23hrwjRH/DtWdK4
aYCkGBKw79vstoKj7lpu6/5ojz7XSBFMhaGjtlcWTqIZKvP1lMtMuB96QQKBgQCP
BcwapwPbBaXLQLmxc5R0XrGMuNhWB4aPIM59kvMP/jmXry/08fbTXfwASyzWPH+l
fO9eGOjCuBxINQo7HZr9KAjlz3zQqX2ueE4sLi8KTpWqPEyF5RF7Pf5d1+PRbnyU
mgKg0kXXf8MkFgs6cwkz7HAkwPe7/eRp9zo2e3sLWQKBgCwWSnxUik1HdPdQv+2M
0iMtFDqWpKiWJ88AF6f7N5oQuIsw+dAogr0tvshG9WW1aagMnOiHH8Bze8ImfU6F
Xr6fMgGklOEhz1j8rLkb28s5Bx9rYAvx47bJEGQwAU0EaclKtzEOdALbPoBZzrZo
rjbFtZwd1Z1w4i8Rog6WueBN
-----END PRIVATE KEY-----`

const TEST_CERT = `-----BEGIN CERTIFICATE-----
MIIDBjCCAe6gAwIBAgIJAOc0iCk3DGNZMA0GCSqGSIb3DQEBCwUAMCExHzAdBgNV
BAMMFkJveExpdGUgUnVubmVyIFRlc3QgQ0EwHhcNMjYxMjA0MDExNTUyWhcNMzYx
MjAxMDExNTUyWjAUMRIwEAYDVQQDDAkxMjcuMC4wLjEwggEiMA0GCSqGSIb3DQEB
AQUAA4IBDwAwggEKAoIBAQDTLKcGqleiOyFWkzwB0v+yWBkHdbQ9HQOsrSQQGtIt
R6Gc3Kgx+ussEDCpDaJUiLoSSVKoOp1Hmq1Px0GSHUldEIOyA97wT6kcf6QbT6LM
J+YvJJCbtL7GfMOnalwr83v0vyXOW8/JfiU3PkhLe9JVauR78kdluq4t2bZL3qRf
qAAT7ZZl8bdqdcVQWj6S1D+/n8I1clm/ZzOBE+v5ATaNR+NygeMX+YyqRVTW8XyP
ttPylyHUUWVV8r+6XVekPkS5EmjRsiutXHbhTjKNl0V3t3rRLVLawlAFwQTH0IzN
69nxXR9xxkdtbwHv3iHdG4SJErK17dh5LGsyYwgdpL4FAgMBAAGjTjBMMBoGA1Ud
EQQTMBGHBH8AAAGCCWxvY2FsaG9zdDAJBgNVHRMEAjAAMA4GA1UdDwEB/wQEAwIF
oDATBgNVHSUEDDAKBggrBgEFBQcDATANBgkqhkiG9w0BAQsFAAOCAQEAmLfFOWEP
qYhQia1h7GF5a+sln/o3NVhxzzsm8IyHhpSFRKjhvUWehBZ+5JtKQQtoyeSTA4of
YPPjyhLkPr3XZ2/XvgDwHXQyL5Qyu2YgaO3lkqRf8Xe+mj6FJ09IAHT3zQh9CCfw
/F/CZ9g/xsGv6VnpH0Ogu5TzTCS7KbbmEa36bltw74flHb/UKPV5QiG+LblwBmHs
0AVOcD/pXifqkT6hczKdLPZGxDH52Ed+H9J0BwCCoWPArLXCKueRSiNem0EjoOCg
p09ilefP67v8ZpoagBN7MAyXjFBl0ldqMZ6vdVbvTpGpWWn54e7at9aAA8rWHNh/
t5Lifn0mzCOM8g==
=======
const TEST_KEY = `-----BEGIN PRIVATE KEY-----
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDdB67hZztxH073
cq4p4CzJoRre5IFEv4y/7NRAqVW7akwBVqwBwfNeX1Ji0q8tYhXT1u/jNMBcZdRY
5zwDET326ZxYztYmhOY5rS+2JUQbEsPrnxGLOzm2N9l6xMqCXIeUtxsByzWyszVF
r35y6tps43oJL1aw5A2TOLbMlGB2SPpYzvdZcr0mt5xegRHEYkT9IJqzhO4IOM9Y
wMY8sO2kVEXVhxjWS9/j1VVNuykCzWD1AhGeo1+Cos1az6hNfK00NB32Ho9BzHdG
r2XPV0a0uyj4cgGUamzDmX30l6nSPybZSEQzloV4ZhSPvcA8G8ngODu3Z/q4FTqd
xEuPVzyjAgMBAAECggEBAIBIlkqClPBqAHYD3Gu3jacU1zionRJern0yIlrJLVYS
MrzQJhL7E5ohbvqmVz/a3tpNtHtFQaQfAej7hEwvdKxbGAA/Q/GlTs4I41kvNeEU
uhuF/jO2Ex/cOGBV2UdiFtrMj2MyIx9tfazNV3GxN0bdnBW6oPEX230n/IiuUXI0
gsB0WsoQJzALy8OhW8rcrWqxCakC6xnv9vFViL5T2xfx0FJztx5sLE7A0ahJNUNH
EKu/7HlH4pwEBK7kFSf14Ri4tVtJydk4dT/suXE867Rk/ErCkG/kldOek7NQesfy
PZdYbrZBvSb7nlUrbOktvYSPzsyA58b4cIQIZVLVIckCgYEA9ThdBL0dfugMY+qS
NpmNn9BF4FEVvesi1BdwiUqv0CS8xmx3LanFSOJv1ywJ0dU6ZbArShkYHqYc8W8m
g04RD/L5g1UmXAE1yU6hxg0H5pyfNiN2wmHwSUOlRDeJdppyRiXpGLe42nScPJQ/
qNGLiGh1GUZEpNSsd/TVpQwwHy8CgYEA5r8XPDePjXxivJDI8sMgj52Y3qyEd+Zc
h3cZQ7lB25cMJul7ifJ+xx7r36VkVeqLhJoIoQ6CeJh5toHqfsy4ioU2f34GX47H
bjy+IwpQomKppLjQ7qVgXsrTZJ4uszLCWRMd30kd0YHXcYdUUqASVz64ieQgg3yi
4UCqzMyk/M0CgYEA4wRLGRf7NoGc9uMyeVmuw0UNa52lgy0sES2iAXgjS463NPs1
WhDRk6gN4iXi8V91sK5nZTHWIommQd2kyep74UgPtoYd/Q8hvDwPiEqIBfb5biVm
zI3e5fS6C21e1W4mXMq8ASYU/Cj4exzD0oYrpx0NS1jCM9av1F3Va/bclgECgYAq
bgsEvKa9+phhWjJJSY4sOmuIzqpRLd/n3QOdS2yLx3upkBdyZ0/ep5Xx+wS3M7jR
+k0J6JQfPtJqt/r5tAVfG13JFdBwM94CLFM+OEBZi9DsBDwPFgPhimRSxS+LLhNE
s9ozW8uK4dhO/PaJdvvIZTUjzfoYk4uT5gNCQ4M3JQKBgBJS+hGbhgWzSrHDhuC6
pkyi6ao7bxpv1T2rg4ehxsgAPzGc7n1Mn1yr5uF0U3/DYi3uJvVrIAvvUwXPsN7R
1XqUo9pMFAH1PZsMDg8r00ScXCA2MIF/IylJ2299DmDD98E8Mz0uGK3d2hGWOvTs
7jx/4gVnT4wfnjhWZ4obRlcE
-----END PRIVATE KEY-----`
const TEST_CERT = `-----BEGIN CERTIFICATE-----
MIICpDCCAYwCCQC8FarCXpuKsTANBgkqhkiG9w0BAQsFADAUMRIwEAYDVQQDDAls
b2NhbGhvc3QwHhcNMjYxMTI4MDYzMjEwWhcNMzYxMTI1MDYzMjEwWjAUMRIwEAYD
VQQDDAlsb2NhbGhvc3QwggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQDd
B67hZztxH073cq4p4CzJoRre5IFEv4y/7NRAqVW7akwBVqwBwfNeX1Ji0q8tYhXT
1u/jNMBcZdRY5zwDET326ZxYztYmhOY5rS+2JUQbEsPrnxGLOzm2N9l6xMqCXIeU
txsByzWyszVFr35y6tps43oJL1aw5A2TOLbMlGB2SPpYzvdZcr0mt5xegRHEYkT9
IJqzhO4IOM9YwMY8sO2kVEXVhxjWS9/j1VVNuykCzWD1AhGeo1+Cos1az6hNfK00
NB32Ho9BzHdGr2XPV0a0uyj4cgGUamzDmX30l6nSPybZSEQzloV4ZhSPvcA8G8ng
ODu3Z/q4FTqdxEuPVzyjAgMBAAEwDQYJKoZIhvcNAQELBQADggEBADpda9bq2cKQ
w4N8jSjGCeA0IkvS3bpWg5qq6BPq0GgvvP+wldJDqCgrzpnYoRLuK7hZRRIt/1h+
yWcmlH5JDOi+y5qpBt4Ic6AdB+4mFdixW2PA+rfEIu44/EO30fSutXnW3jmQZ5+3
CQuiwj4mO9eYIWiKaLWvXZp0h+clKTSHv1iArkL/AgMiyUNOIrlhi4Mo56TnKuUt
DwNH2aiDzzW2i30V1gGJ+Yk1Z58wcCKsu2KDqL1eIPpT5+m46ISKiuyF6hiMw6tB
cOcxvxEvVt7lcTiKyQSTukXROXW9GE4LOtPjPklrt08fJv7CGSY589d/kKjGpjqQ
xtq03/o8mo8=
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
-----END CERTIFICATE-----`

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
<<<<<<< HEAD
  let responseHeld: Promise<void>
  let announceHeld!: () => void
=======
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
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
<<<<<<< HEAD
        announceHeld()
=======
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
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
<<<<<<< HEAD
    responseHeld = new Promise<void>((resolve) => (announceHeld = resolve))
    agents = new RunnerProxyAgents(protocol === 'https' ? { ca: TEST_CA } : {})
=======
    agents = new RunnerProxyAgents()
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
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

<<<<<<< HEAD
    const controller = buildController(agents)
    const wsProxy = buildWsProxy(agents)
=======
    const controller = new (BoxliteProxyController as any)(
      {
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
      { findProxyTarget: async () => ({ apiUrl: target, apiKey: 'runner-key' }) },
      {},
      {},
      agents,
    )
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
      { findOne: async () => ({ id: 'org-1' }) },
      {
        findOneByIdOrName: async () => ({ id: 'canonical-box', runnerId: 'runner', autoResume: false }),
        updateLastActivityAt: async () => undefined,
      },
      { findProxyTarget: async () => ({ apiUrl: target, apiKey: 'runner-key' }) },
      {},
      undefined,
      { consume: async () => null },
      { createLog: async () => ({ id: 'audit' }), updateLog: async () => undefined },
      agents,
    )
    Object.assign(wsProxy, {
      redis: {
        get: async () => null,
        eval: async () => 1,
      },
    })
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)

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
<<<<<<< HEAD
      [frontend, runner, otherRunner].map((server) => new Promise<void>((resolve) => server.close(() => resolve()))),
    )
  })

  const buildController = (proxyAgents: RunnerProxyAgents) =>
    new (BoxliteProxyController as any)(
      {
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
      { findOne: async () => ({ id: 'org-1' }) },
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

=======
      [frontend, runner, otherRunner].map(
        (server) => new Promise<void>((resolve) => server.close(() => resolve())),
      ),
    )
  })

>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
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

<<<<<<< HEAD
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
=======
    expect(upgradePorts).toEqual([requestPorts[0]])
    expect(connections).toBe(1)
    const agent = agents.forTarget(target)
    const free = Object.values(agent.freeSockets).flat()
    expect(free).not.toContain(upgradeSockets[0])
    expect(free).toHaveLength(0)
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)

    const echo = once(client, 'message')
    client.send('active')
    expect((await echo)[0].toString()).toBe('active')

<<<<<<< HEAD
    // Posting to another Runner origin must not touch this Runner's sockets.
    target = otherTarget
    const connectionsHere = connections
    await post()
    expect(otherConnections).toBe(1)
    expect(connections).toBe(connectionsHere)
=======
    target = otherTarget
    await post()
    expect(otherConnections).toBe(1)
    expect(connections).toBe(1)
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
  })

  it('releases a failed handshake without leaving an active or free upstream socket', async () => {
    await post()
    upgradeMode = 'reset'
    const client = attach()
    await new Promise<void>((resolve) => client.once('close', () => resolve()))

    const agent = agents.forTarget(target)
    expect(Object.values(agent.sockets).flat()).toHaveLength(0)
<<<<<<< HEAD
    // Over HTTPS the REST socket remains pooled; the failed upgrade left nothing behind.
    expect(Object.values(agent.freeSockets).flat()).toHaveLength(protocol === 'https' ? 1 : 0)
=======
    expect(Object.values(agent.freeSockets).flat()).toHaveLength(0)
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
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
<<<<<<< HEAD
    expect(Object.values(agent.freeSockets).flat()).toHaveLength(protocol === 'https' ? 1 : 0)
=======
    expect(Object.values(agent.freeSockets).flat()).toHaveLength(0)
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
  })

  it('applies the total socket bound across different Runner origins', async () => {
    const agent = agents.forTarget(target)
    agent.maxTotalSockets = 1
    holdResponses = true
    const first = post()
<<<<<<< HEAD
    await responseHeld
=======
    for (let attempt = 0; !heldResponse && attempt < 50; attempt++) await new Promise(setImmediate)
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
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
<<<<<<< HEAD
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
=======
    heldResponse!.writeHead(200, { 'content-type': 'application/json' }).end('{}')
    await first
    await second
    expect(otherConnections).toBe(1)
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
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
<<<<<<< HEAD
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
=======

    const socket = idleSocket()
    emitFree(agents.http, socket)
    jest.advanceTimersByTime(RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS - 1)
    expect(socket.destroy).not.toHaveBeenCalled()
    setFreeSockets(agents.http, [])
    agents.http.emit('reuse', socket, {})
    jest.advanceTimersByTime(RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS * 2)
    expect(socket.destroy).not.toHaveBeenCalled()

>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
    emitFree(agents.http, socket)
    jest.advanceTimersByTime(RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS)
    expect(socket.destroy).toHaveBeenCalledTimes(1)
    setFreeSockets(agents.http, [])
    agents.onModuleDestroy()
  })

<<<<<<< HEAD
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
=======
  it('clears pending idle collection on module shutdown', () => {
    const agents = new RunnerProxyAgents()
    const socket = idleSocket()
    emitFree(agents.https, socket)
    agents.onModuleDestroy()
    expect(socket.destroy).toHaveBeenCalledTimes(1)
    jest.advanceTimersByTime(RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS * 2)
    expect(socket.destroy).toHaveBeenCalledTimes(1)
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
  })
})
