/*
 * SPDX-License-Identifier: AGPL-3.0
 * Copyright (c) 2026 BoxLite AI
 */

import { Injectable, OnModuleDestroy } from '@nestjs/common'
import type { IncomingMessage } from 'node:http'
import type { Socket } from 'node:net'
import { randomUUID } from 'node:crypto'
import { WebSocket, WebSocketServer } from 'ws'
import type { RunnerProxyTarget } from '../box/services/runner.service'

const ATTACH_MUX_PROTOCOL = 'boxlite-attach-mux-v1'
const ATTACH_MUX_IDLE_MS = 30_000
const ATTACH_MUX_UPGRADE_TIMEOUT_MS = 10_000

type MuxSession = {
  socket: WebSocket
  channels: Set<string>
  idleTimer?: NodeJS.Timeout
}

type PendingUpgrade = {
  resolve: (accepted: boolean) => void
  reject: (error: Error) => void
}

@Injectable()
export class RunnerAttachMuxPool implements OnModuleDestroy {
  private readonly sessions = new Map<string, Promise<MuxSession>>()
  private readonly clients = new Map<string, WebSocket>()
  private readonly pending = new Map<string, PendingUpgrade>()
  private readonly deferred = new Map<string, any[]>()
  private readonly wss = new WebSocketServer({ noServer: true })

  async upgrade(
    target: RunnerProxyTarget,
    boxId: string,
    executionId: string,
    req: IncomingMessage,
    socket: Socket,
    head: Buffer,
  ): Promise<boolean> {
    const origin = target.apiUrl || target.proxyUrl
    if (!origin) return false
    const id = randomUUID()
    try {
      const session = await this.withDeadline(this.sessionFor(origin, target.apiKey))
      const accepted = new Promise<boolean>((resolve, reject) => {
        this.pending.set(id, { resolve, reject })
      })
      session.channels.add(id)
      session.socket.send(JSON.stringify({ type: 'attach', channel_id: id, box_id: boxId, execution_id: executionId }))
      const ready = await this.withDeadline(accepted)
      this.pending.delete(id)
      if (!ready) {
        session.channels.delete(id)
        this.deferred.delete(id)
        this.scheduleIdleClose(session)
        return false
      }
      this.wss.handleUpgrade(req, socket, head, (client) => this.bindClient(session, id, client))
      return true
    } catch {
      this.pending.delete(id)
      this.deferred.delete(id)
      const session = this.sessions.get(origin)
      void session
        ?.then((value) => {
          value.channels.delete(id)
          this.scheduleIdleClose(value)
        })
        .catch(() => undefined)
      return false
    }
  }

  private withDeadline<T>(promise: Promise<T>): Promise<T> {
    let timer: NodeJS.Timeout
    return Promise.race([
      promise,
      new Promise<T>((_resolve, reject) => {
        timer = setTimeout(
          () => reject(new Error('runner attach mux upgrade timed out')),
          ATTACH_MUX_UPGRADE_TIMEOUT_MS,
        )
        timer.unref()
      }),
    ]).finally(() => clearTimeout(timer))
  }

  private sessionFor(origin: string, apiKey: string): Promise<MuxSession> {
    const existing = this.sessions.get(origin)
    if (existing) return existing
    const url = new URL(origin)
    url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:'
    url.pathname = '/v1/attach-mux'
    url.search = ''
    const socket = new WebSocket(url, ATTACH_MUX_PROTOCOL, {
      headers: { authorization: `Bearer ${apiKey}` },
    })
    const session: MuxSession = { socket, channels: new Set() }
    const ready = new Promise<MuxSession>((resolve, reject) => {
      socket.once('open', () => resolve(session))
      socket.once('error', reject)
      socket.once('unexpected-response', () => reject(new Error('runner does not support attach mux')))
    })
    this.sessions.set(origin, ready)
    socket.on('message', (data) => this.onMessage(session, data.toString()))
    socket.on('close', () => {
      if (this.sessions.get(origin) === ready) this.sessions.delete(origin)
      if (session.idleTimer) clearTimeout(session.idleTimer)
      for (const id of session.channels) {
        this.pending.get(id)?.reject(new Error('runner attach mux closed'))
        this.pending.delete(id)
        this.clients.get(id)?.close()
        this.clients.delete(id)
      }
      session.channels.clear()
    })
    socket.on('error', () => undefined)
    ready.catch(() => {
      if (this.sessions.get(origin) === ready) this.sessions.delete(origin)
    })
    return ready
  }

  private bindClient(session: MuxSession, id: string, client: WebSocket): void {
    this.clients.set(id, client)
    for (const value of this.deferred.get(id) ?? []) this.forwardToClient(session, id, value)
    this.deferred.delete(id)
    client.on('message', (data, binary) => {
      if (session.socket.readyState !== WebSocket.OPEN) return
      if (binary) {
        session.socket.send(
          JSON.stringify({ type: 'stdin', channel_id: id, data: Buffer.from(data as Buffer).toString('base64') }),
        )
        return
      }
      try {
        const control = JSON.parse(data.toString())
        session.socket.send(JSON.stringify({ type: 'control', channel_id: id, control }))
      } catch {
        client.close(1003, 'invalid control frame')
      }
    })
    const close = () => {
      if (session.socket.readyState === WebSocket.OPEN) {
        session.socket.send(JSON.stringify({ type: 'close', channel_id: id }))
      }
      this.clients.delete(id)
      session.channels.delete(id)
      this.scheduleIdleClose(session)
    }
    client.once('close', close)
    client.once('error', close)
  }

  private onMessage(session: MuxSession, raw: string): void {
    let value: any
    try {
      value = JSON.parse(raw)
    } catch {
      session.socket.close()
      return
    }
    const id = value.channel_id as string
    if (value.type === 'accepted') {
      this.pending.get(id)?.resolve(true)
      return
    }
    if (value.type === 'error' && this.pending.has(id)) {
      this.pending.get(id)?.resolve(false)
      return
    }
    if (!this.clients.has(id)) {
      const values = this.deferred.get(id) ?? []
      values.push(value)
      this.deferred.set(id, values)
      return
    }
    this.forwardToClient(session, id, value)
  }

  private forwardToClient(session: MuxSession, id: string, value: any): void {
    const client = this.clients.get(id)
    if (value.type === 'output') {
      client?.send(Buffer.concat([Buffer.from([value.channel]), Buffer.from(value.data, 'base64')]))
      return
    }
    if (value.type === 'exit') {
      client?.send(JSON.stringify({ type: 'exit', exit_code: value.exit_code }))
      client?.close(1000)
      return
    }
    if (value.type === 'error') {
      client?.send(JSON.stringify({ type: 'error', message: value.message }))
      return
    }
    if (value.type === 'close') {
      client?.close()
      this.clients.delete(id)
      session.channels.delete(id)
      this.scheduleIdleClose(session)
    }
  }

  private scheduleIdleClose(session: MuxSession): void {
    if (session.channels.size > 0 || session.idleTimer) return
    session.idleTimer = setTimeout(() => {
      session.idleTimer = undefined
      if (session.channels.size === 0) session.socket.close()
    }, ATTACH_MUX_IDLE_MS)
    session.idleTimer.unref()
  }

  onModuleDestroy(): void {
    for (const socket of this.clients.values()) socket.terminate()
    for (const session of this.sessions.values()) {
      void session.then((value) => value.socket.terminate()).catch(() => undefined)
    }
    this.clients.clear()
    this.sessions.clear()
  }
}
