/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { InjectRedis } from '@nestjs-modules/ioredis'
import { Injectable, Logger } from '@nestjs/common'
import { Command, Redis } from 'ioredis'
import { randomUUID } from 'crypto'
import { setTimeout as sleep } from 'timers/promises'

type Acquired = boolean

export class LockCode {
  constructor(private readonly code: string) {}

  public getCode(): string {
    return this.code
  }
}

export class LockOwnershipLostError extends Error {}

export async function withRedisTimeout<T>(
  operation: Promise<T>,
  timeoutMs: number,
  timeoutMessage: string,
  signal?: AbortSignal,
): Promise<T> {
  let timeout: ReturnType<typeof setTimeout>
  let onAbort: (() => void) | undefined
  const timeoutPromise = new Promise<never>((_, reject) => {
    timeout = setTimeout(() => reject(new Error(timeoutMessage)), timeoutMs)
    if (signal) {
      onAbort = () => reject(signal.reason)
      if (signal.aborted) onAbort()
      else signal.addEventListener('abort', onAbort, { once: true })
    }
  })

  try {
    return await Promise.race([operation, timeoutPromise])
  } finally {
    clearTimeout(timeout)
    if (onAbort) signal?.removeEventListener('abort', onAbort)
  }
}

export class RedisLockLease {
  private readonly abortController = new AbortController()
  private renewalTimer: ReturnType<typeof setTimeout> | null = null
  private renewal: Promise<void> = Promise.resolve()
  private renewalError: unknown
  private isReleased = false

  constructor(
    private readonly provider: RedisLockProvider,
    private readonly key: string,
    private readonly ttl: number,
    private readonly owner: LockCode,
  ) {
    this.scheduleRenewal()
  }

  get signal(): AbortSignal {
    return this.abortController.signal
  }

  get fencingToken(): string {
    return this.owner.getCode()
  }

  async readCheckpoint(): Promise<string | null> {
    return withRedisTimeout(
      this.provider.readCheckpoint(this.key),
      this.operationTimeoutMs,
      `Redis checkpoint read timed out for ${this.key}`,
    )
  }

  async saveCheckpoint(value: string): Promise<void> {
    await withRedisTimeout(
      this.provider.saveCheckpoint(this.key, this.owner, value),
      this.operationTimeoutMs,
      `Redis checkpoint save timed out for ${this.key}`,
    )
  }

  /** Publish related hash fields in the same Redis transaction that verifies ownership. */
  async publish(fields: Record<string, string>): Promise<void> {
    await withRedisTimeout(
      this.provider.publish(this.key, this.owner, fields),
      this.operationTimeoutMs,
      `Redis publication timed out for ${this.key}`,
    )
  }

  async release(): Promise<void> {
    if (this.isReleased) {
      return
    }
    this.isReleased = true
    if (this.renewalTimer) {
      clearTimeout(this.renewalTimer)
    }
    await this.renewal

    let releaseError: unknown
    try {
      await withRedisTimeout(
        this.provider.releaseLease(this.key, this.owner),
        this.operationTimeoutMs,
        `Redis lock release timed out for ${this.key}`,
      )
    } catch (error) {
      releaseError = error
    }

    if (this.renewalError) {
      throw this.renewalError
    }
    if (releaseError) {
      throw releaseError
    }
  }

  private get operationTimeoutMs(): number {
    // Two renewal attempts and the delay between them finish by 7/8 TTL.
    return Math.min((this.ttl * 1000) / 8, 1000)
  }

  private scheduleRenewal(): void {
    this.renewalTimer = setTimeout(
      () => {
        this.renewal = this.renewWithTimeout()
          .catch((error) => {
            if (error instanceof LockOwnershipLostError) {
              throw error
            }
            if (this.isReleased) {
              return
            }
            return new Promise<void>((resolve) => setTimeout(resolve, this.operationTimeoutMs)).then(() => {
              if (!this.isReleased) {
                return this.renewWithTimeout()
              }
            })
          })
          .catch((error) => {
            this.renewalError = error
            this.abortController.abort(error)
          })
          .then(() => {
            if (!this.isReleased && !this.renewalError) {
              this.scheduleRenewal()
            }
          })
      },
      (this.ttl * 1000) / 2,
    )
  }

  private async renewWithTimeout(): Promise<void> {
    await withRedisTimeout(
      this.provider.renewLease(this.key, this.ttl, this.owner),
      this.operationTimeoutMs,
      `Redis lock renewal timed out for ${this.key}`,
    )
  }
}

export async function withRedisLockLease<T>(
  lease: RedisLockLease,
  operation: (signal: AbortSignal) => Promise<T>,
  onSuppressedReleaseError?: (error: unknown) => void,
): Promise<T> {
  const signal = lease.signal
  let result: T
  try {
    result = await operation(signal)
    signal.throwIfAborted()
  } catch (error) {
    try {
      await lease.release()
    } catch (releaseError) {
      onSuppressedReleaseError?.(releaseError)
    }
    throw error
  }

  await lease.release()
  return result
}

@Injectable()
export class RedisLockProvider {
  private readonly logger = new Logger(RedisLockProvider.name)

  constructor(@InjectRedis() private readonly redis: Redis) {}

  async lock(key: string, ttl: number, code?: LockCode | null): Promise<Acquired> {
    const keyValue = code ? code.getCode() : '1'
    const acquired = await this.redis.set(key, keyValue, 'EX', ttl, 'NX')
    return !!acquired
  }

