/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

jest.mock('@socket.io/redis-emitter', () => ({
  Emitter: jest.fn(),
}))

import { Logger } from '@nestjs/common'
import { NotificationRedisEmitter } from './notification-redis.emitter'

// The emitter's publishes are fire-and-forget: a rejected publish would be an
// unhandled rejection (fatal on Node >= 15), so the connection must be created
// with retries disabled and carry an error handler for structured logging.
describe('NotificationRedisEmitter connection management', () => {
  it('disables retries on the emitter connection and attaches an error handler', () => {
    // The spy suppresses warn output the structured error handler emits when a
    // connection fails; the return value is not asserted on.
    jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    const client: any = new (require('events').EventEmitter)()
    const duplicate = jest.fn(() => client)
    const emitter = new NotificationRedisEmitter({ duplicate } as any)

    expect(() => emitter.onModuleInit()).not.toThrow()
    expect(duplicate).toHaveBeenCalledWith({ maxRetriesPerRequest: null })
    expect(client.listenerCount('error')).toBeGreaterThan(0)
    jest.restoreAllMocks()
  })
})
