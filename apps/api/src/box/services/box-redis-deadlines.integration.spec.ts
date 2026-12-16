/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ConfigService } from '@nestjs/config'
import { randomUUID } from 'node:crypto'
import { setTimeout as delay } from 'node:timers/promises'
import Redis from 'ioredis'
import { configuration } from '../../config/configuration'
import { TypedConfigService } from '../../config/typed-config.service'
import { RedisLockProvider } from '../common/redis-lock.provider'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxCreationAdmissionUnavailableError } from '../errors/box-creation-limit.error'
import { getStateChangeLockKey } from '../utils/lock-key.util'
import { BoxAutoResumeService } from './box-auto-resume.service'
import { BoxCreationQuotaService } from './box-creation-quota.service'

const describeIfRedis = process.env.REDIS_HOST ? describe : describe.skip

describeIfRedis('Box writes with delayed Redis replies', () => {
  const config = new TypedConfigService(new ConfigService(configuration))
  const org = randomUUID()
  const boxId = randomUUID()
  const quotaKey = `box:quota:{${org}}`
  const leaseKey = `${quotaKey}:reconcile`
  let redis: Redis
  let locks: RedisLockProvider

  beforeEach(async () => {
    redis = new Redis(config.getRedisConfig({ lazyConnect: true, retryStrategy: null }))
    await redis.connect()
    locks = new RedisLockProvider(redis)
  })

  afterEach(async () => {
    redis.stream.resume()
    try {
      await redis.del(
        `${quotaKey}:count`,
        `${quotaKey}:ready`,
        `${quotaKey}:boxes`,
        leaseKey,
        getStateChangeLockKey(boxId),
      )
    } finally {
      redis.disconnect()
    }
  })

  // Redis still applies writes while this client cannot see their replies.
  function delayReplies() {
    const stream = redis.stream
    stream.pause()
    return delay(1_200).then(() => stream.resume())
  }

  it('releases the timed-out reservation so the next create can take the only slot', async () => {
    const quota = new BoxCreationQuotaService(redis, {} as never, config, locks)
    await redis.mset(`${quotaKey}:count`, '0', `${quotaKey}:ready`, '1')
    const resumed = delayReplies()
    await expect(quota.reserveExisting(org, boxId, 1)).rejects.toBeInstanceOf(BoxCreationAdmissionUnavailableError)
    await resumed
    await expect(quota.reserveExisting(org, randomUUID(), 1)).resolves.toBeUndefined()
  })

  it('releases a repair lease whose reply arrives after cancellation', async () => {
    const controller = new AbortController()
    const resumed = delayReplies()
    const lease = locks.acquireLease(leaseKey, 60, controller.signal)
    controller.abort()
    await expect(lease).rejects.toMatchObject({ name: 'AbortError' })
    await resumed
    for (let i = 0; i < 20 && (await redis.exists(leaseKey)); i++) await delay(10)
    expect(await redis.exists(leaseKey)).toBe(0)
  })

  it('waits for startup after a slow unlock reply', async () => {
    const box = { id: boxId, state: BoxState.STARTING, desiredState: BoxDesiredState.STARTED }
    const waitForStarted = jest.fn()
    const service = new BoxAutoResumeService(
      {
        ensureStartedForProxy: async () => {
          void delayReplies()
          return box
        },
      } as never,
      { waitForStarted } as never,
      { assertOrganizationIsNotSuspended: jest.fn() } as never,
      locks,
    )
    await service.ensureReady(box, { id: org } as never)
    expect(waitForStarted).toHaveBeenCalledTimes(1)
  })
})