  async acquireLease(key: string, ttl: number, signal?: AbortSignal): Promise<RedisLockLease | null> {
    signal?.throwIfAborted()
    const owner = new LockCode(randomUUID())
    const acquisition = this.lock(key, ttl, owner).then((acquired) =>
      acquired ? new RedisLockLease(this, key, ttl, owner) : null,
    )
    if (!signal) return acquisition

    let onAbort!: () => void
    const cancelled = new Promise<never>((_, reject) => {
      onAbort = () => reject(signal.reason)
      signal.addEventListener('abort', onAbort, { once: true })
    })
    try {
      const lease = await Promise.race([acquisition, cancelled])
      signal.throwIfAborted()
      return lease
    } catch (error) {
      if (signal.aborted) {
        void acquisition
          .then((lease) => lease?.release())
          .catch((releaseError) =>
            this.logger.error(`Error cleaning up cancelled Redis lock acquisition for ${key}`, releaseError),
          )
      }
      throw error
    } finally {
      signal.removeEventListener('abort', onAbort)
    }
  }

  async readCheckpoint(key: string): Promise<string | null> {
    return this.redis.get(`{${key}}:checkpoint`)
  }

  async saveCheckpoint(key: string, owner: LockCode, value: string): Promise<void> {
    // Progress outlives the lease; an expired owner must not overwrite its successor.
    const saved = (await this.redis.eval(
      `if redis.call('get', KEYS[1]) == ARGV[1] then
        redis.call('set', KEYS[2], ARGV[2])
        return 1
      end
      return 0`,
      2,
      key,
      `{${key}}:checkpoint`,
      owner.getCode(),
      value,
    )) as number
    if (saved !== 1) {
      throw new LockOwnershipLostError(`Cannot save Redis checkpoint for ${key}: ownership was lost`)
    }
  }

  async publish(key: string, owner: LockCode, fields: Record<string, string>): Promise<void> {
    const written = await this.redis.eval(
      `if redis.call('get', KEYS[1]) ~= ARGV[1] then return 0 end
       redis.call('hset', KEYS[2], unpack(ARGV, 2))
       return 1`,
      2,
      key,
      `{${key}}:state`,
      owner.getCode(),
      ...Object.entries(fields).flat(),
    )
    if (written !== 1) throw new LockOwnershipLostError(`Cannot publish Redis state for ${key}: ownership was lost`)
  }

  async renewLease(key: string, ttl: number, owner: LockCode): Promise<void> {
    const renewed = (await this.redis.eval(
      `if redis.call('get', KEYS[1]) == ARGV[1] then
        return redis.call('expire', KEYS[1], ARGV[2])
      end
      return 0`,
      1,
      key,
      owner.getCode(),
      ttl,
    )) as number
    if (renewed !== 1) {
      throw new LockOwnershipLostError(`Cannot renew Redis lock lease for ${key}: ownership was lost`)
    }
  }

  async releaseLease(key: string, owner: LockCode): Promise<void> {
    const released = (await this.redis.eval(
      `if redis.call('get', KEYS[1]) == ARGV[1] then
        return redis.call('del', KEYS[1])
      end
      return 0`,
      1,
      key,
      owner.getCode(),
    )) as number
    if (released !== 1) {
      this.logger.warn(`Redis lock lease for ${key} was no longer owned when released`)
    }
  }

  async waitForLease(key: string, ttl: number, signal: AbortSignal): Promise<RedisLockLease> {
    while (true) {
      signal.throwIfAborted()
      const acquisition = this.acquireLease(key, ttl)
      let onAbort!: () => void
      const cancelled = new Promise<never>((_, reject) => {
        onAbort = () => reject(signal.reason)
        signal.addEventListener('abort', onAbort, { once: true })
      })

      try {
        const lease = await Promise.race([acquisition, cancelled])
        signal.throwIfAborted()
        if (lease) return lease
      } catch (error) {
        if (signal.aborted) {
          void acquisition
            .then((lease) => lease?.release())
            .catch((releaseError) =>
              this.logger.error(`Error cleaning up cancelled Redis lock wait for ${key}`, releaseError),
            )
        }
        throw error
      } finally {
        signal.removeEventListener('abort', onAbort)
      }

      try {
        await sleep(50, undefined, { signal })
      } catch (error) {
        signal.throwIfAborted()
        throw error
      }
    }
  }

  async getCode(key: string): Promise<LockCode | null> {
    // A partial pipeline reply aborts the remaining commands. Keep this GET
    // standalone so ioredis can replay the ownership check on reconnect.
    const command = new Command('get', [key], { keyPrefix: this.redis.options.keyPrefix, replyEncoding: 'utf8' })
    const keyValue = (await this.redis.sendCommand(command)) as string | null
    return keyValue ? new LockCode(keyValue) : null
  }

  async unlock(key: string): Promise<void> {
    await this.redis.del(key)
  }

  async isLocked(key: string): Promise<boolean> {
    const exists = await this.redis.exists(key)
    return exists === 1
  }

  async waitForLock(key: string, ttl: number, timeoutMs: number = 30000): Promise<void> {
    const deadline = Date.now() + timeoutMs
    while (Date.now() < deadline) {
      const acquired = await this.lock(key, ttl)
      if (acquired) return
      await new Promise((resolve) => setTimeout(resolve, 50))
    }
    throw new Error(`waitForLock timed out after ${timeoutMs}ms for key: ${key}`)
  }
}
