/*
 * Copyright Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Logger } from '@nestjs/common'
import { InjectRedis } from '@nestjs-modules/ioredis'
import Redis from 'ioredis'
import { InjectDataSource } from '@nestjs/typeorm'
import { DataSource, In } from 'typeorm'
import { Cron, CronExpression } from '@nestjs/schedule'
import { LockCode, RedisLockProvider, withRedisTimeout } from '../common/redis-lock.provider'
import { randomUUID } from 'node:crypto'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { LogExecution } from '../../common/decorators/log-execution.decorator'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'
import { TypedConfigService } from '../../config/typed-config.service'
import { TtlLruCache } from '../../common/utils/ttl-lru-cache.util'
import { Singleflight } from '../../common/utils/singleflight.util'

const REDIS_ACTIVITY_KEY = 'box:activity'
// The PTTL refinement of a throttle miss is best-effort: it is raced against
// a short local deadline so a silent Redis cannot hold the heartbeat's
// singleflight entry open indefinitely.
const PTTL_READ_DEADLINE_MS = 500

interface BoxActivityUpdate {
  boxId: string
  lastActivityAt: Date
}

@Injectable()
export class BoxActivityService {
  private readonly logger = new Logger(BoxActivityService.name)
  private readonly updateSingleflight = new Singleflight()
  private localThrottle?: TtlLruCache<string, true>

  constructor(
    @InjectRedis() private readonly redis: Redis,
    @InjectDataSource() private readonly dataSource: DataSource,
    private readonly redisLockProvider: RedisLockProvider,
    private readonly configService: TypedConfigService,
  ) {}

  /**
   * Buffers a last activity timestamp in Redis (throttled to once per configured throttle TTL).
   *
   * Relies on the periodic flush to the database.
   */
  async updateLastActivityAt(
    boxId: string,
    lastActivityAt: Date,
    signal?: AbortSignal,
    caller: 'request' | 'heartbeat' = 'request',
  ): Promise<void> {
    signal?.throwIfAborted()
    const throttle = this.getLocalThrottle()
    if (throttle?.get(boxId)) return

    if (signal) {
      // A preview caller keeps its own cancellation boundary; sharing another
      // request's signal would let that request cancel this activity update.
      const { leaseDeadline } = await this.updateLastActivityAtRemote(boxId, lastActivityAt, signal)
      this.armLocalThrottle(boxId, throttle, leaseDeadline)
      return
    }

    await this.updateSingleflight.run(
      boxId,
      async () => {
        if (throttle?.get(boxId)) return
        const { leaseDeadline } = await this.updateLastActivityAtRemote(boxId, lastActivityAt)
        // Activity is approximate telemetry, not an admission or lifecycle
        // decision: the window is armed once the remote attempt completes —
        // including when another instance held the throttle lease — but it
        // never outlives the lease deadline it is anchored to, so a slow lock
        // or buffer write cannot suppress updates past the auto-stop margin.
        // Failed writes are not cached and remain retryable.
        this.armLocalThrottle(boxId, throttle, leaseDeadline)
      },
      caller === 'request' ? 'box.activity_update_sf_wait' : 'background',
    )
  }

  /** Arms the local window only within the lease it is standing in for. */
  private armLocalThrottle(
    boxId: string,
    throttle: TtlLruCache<string, true> | undefined,
    leaseDeadline: number,
  ): void {
    if (!throttle) return
    const remainingMs = leaseDeadline - Date.now()
    if (remainingMs > 0) throttle.set(boxId, true, remainingMs)
  }

  private getLocalThrottle(): TtlLruCache<string, true> | undefined {
    const throttleTtlSeconds = this.configService.getOrThrow('boxActivity.throttleTtlSeconds')
    // A non-positive TTL disables throttling outright: no local layer, and
    // every update goes to the remote path.
    if (throttleTtlSeconds <= 0) return undefined
    if (!this.localThrottle) {
      this.localThrottle = new TtlLruCache(10_000, throttleTtlSeconds * 1000)
    }
    return this.localThrottle
  }

  /** Best-effort read of the holder lease's remaining life after a throttle
   * miss. The miss is a successful heartbeat: a rejected PTTL must not turn
   * it into a 500, and a silent Redis must not leave the box's singleflight
   * entry pending forever (hanging every later heartbeat for that box), so
   * the read is raced against a short local deadline. A failed or timed-out
   * read arms nothing and keeps the update retryable. */
  private async throttleLeaseRemainingMs(lockKey: string): Promise<number> {
    try {
      // The pre-caught rejection resolves the race with the same "arm
      // nothing" outcome a deadline expiry gets; a read that rejects after
      // the deadline won must not surface as an unhandled rejection.
      return await withRedisTimeout(
        this.redis.pttl(lockKey).catch(() => 0),
        PTTL_READ_DEADLINE_MS,
        `Throttle lease PTTL read timed out for ${lockKey}`,
      )
    } catch {
      return 0
    }
  }

  private async updateLastActivityAtRemote(
    boxId: string,
    lastActivityAt: Date,
    signal?: AbortSignal,
  ): Promise<{ leaseDeadline: number }> {
    const throttleTtlSeconds = this.configService.getOrThrow('boxActivity.throttleTtlSeconds')
    // With throttling disabled there is no throttle lease to take: Redis
    // rejects a zero-second EX, so the update buffers directly every time.
    if (throttleTtlSeconds <= 0) {
      signal?.throwIfAborted()
      await this.redis.zadd(REDIS_ACTIVITY_KEY, lastActivityAt.getTime(), boxId)
      return { leaseDeadline: Date.now() }
    }

    const lockKey = `box:update-last-activity:${boxId}`
    const owner = new LockCode(randomUUID())
    // The lease deadline is anchored before the lock attempt: a slow lock or
    // buffer write must not arm a suppression window that outlives the lease
    // it is standing in for.
    const leaseDeadline = Date.now() + throttleTtlSeconds * 1000
    const acquired = await this.redisLockProvider.lock(lockKey, throttleTtlSeconds, owner)
    if (signal?.aborted) {
      if (acquired) {
        try {
          await this.redisLockProvider.releaseLease(lockKey, owner)
        } catch {
          this.logger.warn('Could not release cancelled activity throttle', { boxId })
        }
      }
      signal.throwIfAborted()
    }
    if (!acquired) {
      // Another instance holds the throttle lease: the local window must
      // cover only the lease's remaining life, not a fresh full TTL — arming
      // a full window would suppress updates past the lease's expiry, up to
      // 2x the configured throttle. A missing or expiring PTTL arms nothing
      // and leaves the update retryable.
      const remainingMs = await this.throttleLeaseRemainingMs(lockKey)
      return { leaseDeadline: remainingMs > 0 ? Date.now() + remainingMs : Date.now() }
    }
    await this.redis.zadd(REDIS_ACTIVITY_KEY, lastActivityAt.getTime(), boxId)
    return { leaseDeadline }
  }

  /**
   * Read the last activity timestamp for a box.
   *
   * Checks Redis buffer first, falls back to the database.
   */
  async getLastActivityAt(boxId: string): Promise<Date | null> {
    const timestamps = await this.getLastActivityAtMany([boxId])
    return timestamps.get(boxId) ?? null
  }

  /**
   * Read the last activity timestamps for many boxes.
   *
   * Same buffer-before-database precedence as {@link getLastActivityAt}, in two
   * round trips regardless of how many boxes are asked for: one pipelined Redis
   * read, then a single query for the boxes the buffer did not answer. Boxes
   * with no recorded activity are absent from the map.
   */
  async getLastActivityAtMany(boxIds: string[]): Promise<Map<string, Date>> {
    const timestamps = new Map<string, Date>()
    const uniqueBoxIds = [...new Set(boxIds)]
    if (uniqueBoxIds.length === 0) {
      return timestamps
    }

    const pipeline = this.redis.pipeline()
    for (const boxId of uniqueBoxIds) {
      pipeline.zscore(REDIS_ACTIVITY_KEY, boxId)
    }
    // ZMSCORE would be one command, but it needs Redis 6.2; a pipeline reads
    // the same buffer in one round trip against any server version.
    const bufferedScores = await pipeline.exec()

    const unbufferedBoxIds: string[] = []
    uniqueBoxIds.forEach((boxId, index) => {
      const [error, score] = bufferedScores?.[index] ?? [null, null]
      // A per-command failure is raised rather than answered from the database:
      // a single-box ZSCORE failure has always surfaced to the caller.
      if (error) {
        throw error
      }
      if (score === null || score === undefined) {
        unbufferedBoxIds.push(boxId)
        return
      }
      timestamps.set(boxId, new Date(Number(score)))
    })

    if (unbufferedBoxIds.length === 0) {
      return timestamps
    }

    const rows = await this.dataSource.getRepository(BoxLastActivity).findBy({ boxId: In(unbufferedBoxIds) })
    for (const row of rows) {
      if (row.lastActivityAt) {
        timestamps.set(row.boxId, row.lastActivityAt)
      }
    }

    return timestamps
  }

  /**
   * Flush buffered activity timestamps from Redis to the database in bulk.
   * Processes entries in batches to avoid oversized transactions.
   *
   * Frequency must be < 1min to prevent unintended auto-lifecycle actions.
   */
  @Cron(CronExpression.EVERY_10_SECONDS, { name: 'flush-activity-to-db' })
  @LogExecution('flush-activity-to-db')
  @WithInstrumentation()
  async flushActivityToDb(): Promise<void> {
    const lockKey = 'flush-activity-to-db-lock'
    const lockTtl = 30
    const acquired = await this.redisLockProvider.lock(lockKey, lockTtl)
    if (!acquired) {
      return
    }

    try {
      let totalFlushed = 0

      const batchSize = this.configService.getOrThrow('boxActivity.flushBatchSize')
      const maxScore = Date.now()

      const entries = await this.redis.zrangebyscore(REDIS_ACTIVITY_KEY, '-inf', maxScore, 'WITHSCORES')

      if (entries.length === 0) {
        return
      }

      const updates: BoxActivityUpdate[] = []
      for (let i = 0; i < entries.length; i += 2) {
        updates.push({
          boxId: entries[i],
          lastActivityAt: new Date(Number(entries[i + 1])),
        })
      }

      for (let offset = 0; offset < updates.length; offset += batchSize) {
        const batch = updates.slice(offset, offset + batchSize)
        await this.bulkUpsertActivity(batch)
        totalFlushed += batch.length
      }

      await this.redis.zremrangebyscore(REDIS_ACTIVITY_KEY, '-inf', maxScore)

      if (totalFlushed > 0) {
        this.logger.debug(`Flushed ${totalFlushed} activity timestamps to the database`)
      }
    } catch (error) {
      this.logger.error('Error flushing activity timestamps to the database:', error)
    } finally {
      await this.redisLockProvider.unlock(lockKey)
    }
  }

  /**
   * Builds a query to upsert activity timestamps into the database.
   *
   * Uses a conditional upsert that only updates when the incoming timestamp is newer, preventing updates to stale buffered values.
   */
  private buildUpsertQuery(values: BoxActivityUpdate | BoxActivityUpdate[]) {
    // ON CONFLICT names the row already there by the table's own name, and the
    // guard is written against that name by hand: an object-form condition is
    // built against the builder's alias for the target instead, which is the
    // entity's table path — under a non-default schema that is quoted whole,
    // as "schema.box_last_activity", a table no clause of the statement has.
    const conflictTarget = this.dataSource.getMetadata(BoxLastActivity).tableName
    const storedAt = `"${conflictTarget}"."lastActivityAt"`

    return this.dataSource
      .createQueryBuilder()
      .insert()
      .into(BoxLastActivity)
      .values(values)
      .orUpdate(['lastActivityAt'], ['boxId'], {
        overwriteCondition: {
          where: `(${storedAt} IS NULL OR ${storedAt} < EXCLUDED."lastActivityAt")`,
        },
      })
  }

  /**
   * Bulk upserts activity timestamps into the database.
   *
   * In case of FK violations, falls back to individual upserts to skip deleted box(es).
   */
  private async bulkUpsertActivity(updates: BoxActivityUpdate[]): Promise<void> {
    if (updates.length === 0) {
      this.logger.debug('No activity updates to flush')
      return
    }

    try {
      await this.buildUpsertQuery(updates).execute()
    } catch (bulkUpsertError) {
      if (bulkUpsertError.code === '23503') {
        this.logger.warn(
          'Bulk upsert for activity timestamps failed with FK violation, falling back to individual upserts',
        )
        for (const update of updates) {
          try {
            await this.buildUpsertQuery(update).execute()
          } catch (error) {
            if (error.code === '23503') {
              this.logger.warn(`Skipping activity flush for box ${update.boxId} (deleted)`)
            } else {
              throw error
            }
          }
        }
      } else {
        throw bulkUpsertError
      }
    }
  }
}
