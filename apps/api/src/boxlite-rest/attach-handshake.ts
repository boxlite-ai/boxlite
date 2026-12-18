/*
 * SPDX-License-Identifier: AGPL-3.0
 * Copyright (c) 2026 BoxLite AI
 */

import { Logger } from '@nestjs/common'
import type { ClientRequest } from 'node:http'
import type { Socket } from 'node:net'
import { STATUS_CODES } from 'node:http'
import { errorCodeForStatus, runnerTransportError } from '../exceptions/dependency-outage.exception'

// `ensureReady` can wait for the state lock, for STOPPED, for the lock again and for
// STARTED, `AUTO_RESUME_TIMEOUT_SECONDS` each, before the runner answers the upgrade.
export const ATTACH_HANDSHAKE_TIMEOUT_MS = 120_000

const logger = new Logger('AttachHandshake')

const pendingRefusals = new WeakMap<Socket, { status: number; code: string }>()

export function getPendingAttachRefusal(socket: Socket) {
  return pendingRefusals.get(socket)
}

export type AttachError = {
  message: string
  code?: string
  boxId?: string
  recoverable?: boolean
  jobStatus?: string
}

/** Send the HTTP refusal before closing the raw socket. */
export function respondAndClose(
  socket: Socket,
  status: number,
  error: AttachError & Record<string, unknown>,
  retryAfter?: number,
): void {
  if (socket.destroyed || socket.writableEnded) return
  const code = error.code ?? errorCodeForStatus(status)
  const reason = STATUS_CODES[status] ?? 'WebSocket upgrade refused'
  const body = JSON.stringify({ ...error, code, error: reason })
  const headers = [
    `HTTP/1.1 ${status} ${reason}`,
    `X-BoxLite-Error-Code: ${code}`,
    'Content-Type: application/json',
    `Content-Length: ${Buffer.byteLength(body)}`,
    'Connection: close',
  ]
  if (status === 401) headers.push('WWW-Authenticate: Bearer')
  if (retryAfter !== undefined) headers.push(`Retry-After: ${retryAfter}`)
  socket.once('error', onSocketError)
  pendingRefusals.set(socket, { status, code })
  socket.end(headers.join('\r\n') + '\r\n\r\n' + body, () => socket.destroy())
}

// A socket `error` always follows `destroy(error)`, which already marked the socket
// destroyed; this handler exists so the event has a listener.
function onSocketError(this: Socket): void {
  this.destroy()
}

/**
 * Owns the client socket of one attach upgrade from the `upgrade` event until httpxy
 * takes it over, and bounds the whole handshake. Node drops the HTTP server's socket
 * `error` listener before emitting `upgrade`, and httpxy installs its own only once the
 * runner request starts; an `error` in between would otherwise exit the process.
 */
export class AttachHandshake {
  private proxyReq?: ClientRequest
  private readonly timer: NodeJS.Timeout

  constructor(private readonly socket: Socket) {
    socket.on('error', onSocketError)
    socket.once('close', this.release)
    this.timer = setTimeout(() => this.expire(), ATTACH_HANDSHAKE_TIMEOUT_MS)
    this.timer.unref()
  }

  /**
   * httpxy owns the socket's `error` from here, and the handshake ends when the runner
   * request does. Called from the proxy's `proxyReqWs` event, after httpxy installed
   * its own handler.
   */
  bind(proxyReq: ClientRequest): void {
    this.socket.removeListener('error', onSocketError)
    this.proxyReq = proxyReq
    proxyReq.once('upgrade', this.release)
    proxyReq.once('response', this.release)
    proxyReq.once('error', this.onRunnerError)
    proxyReq.once('close', this.release)
  }

  private readonly release = (): void => {
    clearTimeout(this.timer)
    this.socket.removeListener('error', onSocketError)
    this.socket.removeListener('close', this.release)
    this.proxyReq?.removeListener('upgrade', this.release)
    this.proxyReq?.removeListener('response', this.release)
    this.proxyReq?.removeListener('error', this.onRunnerError)
    this.proxyReq?.removeListener('close', this.release)
  }

  private readonly onRunnerError = (error: Error): void => {
    this.release()
    const { status, code, message } = runnerTransportError(error)
    respondAndClose(this.socket, status, { code, message })
  }

  private expire(): void {
    const error = Object.assign(new Error('attach handshake timed out'), { code: 'ETIMEDOUT' })
    logger.warn(`Attach handshake exceeded ${ATTACH_HANDSHAKE_TIMEOUT_MS / 1000} s`)
    this.release()
    this.proxyReq?.destroy(error)
    respondAndClose(this.socket, 504, { message: 'Gateway Timeout', code: 'timeout' })
  }
}
