/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID } from 'node:crypto'
import Redis from 'ioredis'
import { LockOwnershipLostError, RedisLockProvider } from '../common/redis-lock.provider'
import { BillingSnapshots, COLLECTION_LOCK, COLLECTION_STATE, StopBatch } from './billing-snapshots'

const describeIfRedis = process.env.REDIS_HOST ? describe : describe.skip

describeIfRedis('Billing admission publication (real Redis)', () => {
  let redis: Redis
  let locks: RedisLockProvider
  let snapshots: BillingSnapshots

  beforeAll(async () => {
    redis = new Redis({
      host: process.env.REDIS_HOST,
      port: Number(process.env.REDIS_PORT || 6379),
      password: process.env.REDIS_PASSWORD,
      username: process.env.REDIS_USERNAME || undefined,
      keyPrefix: `billing-snapshot-test:${randomUUID()}:`,
      lazyConnect: true,
    })
    await redis.connect()
    snapshots = new BillingSnapshots(redis)
    locks = new RedisLockProvider(redis)
  })
  afterEach(async () => {
    await redis.del(COLLECTION_LOCK, COLLECTION_STATE)
  })
  afterAll(() => redis?.disconnect())

  it('publishes the first empty set, retains missing or errored members and accepts explicit recovery', async () => {
    const lease = await locks.acquireLease(COLLECTION_LOCK, 30)
    expect(lease).not.toBeNull()
    let clock = Date.now()
    async function publish(negative: string[], recovered: string[]) {
      const observedAt = new Date(++clock).toISOString()
      const batch: StopBatch = {
        id: randomUUID(),
        startedAt: clock - 2,
        observedAt,
        negative: negative.map((org) => [org, observedAt]),
      }
      await snapshots.publish(lease!, batch, recovered, clock + 30_000)
      return batch
    }
    try {
      expect(await snapshots.admission()).toBeNull()
      await publish([], [])
      expect(await snapshots.nextPollAt()).toBe(clock + 30_000)
      const baseline = await snapshots.admission()
      expect(baseline).toMatchObject({ version: expect.any(String), negativeOrganizationIds: [] })
      await publish(['A'], ['B'])
      const [version, publishedAt] = await redis.hmget(COLLECTION_STATE, 'version', 'publishedAt')
      expect(await snapshots.admission()).toMatchObject({ version, negativeOrganizationIds: ['A'] })
      for (const repeated of [[], ['A'], []]) {
        const batch = await publish(repeated, ['B'])
        expect(await snapshots.pendingBatch()).toEqual(batch)
        expect(await redis.hmget(COLLECTION_STATE, 'version', 'publishedAt', 'lastSuccessfulAt')).toEqual([
          version,
          publishedAt,
          batch.observedAt,
        ])
      }
      const fullRead = jest.spyOn(redis, 'hmget')
      expect(await snapshots.admission(version!)).toBe('unchanged')
      expect(fullRead).not.toHaveBeenCalled()
      fullRead.mockRestore()
      await publish([], ['A', 'B'])
      expect(await snapshots.admission(version!)).toMatchObject({
        version: expect.not.stringMatching(version!),
        negativeOrganizationIds: [],
      })
    } finally {
      await lease!.release()
    }
  })

  it('reports each organization once when its balance runs out and once when it recovers', async () => {
    const lease = await locks.acquireLease(COLLECTION_LOCK, 30)
    if (!lease) throw new Error('The collection lock is already held')
    const publish = (negative: string[], recovered: string[]) => {
      const observedAt = new Date().toISOString()
      const batch = {
        id: randomUUID(),
        startedAt: Date.now(),
        observedAt,
        negative: negative.map((id) => [id, observedAt]),
      }
      return snapshots.publish(lease, batch as StopBatch, recovered, Date.now() + 30_000)
    }
    try {
      // Organizations already out of balance at the first snapshot did not just run out.
      expect(await publish(['A'], [])).toEqual({ exhausted: [], restored: [] })
      expect(await publish(['A', 'B'], [])).toEqual({ exhausted: ['B'], restored: [] })
      expect(await publish(['A', 'B'], [])).toEqual({ exhausted: [], restored: [] })
      // An organization whose balance cannot be read is in neither list.
      expect(await publish(['A'], [])).toEqual({ exhausted: [], restored: [] })
      expect(await publish(['C'], ['A', 'B', 'D'])).toEqual({ exhausted: ['C'], restored: ['A', 'B'] })
      expect(await publish([], ['A', 'B', 'C'])).toEqual({ exhausted: [], restored: ['C'] })
    } finally {
      await lease.release()
    }
  })

  it('rejects incomplete snapshots and invalid organization lists read from Redis', async () => {
    await redis.hset(COLLECTION_STATE, 'version', 'v1')
    await expect(snapshots.admission()).rejects.toThrow('Incomplete billing admission snapshot')
    await redis.hset(COLLECTION_STATE, 'publishedAt', new Date().toISOString())
    await expect(snapshots.admission()).rejects.toThrow('Incomplete billing admission snapshot')
    for (const invalid of ['org', [''], [17]]) {
      await redis.hset(COLLECTION_STATE, 'negativeOrganizationIds', JSON.stringify(invalid))
      await expect(snapshots.admission()).rejects.toThrow('Invalid billing admission snapshot')
    }
  })

  it('rejects a stale publisher at commit without changing the successor’s version, batch or freshness', async () => {
    const old = await locks.acquireLease(COLLECTION_LOCK, 30)
    expect(old).not.toBeNull()
    await old!.release()
    const current = await locks.acquireLease(COLLECTION_LOCK, 30)
    expect(current).not.toBeNull()
    const batch: StopBatch = {
      id: randomUUID(),
      startedAt: Date.now(),
      observedAt: new Date().toISOString(),
      negative: [],
    }
    try {
      await snapshots.publish(current!, batch, [], Date.now() + 30_000)
      const original = await redis.hgetall(COLLECTION_STATE)
      await expect(
        snapshots.publish(old!, { ...batch, id: 'stale', negative: [['A', batch.observedAt]] }, [], 0),
      ).rejects.toThrow(LockOwnershipLostError)
      expect(await redis.hgetall(COLLECTION_STATE)).toEqual(original)
    } finally {
      await current!.release()
    }
  })
})
