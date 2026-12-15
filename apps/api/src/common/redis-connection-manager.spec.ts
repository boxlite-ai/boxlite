/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Logger } from '@nestjs/common'
import { RedisConnectionManager } from './redis-connection-manager'

describe('RedisConnectionManager', () => {
  function makeManager(pingIntervalMs?: number) {
    const business = new (require('events').EventEmitter)() as any
    business.ping = jest.fn().mockResolvedValue('PONG')
    const throttler = new (require('events').EventEmitter)() as any
    throttler.ping = jest.fn().mockResolvedValue('PONG')
    const configService = { get: jest.fn(() => pingIntervalMs) } as any
    const manager = new RedisConnectionManager(business, throttler, configService)
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    const log = jest.spyOn(Logger.prototype, 'log').mockImplementation(() => undefined)
    warn.mockClear()
    log.mockClear()
    return { manager, business, throttler, warn, log }
  }

  it('deduplicates connection errors to one warn per failure streak', () => {
    const { manager, business, warn } = makeManager()
    manager.onApplicationBootstrap()

    business.emit('error', new Error('ECONNRESET'))
    business.emit('error', new Error('ECONNRESET'))
    business.emit('error', new Error('ECONNRESET'))

    expect(warn).toHaveBeenCalledTimes(1)
    expect(warn).toHaveBeenCalledWith(expect.stringContaining('redis business connection error'))
  })

  it('resets the failure streak on a successful connect', () => {
    const { manager, business, warn } = makeManager()
    manager.onApplicationBootstrap()

    business.emit('error', new Error('ECONNRESET'))
    business.emit('connect')
    business.emit('error', new Error('ECONNRESET'))

    expect(warn).toHaveBeenCalledTimes(2)
  })

  it('does not ping by default', () => {
    jest.useFakeTimers()
    try {
      const { manager, business } = makeManager(undefined)
      manager.onApplicationBootstrap()

      jest.advanceTimersByTime(120_000)
      expect(business.ping).not.toHaveBeenCalled()
      expect((manager as any).pingTimer).toBeUndefined()
    } finally {
      jest.useRealTimers()
    }
  })

  it('pings both instances on the configured interval and stops on destroy', () => {
    jest.useFakeTimers()
    try {
      const { manager, business, throttler } = makeManager(30_000)
      manager.onApplicationBootstrap()

      jest.advanceTimersByTime(30_000)
      expect(business.ping).toHaveBeenCalledTimes(1)
      expect(throttler.ping).toHaveBeenCalledTimes(1)

      manager.onModuleDestroy()
      jest.advanceTimersByTime(60_000)
      expect(business.ping).toHaveBeenCalledTimes(1)
    } finally {
      jest.useRealTimers()
    }
  })
})
