/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Logger } from '@nestjs/common'
import { BoxController } from './box.controller'

// The constructor subscribes at boot; when Redis is unreachable the subscribe
// is flushed after maxRetriesPerRequest reconnects, and ioredis only replays
// subscriptions that succeeded — so the retry loop here is what keeps the
// process from going permanently deaf to box events.
describe('BoxController box event subscription', () => {
  function makeController(configureSubscribe?: (subscribe: jest.Mock) => void) {
    jest.useFakeTimers()
    const subscriber: any = new (require('events').EventEmitter)()
    const subscribe = jest.fn()
    subscriber.subscribe = subscribe
    const redis = { duplicate: jest.fn(() => subscriber) } as any
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    const log = jest.spyOn(Logger.prototype, 'log').mockImplementation(() => undefined)
    // The subscribe behavior must be configured before the constructor runs:
    // the first subscribe attempt fires synchronously inside it.
    configureSubscribe?.(subscribe)
    const controller = new BoxController({} as any, {} as any, redis, {} as any)
    return { controller, subscribe, warn, log }
  }

  it('retries the boot subscribe after a flush until it lands', async () => {
    const { subscribe, warn, log } = makeController((subscribe) => {
      subscribe.mockRejectedValueOnce(new Error('MaxRetriesPerRequestError reached'))
      subscribe.mockResolvedValueOnce(1)
    })

    // The flush lands on the first microtask hop; the 5s retry timer fits
    // inside this single advance.
    await jest.advanceTimersByTimeAsync(5_000)

    expect(subscribe).toHaveBeenCalledTimes(2)
    expect(warn).toHaveBeenCalledWith(expect.stringContaining('subscribe failed (attempt 1)'))
    expect(log).toHaveBeenCalledWith('box event subscriber subscribed after retry')
  })

  it('keeps retrying when redis stays unreachable, without crashing', async () => {
    const { subscribe, warn } = makeController((subscribe) => {
      subscribe.mockRejectedValue(new Error('connection refused'))
    })

    await jest.advanceTimersByTimeAsync(15_000)

    // Initial attempt + three 5s retries; every rejection schedules the next
    // attempt instead of crashing or going silent.
    expect(subscribe).toHaveBeenCalledTimes(4)
    expect(warn.mock.calls.length).toBeGreaterThanOrEqual(3)
  })
})
