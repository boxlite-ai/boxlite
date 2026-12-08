/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { randomUUID } from 'node:crypto'
import Redis from 'ioredis'
import { BoxLookupCacheInvalidationService } from './box-lookup-cache-invalidation.service'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'

const describeIfRedis = process.env.REDIS_HOST ? describe : describe.skip

// Executes WRITE_EXEC_SNAPSHOT against a real Redis so the Lua guard is
// verified end-to-end instead of via script-text matching.
describeIfRedis('BoxLookupCacheInvalidationService write-through (real Redis)', () => {
  const base = (boxId: string) => ({
    id: boxId,
    organizationId: 'org-1',
    name: 'my-box',
    runnerId: 'runner-1',
    state: BoxState.STARTED,
    desiredState: BoxDesiredState.STARTED,
    pending: false,
    autoResume: true,
    autoStop: 0,
  })
  const at = (iso: string) => new Date(iso)

  let redis: Redis
  let service: BoxLookupCacheInvalidationService

  beforeAll(async () => {
    redis = new Redis({
      host: process.env.REDIS_HOST,
      port: Number(process.env.REDIS_PORT || 6379),
      username: process.env.REDIS_USERNAME || undefined,
      password: process.env.REDIS_PASSWORD || undefined,
      lazyConnect: true,
      connectTimeout: 2_000,
      maxRetriesPerRequest: 1,
      retryStrategy: null,
    })
    await redis.connect()
    service = new BoxLookupCacheInvalidationService({ queryResultCache: { remove: async () => undefined } } as any, redis)
  })

  afterAll(async () => {
    redis.disconnect()
  })

  it('keeps a newer ready projection when an older ready write-through arrives', async () => {
    const boxId = randomUUID()
    await service.invalidate({ ...base(boxId), updatedAt: at('2026-12-08T00:00:10Z') })
    await service.invalidate({ ...base(boxId), updatedAt: at('2026-12-08T00:00:00Z') })

    await expect(service.getStartedExecSnapshot(boxId, 'org-1')).resolves.toMatchObject({
      updatedAt: Date.parse('2026-12-08T00:00:10Z'),
    })
  })

  it('lands a STOP write-through even when its timestamp is older than the ready snapshot', async () => {
    const boxId = randomUUID()
    await service.invalidate({ ...base(boxId), updatedAt: at('2026-12-08T00:00:10Z') })
    await service.invalidate({
      ...base(boxId),
      state: BoxState.STOPPING,
      pending: true,
      updatedAt: at('2026-12-08T00:00:00Z'),
    })

    // Not-ready projection must win: admission falls back to PostgreSQL.
    await expect(service.getStartedExecSnapshot(boxId, 'org-1')).resolves.toBeNull()
    expect(JSON.parse((await redis.get(`box:exec-snapshot:v1:${boxId}`))!)).toMatchObject({
      state: BoxState.STOPPING,
      pending: true,
    })
  })

  it('rejects a stale ready write-through that would resurrect a stopped box', async () => {
    const boxId = randomUUID()
    await service.invalidate({
      ...base(boxId),
      state: BoxState.STOPPING,
      pending: true,
      updatedAt: at('2026-12-08T00:00:10Z'),
    })
    await service.invalidate({ ...base(boxId), updatedAt: at('2026-12-08T00:00:00Z') })

    await expect(service.getStartedExecSnapshot(boxId, 'org-1')).resolves.toBeNull()
    expect(JSON.parse((await redis.get(`box:exec-snapshot:v1:${boxId}`))!)).toMatchObject({
      state: BoxState.STOPPING,
    })
  })

  it('keeps the newest runner projection for ready-to-ready updates', async () => {
    const boxId = randomUUID()
    await service.invalidate({ ...base(boxId), runnerId: 'runner-1', updatedAt: at('2026-12-08T00:00:10Z') })
    await service.invalidate({ ...base(boxId), runnerId: 'runner-2', updatedAt: at('2026-12-08T00:00:20Z') })

    await expect(service.getStartedExecSnapshot(boxId, 'org-1')).resolves.toMatchObject({ runnerId: 'runner-2' })
  })

  it('accepts a pending write-through whose timestamp equals the ready snapshot', async () => {
    const boxId = randomUUID()
    await service.invalidate({ ...base(boxId), updatedAt: at('2026-12-08T00:00:10Z') })
    await service.invalidate({ ...base(boxId), pending: true, updatedAt: at('2026-12-08T00:00:10Z') })

    await expect(service.getStartedExecSnapshot(boxId, 'org-1')).resolves.toBeNull()
  })
})
