/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import * as net from 'node:net'
import { once } from 'node:events'
import Redis from 'ioredis'
import { RedisLockProvider } from '../box/common/redis-lock.provider'
import { TypedConfigService } from '../config/typed-config.service'
import { BUSINESS_REDIS_AUTOPYPELINING_IGNORED_COMMANDS } from './business-redis-options'

// TCP may split a command across chunks or deliver several together.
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

describe('business Redis reconnects', () => {
  it.each([
    ['get', ''],
    ['get', 'tenant:'],
    ['publish', ''],
  ])('replays the standalone %s with prefix "%s" after a partial reply', async (name, keyPrefix) => {
    const sockets = new Set<net.Socket>()
    const connections: string[][][] = []
    const server = net.createServer((socket) => {
      sockets.add(socket)
      socket.on('close', () => sockets.delete(socket))
      const commands: string[][] = []
      const first = connections.push(commands) === 1
      let buffer = Buffer.alloc(0)
      socket.on('data', (chunk) => {
        buffer = Buffer.concat([buffer, chunk])
        for (;;) {
          const parsed = tryParseCommand(buffer)
          if (!parsed) break
          buffer = parsed.rest
          commands.push(parsed.command.map((part) => part.toString('utf8')))
          if (first) {
            // Wait for both commands, then acknowledge only SET.
            if (commands.length === 2) socket.write('+OK\r\n')
          } else {
            socket.write(name === 'get' ? '$9\r\nnew-owner\r\n' : ':1\r\n')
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
      keyPrefix,
      enableReadyCheck: false,
      disableClientInfo: true,
      retryStrategy: (times) => Math.min(times * 20, 200),
    })

    try {
      await once(redis, 'ready')
      // An explicit pipeline flushes SET before the standalone command.
      const seed = redis.pipeline().set('box-1', 'pending').exec()
      let settled = false
      const pending = (
        name === 'get'
          ? new RedisLockProvider(redis).getCode('lock-1').then((code) => code?.getCode())
          : redis.publish('box-events', 'started')
      ).finally(() => {
        settled = true
      })
      const queued = redis.autoPipelineQueueSize
      await expect(seed).resolves.toEqual([[null, 'OK']])
      expect(settled).toBe(false)
      for (const socket of sockets) socket.destroy()
      await expect(pending).resolves.toBe(name === 'get' ? 'new-owner' : 1)
      const command = name === 'get' ? ['get', `${keyPrefix}lock-1`] : ['publish', 'box-events', 'started']
      expect(connections).toEqual([[['set', `${keyPrefix}box-1`, 'pending'], command], [command]])
      expect(queued).toBe(0)
    } finally {
      redis.disconnect()
      for (const socket of sockets) socket.destroy()
      server.close()
    }
  })
})
