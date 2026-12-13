/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Inject, Injectable, Logger, OnApplicationBootstrap, OnModuleDestroy } from '@nestjs/common'
import { InjectRedis, getRedisConnectionToken } from '@nestjs-modules/ioredis'
import Redis from 'ioredis'
import { TypedConfigService } from '../config/typed-config.service'

/**
 * Connection management for the long-lived Redis clients (business + rate
 * limiting). Not a pool — each client multiplexes all commands over one
 * socket — but the lifecycle layer around them:
 *
 * - Structured `error` listeners: ioredis auto-reconnects on its own, but with
 *   no listener it only console.errors (silentEmit), which drops the event
 *   from anything structured and reads as noise. A warn here keeps incidents
 *   greppable and gives metrics a hook. Errors are deduplicated to one line
 *   per failure streak; a successful (re)connect resets the streak and logs
 *   once.
 * - Optional liveness PING (`redis.pingIntervalMs`, default off — kernel TCP
 *   keepalive from `getRedisConfig` already prevents idle drops and surfaces
 *   half-open sockets; enabling this adds one PING per instance per interval).
 *
 * Known connections OUTSIDE this manager's coverage (documented, not an
 * oversight): the TypeORM query-cache client (TypeORM-built, errors only
 * console.error), the transient BRPOP clients created per job claim in
 * JobService, and the health indicator's short-lived duplicate.
 */
@Injectable()
export class RedisConnectionManager implements OnApplicationBootstrap, OnModuleDestroy {
  private readonly logger = new Logger(RedisConnectionManager.name)
  private readonly instances: Array<{ name: string; redis: Redis }>
  private pingTimer?: NodeJS.Timeout
  private lastErrorAt = new Map<Redis, number>()

  constructor(
    @InjectRedis() business: Redis,
    @Inject(getRedisConnectionToken('throttler')) throttler: Redis,
    private readonly configService: TypedConfigService,
  ) {
    this.instances = [
      { name: 'business', redis: business },
      { name: 'throttler', redis: throttler },
    ]
  }

  onApplicationBootstrap(): void {
    const pingIntervalMs = this.configService.get('redis.pingIntervalMs') ?? 0

    for (const { name, redis } of this.instances) {
      redis.on('error', (error: Error) => {
        // Reconnect storms repeat the same socket error many times a second;
        // one warn per failure streak keeps incidents greppable without spam.
        const now = Date.now()
        const last = this.lastErrorAt.get(redis) ?? 0
        if (now - last >= 30_000) {
          this.lastErrorAt.set(redis, now)
          this.logger.warn(`redis ${name} connection error: ${error instanceof Error ? error.message : String(error)}`)
        }
      })
      redis.on('connect', () => {
        this.lastErrorAt.delete(redis)
        this.logger.log(`redis ${name} connected`)
      })
    }

    if (pingIntervalMs > 0) {
      this.pingTimer = setInterval(() => {
        for (const { name, redis } of this.instances) {
          void redis.ping().catch(() => undefined)
        }
      }, pingIntervalMs)
      this.pingTimer.unref()
    }
  }

  onModuleDestroy(): void {
    if (this.pingTimer) clearInterval(this.pingTimer)
  }
}
