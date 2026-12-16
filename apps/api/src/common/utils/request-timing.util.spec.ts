/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { EventEmitter } from 'node:events'
import { createServer, request as httpRequest, type IncomingMessage, type Server } from 'node:http'
import type { AddressInfo, Socket } from 'node:net'
import {
  captureNodeRequestTiming,
  captureRequestTiming,
  requestTiming,
  type RequestTiming,
} from './request-timing.util'

describe('request timing capture', () => {
  it('keeps the Node ingress timestamp when the Express middleware runs', () => {
    const server = new EventEmitter() as unknown as Server
    captureNodeRequestTiming(server)

    const request: Record<symbol, unknown> = {}
    server.emit('request', request)
    const ingress = requestTiming(request)

    const next = jest.fn()
    captureRequestTiming(request as never, {} as never, next)

    expect(next).toHaveBeenCalledTimes(1)
    // The middleware must not restart the clock: the measured latency covers
    // Node-to-Express dispatch, not just the gap between middlewares.
    expect(requestTiming(request)).toBe(ingress)
  })

  it('stamps a fresh timing when no Node timestamp exists', () => {
    const request: Record<symbol, unknown> = {}
    const next = jest.fn()
    captureRequestTiming(request as never, {} as never, next)

    expect(next).toHaveBeenCalledTimes(1)
    expect(requestTiming(request)).toBeDefined()
  })

  it('stamps requestedAt and monotonicStart at Node ingress for WebSocket upgrade requests', async () => {
    let observedUpgradeTiming: RequestTiming | undefined
    let repeatedRead: RequestTiming | undefined

    const server = createServer()
    server.on('upgrade', (req: IncomingMessage, socket: Socket) => {
      observedUpgradeTiming = requestTiming(req)
      repeatedRead = requestTiming(req)
      socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n')
      socket.end()
    })
    captureNodeRequestTiming(server)

    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    const { port } = server.address() as AddressInfo

    try {
      const beforeUpgrade = performance.now()
      await new Promise<void>((resolve, reject) => {
        const req = httpRequest({
          host: '127.0.0.1',
          port,
          path: '/api/v1/boxes/box-1/executions/exec-1/attach',
          method: 'GET',
          headers: {
            Connection: 'Upgrade',
            Upgrade: 'websocket',
            'Sec-WebSocket-Key': 'dGhlIHNhbXBsZSBub25jZQ==',
            'Sec-WebSocket-Version': '13',
          },
        })
        req.once('upgrade', (_res, socket) => {
          socket.destroy()
          resolve()
        })
        req.once('error', reject)
        req.end()
      })
      const afterUpgrade = performance.now()

      expect(observedUpgradeTiming).toBeDefined()
      expect(repeatedRead).toBe(observedUpgradeTiming)
      expect(observedUpgradeTiming?.requestedAt).toBeInstanceOf(Date)
      expect(observedUpgradeTiming?.monotonicStart).toBeGreaterThanOrEqual(beforeUpgrade)
      expect(observedUpgradeTiming?.monotonicStart).toBeLessThanOrEqual(afterUpgrade)
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()))
    }
  })
})
