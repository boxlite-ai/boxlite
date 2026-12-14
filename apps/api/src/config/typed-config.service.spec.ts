/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { TypedConfigService } from './typed-config.service'

describe('REDIS_PING_INTERVAL_MS', () => {
  const original = process.env.REDIS_PING_INTERVAL_MS
  afterEach(() => {
    if (original === undefined) delete process.env.REDIS_PING_INTERVAL_MS
    else process.env.REDIS_PING_INTERVAL_MS = original
  })

  function interval(value: string): number {
    process.env.REDIS_PING_INTERVAL_MS = value
    jest.resetModules()
    return require('./configuration').configuration.redis.pingIntervalMs
  }

  it.each([0, 1, 2_147_483_647])('accepts %i', (value) => {
    expect(interval(String(value))).toBe(value)
  })

  it.each(['-1', '1.5', '10ms', '2147483648'])('rejects %s before starting the timer', (value) => {
    expect(() => interval(value)).toThrow('REDIS_PING_INTERVAL_MS')
  })
})

describe('TypedConfigService', () => {
  function buildService(values: Record<string, unknown>) {
    const configService = {
      get: jest.fn((key: string) => values[key]),
    }
    return new TypedConfigService(configService as any)
  }

  it('arms redis connection management defaults', () => {
    const configService = {
      get: jest.fn((key: string) => (key === 'redis.port' ? 6379 : key === 'redis.host' ? 'redis-host' : undefined)),
    }
    const service = new TypedConfigService(configService as any)

    const options = service.getRedisConfig()

    // Kernel TCP keepalive plus a bounded reconnect wait: without these, a
    // half-open connection survives until a command's retransmission timeout,
    // and commands issued during an outage hang through up to 20 reconnects.
    expect(options.keepAlive).toBe(10_000)
    expect(options.maxRetriesPerRequest).toBe(8)
  })

  it('limits ordinary commands and TypeORM query caching while using the client connection default', () => {
    const service = buildService({ 'redis.host': 'redis.test', 'redis.port': 6379 })
    const redisConfig = service.getRedisConfig()
    const cacheConfig = service.getRedisConfig({ keyPrefix: 'typeorm:' })

    expect(redisConfig.commandTimeout).toBe(1_000)
    expect(redisConfig).not.toHaveProperty('connectTimeout')
    expect(cacheConfig).toMatchObject({ commandTimeout: 1_000, keyPrefix: 'typeorm:' })
    expect(cacheConfig).not.toHaveProperty('connectTimeout')
  })

  it('keeps explicit Redis timeout overrides for dedicated clients', () => {
    const service = buildService({ 'redis.host': 'redis.test', 'redis.port': 6379 })

    expect(service.getRedisConfig({ commandTimeout: 8_000, connectTimeout: 1_000 })).toMatchObject({
      commandTimeout: 8_000,
      connectTimeout: 1_000,
    })
  })

  it('returns null when ClickHouse is not configured', () => {
    const service = buildService({
      'clickhouse.url': undefined,
      'clickhouse.host': undefined,
    })

    expect(service.getClickHouseConfig()).toBeNull()
  })

  it('uses a full ClickHouse URL when configured', () => {
    const service = buildService({
      'clickhouse.url': 'https://abc123.us-east-1.aws.clickhouse.cloud:8443',
      'clickhouse.host': 'ignored-host',
      'clickhouse.port': 443,
      'clickhouse.protocol': 'https',
      'clickhouse.username': 'reader',
      'clickhouse.password': 'redacted',
      'clickhouse.database': 'otel',
    })

    expect(service.getClickHouseConfig()).toEqual({
      url: 'https://abc123.us-east-1.aws.clickhouse.cloud:8443',
      username: 'reader',
      password: 'redacted',
      database: 'otel',
    })
  })

  it('keeps the existing host, port, and protocol fallback', () => {
    const service = buildService({
      'clickhouse.url': undefined,
      'clickhouse.host': 'abc123.us-east-1.aws.clickhouse.cloud',
      'clickhouse.port': 8443,
      'clickhouse.protocol': 'https',
      'clickhouse.username': 'reader',
      'clickhouse.password': 'redacted',
      'clickhouse.database': 'otel',
    })

    expect(service.getClickHouseConfig()).toEqual({
      url: 'https://abc123.us-east-1.aws.clickhouse.cloud:8443',
      username: 'reader',
      password: 'redacted',
      database: 'otel',
    })
  })
})
