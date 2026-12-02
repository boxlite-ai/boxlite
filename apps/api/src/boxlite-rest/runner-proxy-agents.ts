/*
 * SPDX-License-Identifier: AGPL-3.0
 * Copyright (c) 2026 BoxLite AI
 */

<<<<<<< HEAD
import { Inject, Injectable, OnModuleDestroy, Optional } from '@nestjs/common'
import http from 'node:http'
import https from 'node:https'
import type { Socket } from 'node:net'
import { rootCertificates } from 'node:tls'
=======
import { Injectable, OnModuleDestroy } from '@nestjs/common'
import http from 'node:http'
import https from 'node:https'
import type { Socket } from 'node:net'
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)

export const RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS = 45_000
const MAX_SOCKETS_PER_ORIGIN = 64
const MAX_FREE_SOCKETS_PER_ORIGIN = 32
const MAX_TOTAL_SOCKETS_PER_PROTOCOL = 512

<<<<<<< HEAD
/**
 * Optional provider carrying the runner TLS options. A module that trusts a
 * private runner CA registers `{ provide: RUNNER_PROXY_TLS, useValue: { ca } }`.
 */
export const RUNNER_PROXY_TLS = Symbol('RUNNER_PROXY_TLS')
export type RunnerProxyTlsOptions = { ca?: string | Buffer | Array<string | Buffer> }

=======
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
@Injectable()
export class RunnerProxyAgents implements OnModuleDestroy {
  readonly http: http.Agent
  readonly https: https.Agent
<<<<<<< HEAD
  // A file transfer holds its socket for the whole upload or download and runs
  // without an upstream timeout, so transfers get their own pool with the same
  // bounds: a runner serving many large transfers must not queue exec and
  // termination requests behind them, because a request's proxy timeout only
  // starts once Node assigns it a socket.
  readonly transferHttp: http.Agent
  readonly transferHttps: https.Agent
  private readonly idleSockets = new Map<Socket, NodeJS.Timeout>()
  private readonly trackedSockets = new WeakSet<Socket>()

  /**
   * `ca` trusts a runner certificate authority alongside Node's bundled root
   * certificates. Runner TLS is always verified; an HTTPS runner must present a
   * certificate the API process trusts: a bundled root, `NODE_EXTRA_CA_CERTS`, or
   * this option. Node drops both of the first two once `ca` is set, so the bundled
   * roots are merged in here and any `NODE_EXTRA_CA_CERTS` file must be passed too.
   */
  constructor(@Optional() @Inject(RUNNER_PROXY_TLS) tls: RunnerProxyTlsOptions = {}) {
=======
  private readonly idleSockets = new Map<Socket, NodeJS.Timeout>()
  private readonly trackedSockets = new WeakSet<Socket>()

  constructor() {
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
    const options = {
      keepAlive: true,
      maxSockets: MAX_SOCKETS_PER_ORIGIN,
      maxFreeSockets: MAX_FREE_SOCKETS_PER_ORIGIN,
      maxTotalSockets: MAX_TOTAL_SOCKETS_PER_PROTOCOL,
    }
<<<<<<< HEAD
    const runnerCa = tls.ca ? (Array.isArray(tls.ca) ? tls.ca : [tls.ca]) : []
    const tlsOptions = runnerCa.length > 0 ? { ca: [...rootCertificates, ...runnerCa] } : {}
    this.http = this.manageIdleSockets(new http.Agent(options))
    this.https = this.manageIdleSockets(new https.Agent({ ...options, ...tlsOptions }))
    this.transferHttp = this.manageIdleSockets(new http.Agent(options))
    this.transferHttps = this.manageIdleSockets(new https.Agent({ ...options, ...tlsOptions }))
=======
    this.http = this.manageIdleSockets(new http.Agent(options))
    this.https = this.manageIdleSockets(new https.Agent(options))
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
  }

  forTarget(target: string): http.Agent | https.Agent {
    return target.toLowerCase().startsWith('https:') ? this.https : this.http
  }

<<<<<<< HEAD
  forTransfer(target: string): http.Agent | https.Agent {
    return target.toLowerCase().startsWith('https:') ? this.transferHttps : this.transferHttp
  }

  private manageIdleSockets<T extends http.Agent>(agent: T): T {
    agent.on('free', (socket: Socket) => {
      // Node's own free handler has already run: a socket it evicted at the free
      // cap is destroyed and never parked, so it needs no idle timer.
      if (socket.destroyed || !this.isPooled(agent, socket)) return
=======
  private manageIdleSockets<T extends http.Agent>(agent: T): T {
    agent.on('free', (socket: Socket) => {
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
      this.clearIdleTimer(socket)
      const timer = setTimeout(() => {
        if (this.idleSockets.get(socket) !== timer) return
        this.idleSockets.delete(socket)
<<<<<<< HEAD
        // Node hands a free socket to the next request or an upgrade without
        // emitting any event, so only a socket still parked in the pool is idle.
        if (this.isPooled(agent, socket)) socket.destroy()
=======
        socket.destroy()
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
      }, RUNNER_PROXY_IDLE_SOCKET_TIMEOUT_MS)
      timer.unref()
      this.idleSockets.set(socket, timer)
      if (!this.trackedSockets.has(socket)) {
        this.trackedSockets.add(socket)
        socket.once('close', () => this.clearIdleTimer(socket))
      }
    })
<<<<<<< HEAD
    return agent
  }

  private isPooled(agent: http.Agent, socket: Socket): boolean {
    return Object.values(agent.freeSockets).some((sockets) => sockets.includes(socket))
  }

=======
    agent.on('reuse', (socket: Socket) => this.clearIdleTimer(socket))
    return agent
  }

>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
  private clearIdleTimer(socket: Socket): void {
    const timer = this.idleSockets.get(socket)
    if (timer) clearTimeout(timer)
    this.idleSockets.delete(socket)
  }

  onModuleDestroy(): void {
    for (const timer of this.idleSockets.values()) clearTimeout(timer)
    this.idleSockets.clear()
<<<<<<< HEAD
    // Requests in flight keep their sockets until they finish; only pooled ones
    // are torn down here, so shutdown does not cut a live proxy response.
    for (const agent of [this.http, this.https, this.transferHttp, this.transferHttps]) {
      for (const sockets of Object.values(agent.freeSockets)) {
        for (const socket of sockets ?? []) socket.destroy()
      }
    }
=======
    this.http.destroy()
    this.https.destroy()
>>>>>>> 331a9f4c3 (perf(api): reduce box creation and attach latency)
  }
}
