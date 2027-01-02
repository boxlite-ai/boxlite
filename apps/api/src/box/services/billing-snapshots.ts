/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { InjectRedis } from '@nestjs-modules/ioredis'
import { Injectable } from '@nestjs/common'
import { randomUUID } from 'node:crypto'
import Redis from 'ioredis'
import { RedisLockLease, withRedisTimeout } from '../common/redis-lock.provider'

export const COLLECTION_LOCK = 'commerce-billing-collection'
// This lease owns the existing (createdAt, id) stop cursor.
export const STOP_LOCK = 'commerce-billing-state'
export const COLLECTION_STATE = `{${COLLECTION_LOCK}}:state`
const STOP_STATE = `{${STOP_LOCK}}:state`

export interface AdmissionSnapshot {
  version: string
  publishedAt: string
  negativeOrganizationIds: string[]
}

export interface StopBatch {
  id: string
  startedAt: number
  observedAt: string
  negative: [organizationId: string, evaluatedAt: string][]
}

export interface BalanceChanges {
  exhausted: string[]
  restored: string[]
}

@Injectable()
export class BillingSnapshots {
  constructor(@InjectRedis() private readonly redis: Redis) {}

  private read<T>(request: Promise<T>): Promise<T> {
    return withRedisTimeout(request, 1_000, 'Billing snapshot read timed out')
  }

  async nextPollAt(): Promise<number> {
    return Number(await this.read(this.redis.hget(COLLECTION_STATE, 'nextPollAt')))
  }

  async admission(knownVersion?: string): Promise<AdmissionSnapshot | 'unchanged' | null> {
    const version = await this.read(this.redis.hget(COLLECTION_STATE, 'version'))
    if (!version) return null
    if (version === knownVersion) return 'unchanged'
    // A publisher can run between the two reads. Return the version belonging to the list.
    const [actualVersion, publishedAt, members] = await this.read(
      this.redis.hmget(COLLECTION_STATE, 'version', 'publishedAt', 'negativeOrganizationIds'),
    )
    if (!actualVersion || !publishedAt || !members) throw new Error('Incomplete billing admission snapshot')
    const ids: unknown = JSON.parse(members)
    if (!Array.isArray(ids) || !ids.every((id) => typeof id === 'string' && id.length > 0)) {
      throw new Error('Invalid billing admission snapshot')
    }
    return { version: actualVersion, publishedAt, negativeOrganizationIds: ids }
  }

  /** The first snapshot has nothing to compare with, so it reports no change. */
  async publish(
    lease: RedisLockLease,
    batch: StopBatch,
    recovered: string[],
    nextPollAt: number,
  ): Promise<BalanceChanges> {
    const previous = await this.admission()
    const oldIds = previous && previous !== 'unchanged' ? previous.negativeOrganizationIds : []
    const ids = new Set(oldIds)
    for (const [org] of batch.negative) ids.add(org)
    for (const org of recovered) ids.delete(org)
    const fields: Record<string, string> = {
      nextPollAt: String(nextPollAt),
      lastSuccessfulAt: batch.observedAt,
      batchId: batch.id,
      batch: JSON.stringify(batch),
    }
    const known = new Set(oldIds)
    const exhausted = [...ids].filter((id) => !known.has(id))
    const restored = oldIds.filter((id) => !ids.has(id))
    if (!previous || exhausted.length || restored.length) {
      fields.version = randomUUID()
      fields.publishedAt = new Date().toISOString()
      fields.negativeOrganizationIds = JSON.stringify([...ids])
    }
    await lease.publish(fields)
    return previous ? { exhausted, restored } : { exhausted: [], restored: [] }
  }

  async pendingBatch(): Promise<StopBatch | null> {
    const [batchId, done] = await Promise.all([
      this.currentBatchId(),
      this.read(this.redis.hget(STOP_STATE, 'completedBatch')),
    ])
    if (!batchId || batchId === done) return null
    const data = await this.read(this.redis.hget(COLLECTION_STATE, 'batch'))
    return data ? JSON.parse(data) : null
  }

  currentBatchId(): Promise<string | null> {
    return this.read(this.redis.hget(COLLECTION_STATE, 'batchId'))
  }
}
