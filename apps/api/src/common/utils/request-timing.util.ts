/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { RequestHandler } from 'express'
import type { Server } from 'node:http'

export interface RequestTiming {
  requestedAt: Date
  monotonicStart: number
}

const REQUEST_TIMING = Symbol('cloud_request_timing')
type TimedRequest = { [REQUEST_TIMING]?: RequestTiming }

export function requestTiming(request?: object): RequestTiming {
  return (
    (request as TimedRequest | undefined)?.[REQUEST_TIMING] ?? {
      requestedAt: new Date(),
      monotonicStart: performance.now(),
    }
  )
}

export function captureNodeRequestTiming(server: Server): void {
  const stamp = (request: object) => {
    const timed = request as TimedRequest
    timed[REQUEST_TIMING] ??= { requestedAt: new Date(), monotonicStart: performance.now() }
  }
  server.prependListener('request', stamp)
  server.prependListener('upgrade', stamp)
}

/** Capture ingress before parsing and authentication; this performs no I/O. */
export const captureRequestTiming: RequestHandler = (request, _response, next) => {
  const timed = request as TimedRequest
  // The Node `'request'` listener may have stamped ingress already; keep that
  // timestamp so the measured latency covers Node-to-Express dispatch too.
  timed[REQUEST_TIMING] ??= requestTiming()
  next()
}
