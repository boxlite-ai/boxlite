/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import * as net from 'node:net'
import Redis from 'ioredis'
import { TypedConfigService } from '../config/typed-config.service'
import { BUSINESS_REDIS_AUTOPYPELINING_IGNORED_COMMANDS } from './business-redis-options'

// Minimal RESP server: reaches `ready` without a handshake (the test client
// disables the ready check and client info), answers exactly the first
// command of each connection and goes quiet — the partial-reply state the
// auto-pipeline abort path needs.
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

describe('BUSINESS_REDIS_AUTOPYPELINING_IGNORED_COMMANDS', () => {
  // The readiness waiters settle on the BOX_EVENT_CHANNEL publish. If that
  // publish were pipelined behind another same-tick command, a disconnect
  // after the first reply would abort it (dropped, only logged) instead of
  // re-sending it after the reconnect — and a running Box's create wait
  // would fall through to its timeout. Ignoring PUBLISH keeps it standalone:
  // dropped from the batch, queued across the reconnect, delivered after.
  it('re-sends a publish across a partial-reply disconnect instead of aborting it', async () => {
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
          if (name === 'PUBLISH') publishesSeen += 1
          if (repliesLeft > 0) {
            repliesLeft -= 1
            socket.write(':1\r\n')
          }
        }
      })
    })
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    const port = (server.address() as net.AddressInfo).port

    // Mirror the production business client: getRedisConfig plus the factory's
    // batching overrides, with the ignored list consumed from the constant so
    // a production revert re-arms the defect.
    const configService = new TypedConfigService({
      get: (key: string) => ({ 'redis.host': '127.0.0.1', 'redis.port': port, skipConnections: false })[key],
    } as never)
    const businessClientOptions = configService.getRedisConfig({
      enableAutoPipelining: true,
      autoPipeliningIgnoredCommands: BUSINESS_REDIS_AUTOPYPELINING_IGNORED_COMMANDS,
    })

    // Test scaffolding (no ready check, no CLIENT SETINFO, fast reconnects)
    // applies after the production options and does not touch the contract.
    const redis = new Redis({
      ...businessClientOptions,
      enableReadyCheck: false,
      disableClientInfo: true,
      retryStrategy: (times) => Math.min(times * 20, 200),
    })

    // Same tick, the shape the state-transition path produces: a write lands
    // just before the readiness publish.
    const seed = redis.set('box-1', 'pending')
    const publish = redis.publish('box-events', 'started')

    try {
      // Wait until both commands reached the server, then give the client a
      // beat to process the first reply — the partial-reply precondition.
      for (let waited = 0; publishesSeen < 1 && waited < 2_000; waited += 20) {
        await new Promise((resolve) => setTimeout(resolve, 20))
      }
      await new Promise((resolve) => setTimeout(resolve, 50))
      for (const socket of sockets) socket.destroy()

      // With the publish batched, this rejects with AbortError here; with it
      // ignored, the publish rides the reconnect queue and is re-sent to the
      // fresh connection, which answers it.
      await expect(publish).resolves.toBe(1)
    } finally {
      seed.catch(() => undefined)
      publish.catch(() => undefined)
      redis.disconnect()
      server.close()
    }
  })
})
