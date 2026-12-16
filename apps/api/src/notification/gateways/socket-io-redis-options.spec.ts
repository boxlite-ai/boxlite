/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import * as net from 'node:net'
import Redis from 'ioredis'
import { TypedConfigService } from '../../config/typed-config.service'
import { SOCKET_IO_REDIS_CLIENT_OPTIONS } from './socket-io-redis-options'

// Minimal RESP server for one scenario: ioredis reaches `ready` without a
// handshake (the test client disables the ready check and client info), every
// non-PUBLISH command gets a generic error, and exactly the first PUBLISH of
// each connection is answered. The real adapter/emitter publish without
// awaiting, so the test likewise leaves both publish promises with no handler
// and watches `unhandledRejection` — the crash the socket.io options exist to
// prevent.
function tryParseCommand(buffer: Buffer): { command: Buffer[]; rest: Buffer } | null {
  if (buffer.length < 1 || buffer[0] !== 0x2a /* '*' */) return null
  const headerEnd = buffer.indexOf('\r\n')
  if (headerEnd === -1) return null
  const count = Number.parseInt(buffer.subarray(1, headerEnd).toString('utf8'), 10)
  if (!Number.isInteger(count) || count < 0) return null
  let offset = headerEnd + 2
  const parts: Buffer[] = []
  for (let i = 0; i < count; i += 1) {
    if (buffer[offset] !== 0x24 /* '$' */) return null
    const lengthEnd = buffer.indexOf('\r\n', offset)
    if (lengthEnd === -1) return null
    const length = Number.parseInt(buffer.subarray(offset + 1, lengthEnd).toString('utf8'), 10)
    if (!Number.isInteger(length) || length < 0) return null
    const valueStart = lengthEnd + 2
    if (buffer.length < valueStart + length + 2) return null
    parts.push(buffer.subarray(valueStart, valueStart + length))
    offset = valueStart + length + 2
  }
  return { command: parts, rest: buffer.subarray(offset) }
}

describe('SOCKET_IO_REDIS_CLIENT_OPTIONS', () => {
  it('never rejects a publish when the connection drops after the first reply of a batch', async () => {
    const unhandledRejections: unknown[] = []
    const onUnhandled = (reason: unknown) => {
      unhandledRejections.push(reason)
    }
    process.on('unhandledRejection', onUnhandled)

    const sockets = new Set<net.Socket>()
    let publishesSeen = 0
    const server = net.createServer((socket) => {
      sockets.add(socket)
      socket.on('close', () => sockets.delete(socket))
      let repliesLeft = 1
      let buffer = Buffer.alloc(0)
      socket.on('data', (chunk) => {
        buffer = Buffer.concat([buffer, chunk])
        for (;;) {
          const parsed = tryParseCommand(buffer)
          if (!parsed) break
          buffer = parsed.rest
          const name = parsed.command[0]?.toString('utf8').toUpperCase()
          if (name !== 'PUBLISH') {
            socket.write('-ERR test server answers PUBLISH only\r\n')
            continue
          }
          publishesSeen += 1
          // Answer the first PUBLISH of this connection and go quiet: the
          // client processes that reply, so the connection later dies with a
          // partial pipeline reply already handled.
          if (repliesLeft > 0) {
            repliesLeft -= 1
            socket.write(':1\r\n')
          }
        }
      })
    })
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    const port = (server.address() as net.AddressInfo).port

    // Mirror the production inheritance chain exactly: the business client is
    // built from getRedisConfig({ enableAutoPipelining: true }) (app.module),
    // and the socket.io publishers duplicate it with the shared overrides —
    // duplicate() merges them over the inherited options.
    const configService = new TypedConfigService({
      get: (key: string) => ({ 'redis.host': '127.0.0.1', 'redis.port': port, skipConnections: false })[key],
    } as never)
    const businessClientOptions = configService.getRedisConfig({ enableAutoPipelining: true })

    // Test scaffolding (no ready check, no CLIENT SETINFO, fast reconnects)
    // applies after the production options and does not touch the contract.
    const redis = new Redis({
      ...businessClientOptions,
      ...SOCKET_IO_REDIS_CLIENT_OPTIONS,
      enableReadyCheck: false,
      disableClientInfo: true,
      retryStrategy: (times) => Math.min(times * 20, 200),
    })

    // Same tick: whatever the options decide, both publishes leave together,
    // and — like the adapter/emitter — nobody attaches a handler to either.
    const first = redis.publish('box-events', 'a')
    const second = redis.publish('box-events', 'b')

    try {
      // Wait until both publishes reached the server, then give the client a
      // beat to process the first reply — the partial-reply precondition for
      // the abort path. (An auto-pipelined promise only settles once its whole
      // batch does, so awaiting `first` here would hang by construction.)
      for (let waited = 0; publishesSeen < 2 && waited < 2_000; waited += 20) {
        await new Promise((resolve) => setTimeout(resolve, 20))
      }
      expect(publishesSeen).toBe(2)
      await new Promise((resolve) => setTimeout(resolve, 50))

      for (const socket of sockets) socket.destroy()

      // The bug window: with auto-pipelining inherited, the second publish of
      // the half-answered batch rejects with AbortError here and, unhandled,
      // kills Node >= 15. Without pipelining the batch never forms, the reply
      // gap leaves the second publish pending, and it is simply re-sent after
      // the reconnect.
      await new Promise((resolve) => setTimeout(resolve, 150))
      expect(unhandledRejections).toEqual([])
    } finally {
      // Teardown flushes queued commands with a connection error; keep those
      // rejections off the unhandled list too.
      first.catch(() => undefined)
      second.catch(() => undefined)
      redis.disconnect()
      server.close()
      process.off('unhandledRejection', onUnhandled)
    }
  })
})
