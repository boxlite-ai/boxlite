/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { EventEmitter } from 'node:events'
import type { Server } from 'node:http'
import { captureNodeRequestTiming, captureRequestTiming, requestTiming } from './request-timing.util'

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
})
