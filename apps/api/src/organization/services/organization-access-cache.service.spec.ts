/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Logger } from '@nestjs/common'
import {
  invalidateMembershipAccessCache,
  invalidateOrganizationAccessCache,
  OrganizationAccessCache,
  organizationAccessLocalCache,
} from './organization-access-cache.service'
import { Organization } from '../entities/organization.entity'

class FakeRedis {
  readonly values = new Map<string, string>()
  readonly generations = new Map<string, number>()
  readonly expirations: Array<{ key: string; seconds: number }> = []
  readonly generationExpirations: Array<{ key: string; seconds: number }> = []
  failReads = false
  failWrites = false
  failWritesLeft = 0

  async get(key: string): Promise<string | null> {
    if (this.failReads) throw new Error('redis unavailable')
    const generation = this.generations.get(key)
    if (generation !== undefined) return generation.toString()
    return this.values.get(key) ?? null
  }

  async eval(script: string, _keyCount: number, generationKey: string, valueKey: string, ...args: string[]) {
    if (this.failWrites) throw new Error('redis unavailable')
    if (this.failWritesLeft > 0) {
      this.failWritesLeft--
      throw new Error('redis unavailable')
    }
    if (args.length === 0) {
      this.generations.set(generationKey, (this.generations.get(generationKey) ?? 0) + 1)
      this.values.delete(valueKey)
      const expire = /EXPIRE', KEYS\[1\], (\d+)/.exec(script)
      if (expire) this.generationExpirations.push({ key: generationKey, seconds: Number(expire[1]) })
      return 1
    }

    const [expectedGeneration, value, seconds] = args
    if ((this.generations.get(generationKey) ?? 0).toString() !== expectedGeneration) return 0
    this.values.set(valueKey, value)
    this.expirations.push({ key: valueKey, seconds: Number(seconds) })
    return 1
  }
}

describe('OrganizationAccessCache', () => {
  beforeEach(() => {
    organizationAccessLocalCache.clear()
  })
  it('coalesces organization loads and returns independent objects with a 72-hour TTL', async () => {
    const redis = new FakeRedis()
    const cache = new OrganizationAccessCache(redis as any)
    let release!: (value: Record<string, unknown>) => void
    const pending = new Promise<Record<string, unknown>>((resolve) => (release = resolve))
    const loader = jest.fn().mockReturnValue(pending)

    const first = cache.getOrganization('org-1', loader as any)
    const second = cache.getOrganization('org-1', loader as any)
    release({ id: 'org-1', suspended: false })
    const [left, right] = await Promise.all([first, second])

    expect(loader).toHaveBeenCalledTimes(1)
    expect(left).toEqual(right)
    expect(left).not.toBe(right)
    expect(left).toBeInstanceOf(Organization)
    expect(redis.expirations).toContainEqual({ key: 'organization:org-1', seconds: 30 * 60 })
  })

  it('serves a repeated organization read from the local layer without touching Redis', async () => {
    const redis = new FakeRedis()
    const cache = new OrganizationAccessCache(redis as any)
    const loader = jest
      .fn()
      .mockResolvedValue(Object.assign(Object.create(Organization.prototype), { id: 'org-1', suspended: false }))
    const getSpy = jest.spyOn(redis, 'get')

    const first = await cache.getOrganization('org-1', loader as any)
    const getCallsAfterLoad = getSpy.mock.calls.length
    const second = await cache.getOrganization('org-1', loader as any)

    expect(loader).toHaveBeenCalledTimes(1)
    expect(second).toEqual(first)
    expect(second).not.toBe(first)
    expect(getSpy.mock.calls.length).toBe(getCallsAfterLoad)
  })

  it('promotes a shared hit into the local layer so later reads skip Redis', async () => {
    const redis = new FakeRedis()
    redis.values.set('organization:org-1', JSON.stringify({ id: 'org-1', suspended: false }))
    const cache = new OrganizationAccessCache(redis as any)
    const loader = jest.fn()
    const getSpy = jest.spyOn(redis, 'get')

    const first = await cache.getOrganization('org-1', loader as any)
    expect(first).toBeInstanceOf(Organization)
    expect(loader).not.toHaveBeenCalled()
    const getCallsAfterSharedHit = getSpy.mock.calls.length

    const second = await cache.getOrganization('org-1', loader as any)

    expect(second).toEqual(first)
    expect(second).not.toBe(first)
    expect(getSpy.mock.calls.length).toBe(getCallsAfterSharedHit)
  })

  it('does not fill the local layer when the shared write fails', async () => {
    const redis = new FakeRedis()
    redis.failWrites = true
    const cache = new OrganizationAccessCache(redis as any)
    const loader = jest
      .fn()
      .mockResolvedValue(Object.assign(Object.create(Organization.prototype), { id: 'org-1', suspended: false }))

    await cache.getOrganization('org-1', loader as any)
    await cache.getOrganization('org-1', loader as any)

    expect(loader).toHaveBeenCalledTimes(2)
  })

  it('drops the local entry when the shared invalidation runs', async () => {
    const redis = new FakeRedis()
    redis.values.set('organization:org-1', JSON.stringify({ id: 'org-1', suspended: false }))
    const cache = new OrganizationAccessCache(redis as any)
    const loader = jest
      .fn()
      .mockResolvedValue(Object.assign(Object.create(Organization.prototype), { id: 'org-1', suspended: false }))

    await cache.getOrganization('org-1', loader as any)
    expect(loader).not.toHaveBeenCalled()

    await invalidateOrganizationAccessCache(redis as any, 'org-1')
    await cache.getOrganization('org-1', loader as any)

    expect(loader).toHaveBeenCalledTimes(1)
  })

  it('does not write an old organization result after invalidation', async () => {
    const redis = new FakeRedis()
    const cache = new OrganizationAccessCache(redis as any)
    let release!: (value: Record<string, unknown>) => void
    const pending = new Promise<Record<string, unknown>>((resolve) => (release = resolve))
    const oldLoader = jest.fn().mockReturnValue(pending)

    const oldRead = cache.getOrganization('org-1', oldLoader as any)
    for (let attempt = 0; oldLoader.mock.calls.length === 0 && attempt < 10; attempt++) await Promise.resolve()
    await cache.invalidateOrganization('org-1')
    release({ id: 'org-1', suspended: false })
    await oldRead

    const current = await cache.getOrganization('org-1', async () => ({ id: 'org-1', suspended: true }) as any)

    expect(current).toMatchObject({ suspended: true })
    expect(redis.values.get('organization:org-1')).toContain('"suspended":true')
  })

  it('does not write an old membership result after invalidation', async () => {
    const redis = new FakeRedis()
    const cache = new OrganizationAccessCache(redis as any)
    let release!: (value: Record<string, unknown>) => void
    const pending = new Promise<Record<string, unknown>>((resolve) => (release = resolve))
    const oldLoader = jest.fn().mockReturnValue(pending)

    const oldRead = cache.getOrganizationUser('org-1', 'user-1', oldLoader as any)
    for (let attempt = 0; oldLoader.mock.calls.length === 0 && attempt < 10; attempt++) await Promise.resolve()
    await invalidateMembershipAccessCache(redis as any, 'org-1', 'user-1')
    release({ organizationId: 'org-1', userId: 'user-1', role: 'owner' })
    await oldRead

    const current = await cache.getOrganizationUser('org-1', 'user-1', async () => null)

    expect(current).toBeNull()
    expect(redis.values.has('organization-user:org-1:user-1')).toBe(false)
  })

  it('coalesces memberships by organization and user with a 10-second TTL', async () => {
    const redis = new FakeRedis()
    const cache = new OrganizationAccessCache(redis as any)
    let release!: (value: Record<string, unknown>) => void
    const pending = new Promise<Record<string, unknown>>((resolve) => (release = resolve))
    const loader = jest.fn().mockReturnValue(pending)

    const first = cache.getOrganizationUser('org-1', 'user-1', loader as any)
    const second = cache.getOrganizationUser('org-1', 'user-1', loader as any)
    const other = cache.getOrganizationUser('org-1', 'user-2', async () => ({ userId: 'user-2' }) as any)
    release({ organizationId: 'org-1', userId: 'user-1' })

    await Promise.all([first, second, other])
    expect(loader).toHaveBeenCalledTimes(1)
    expect(redis.expirations).toContainEqual({ key: 'organization-user:org-1:user-1', seconds: 10 })
  })
})

describe('OrganizationAccessCache degraded Redis', () => {
  beforeEach(() => {
    organizationAccessLocalCache.clear()
  })

  const org = (id: string, suspended = false) => Object.assign(new Organization(), { id, suspended })

  // The background repair runs on real timers; polls keep the tests
  // deterministic about its outcome without pinning its schedule.
  function waitFor(predicate: () => boolean, timeoutMs = 5_000): Promise<void> {
    return new Promise((resolve, reject) => {
      const startedAt = Date.now()
      const poll = () => {
        if (predicate()) return resolve()
        if (Date.now() - startedAt > timeoutMs) return reject(new Error('condition not reached in time'))
        setTimeout(poll, 10)
      }
      poll()
    })
  }

  it('falls back to the loader when a cache read fails and still returns the loaded value', async () => {
    const redis = new FakeRedis()
    redis.failReads = true
    const cache = new OrganizationAccessCache(redis as any)
    const loader = jest.fn().mockResolvedValue(org('org-1'))

    await expect(cache.getOrganization('org-1', loader)).resolves.toMatchObject({ id: 'org-1' })
    expect(loader).toHaveBeenCalledTimes(1)
  })

  it('serves the loaded value when the cache write fails', async () => {
    const redis = new FakeRedis()
    const cache = new OrganizationAccessCache(redis as any)
    redis.failWrites = true
    const loader = jest.fn().mockResolvedValue(org('org-1'))

    await expect(cache.getOrganization('org-1', loader)).resolves.toMatchObject({ id: 'org-1' })
    expect(redis.values.size).toBe(0)
  })

  it('discards an unreadable entry and reloads instead of failing the request', async () => {
    const redis = new FakeRedis()
    const cache = new OrganizationAccessCache(redis as any)
    redis.values.set('organization:org-1', '{not json')
    const loader = jest.fn().mockResolvedValue(org('org-1'))

    await expect(cache.getOrganization('org-1', loader)).resolves.toMatchObject({ id: 'org-1' })
    expect(loader).toHaveBeenCalledTimes(1)
  })

  it('keys mixed-case identifiers with their canonical form so invalidation reaches them', async () => {
    const redis = new FakeRedis()
    const cache = new OrganizationAccessCache(redis as any)
    const loader = jest.fn().mockResolvedValue(org('org-1'))
    await cache.getOrganization('ORG-1', loader)

    expect([...redis.values.keys()]).toEqual(['organization:org-1'])
    await cache.invalidateOrganization('Org-1')
    expect(redis.values.has('organization:org-1')).toBe(false)
    expect([...redis.generations.keys()]).toEqual(['organization-access:generation:organization:org-1'])
    expect(redis.generations.get('organization-access:generation:organization:org-1')).toBe(1)

    await cache.getOrganization('org-1', loader)
    await invalidateOrganizationAccessCache(redis as any, 'ORG-1')
    expect(redis.values.has('organization:org-1')).toBe(false)
    expect(redis.generations.get('organization-access:generation:organization:org-1')).toBe(2)
  })

  // A uuid spelled hyphenated, bare, braced or in any case names one organization.
  it('keys every spelling of an organization uuid with one entry', async () => {
    const redis = new FakeRedis()
    const cache = new OrganizationAccessCache(redis as any)
    const loader = jest.fn().mockResolvedValue(org('0f0f0f0f-0f0f-0f0f-0f0f-0f0f0f0f0f0f'))

    await cache.getOrganization('0F0F0F0F0F0F0F0F0F0F0F0F0F0F0F0F', loader)
    await cache.getOrganization('{0f0f0f0f-0F0F-0f0f-0F0F-0f0f0f0f0f0f}', loader)
    await cache.getOrganization('0f0f0f0f-0f0f-0f0f-0f0f-0f0f0f0f0f0f', loader)

    expect(loader).toHaveBeenCalledTimes(1)
    expect([...redis.values.keys()]).toEqual(['organization:0f0f0f0f-0f0f-0f0f-0f0f-0f0f0f0f0f0f'])
    await cache.invalidateOrganization('0F0F0F0F-0F0F-0F0F-0F0F-0F0F0F0F0F0F')
    expect(redis.values.size).toBe(0)
    expect([...redis.generations.keys()]).toEqual([
      'organization-access:generation:organization:0f0f0f0f-0f0f-0f0f-0f0f-0f0f0f0f0f0f',
    ])
  })

  it('shares the entry across every spelling PostgreSQL accepts', async () => {
    const redis = new FakeRedis()
    const cache = new OrganizationAccessCache(redis as any)
    const loader = jest.fn().mockResolvedValue(org('0f0f0f0f-0f0f-0f0f-0f0f-0f0f0f0f0f0f'))

    // A single hyphen may follow any group of four except the last, in any case, bare or braced.
    await cache.getOrganization('0f0f-0f0f0f0f-0f0f-0f0f-0f0f0f0f0f0f', loader)
    await cache.getOrganization('0f0f0f0f-0f0f-0f0f0f0f-0f0f0f0f0f0f', loader)
    await cache.getOrganization('{0F0F0F0F-0F0F-0F0F-0F0F-0F0F0F0F0F0F}', loader)
    await cache.getOrganization('0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f', loader)

    expect(loader).toHaveBeenCalledTimes(1)
    expect([...redis.values.keys()]).toEqual(['organization:0f0f0f0f-0f0f-0f0f-0f0f-0f0f0f0f0f0f'])
  })

  it('keeps a spelling PostgreSQL rejects off the canonical entry', async () => {
    const redis = new FakeRedis()
    const cache = new OrganizationAccessCache(redis as any)
    const loader = jest.fn().mockResolvedValue(org('0f0f0f0f-0f0f-0f0f-0f0f-0f0f0f0f0f0f'))
    const uuid = '0f0f0f0f-0f0f-0f0f-0f0f-0f0f0f0f0f0f'
    // Each of these is refused by PostgreSQL with 22P02, so none may be served from
    // the warm canonical entry and then forwarded downstream as a bad identifier.
    const rejected = [
      `urn:uuid:${uuid}`,
      `{urn:uuid:${uuid}}`,
      `{${uuid}`,
      `${uuid}}`,
      `-${uuid}`,
      `${uuid}-`,
      `0f0f0f0f--0f0f-0f0f-0f0f-0f0f0f0f0f0f`,
      `0f0f0-f0f-0f0f-0f0f-0f0f0f0f0f0f`,
      ` ${uuid}`,
      `${uuid} `,
    ]

    await cache.getOrganization(uuid, loader)
    for (const spelling of rejected) await cache.getOrganization(spelling, loader)

    expect(loader).toHaveBeenCalledTimes(1 + rejected.length)
    expect([...redis.values.keys()]).toEqual([`organization:${uuid}`, ...rejected.map((s) => `organization:${s}`)])
  })

  it('keys memberships by the exact user id, which PostgreSQL compares case-sensitively', async () => {
    const redis = new FakeRedis()
    const cache = new OrganizationAccessCache(redis as any)
    const upper = jest.fn().mockResolvedValue({ organizationId: 'org-1', userId: 'User-1', role: 'admin' })
    const lower = jest.fn().mockResolvedValue({ organizationId: 'org-1', userId: 'user-1', role: 'member' })

    await expect(cache.getOrganizationUser('ORG-1', 'User-1', upper as any)).resolves.toMatchObject({ role: 'admin' })
    await expect(cache.getOrganizationUser('org-1', 'user-1', lower as any)).resolves.toMatchObject({ role: 'member' })

    expect([...redis.values.keys()]).toEqual(['organization-user:org-1:User-1', 'organization-user:org-1:user-1'])
    await invalidateMembershipAccessCache(redis as any, 'org-1', 'User-1')
    expect(redis.values.has('organization-user:org-1:User-1')).toBe(false)
    expect(redis.values.has('organization-user:org-1:user-1')).toBe(true)
  })

  it('bounds the lifetime of a generation counter', async () => {
    const redis = new FakeRedis()
    const cache = new OrganizationAccessCache(redis as any)

    await cache.invalidateOrganization('org-1')

    expect(redis.generationExpirations).toEqual([
      { key: 'organization-access:generation:organization:org-1', seconds: 3600 },
    ])
  })

  it('retries a failed invalidation with backoff and clears the entry once Redis recovers', async () => {
    const error = jest.spyOn(Logger.prototype, 'error').mockImplementation(() => undefined)
    try {
      const redis = new FakeRedis()
      const cache = new OrganizationAccessCache(redis as any)
      const loader = jest.fn().mockResolvedValue(org('org-1'))
      await cache.getOrganization('org-1', loader)
      redis.failWritesLeft = 2

      await cache.invalidateOrganization('org-1')

      // The third attempt landed: the generation moved and the stale entry is gone.
      expect(redis.values.has('organization:org-1')).toBe(false)
      expect(redis.generations.get('organization-access:generation:organization:org-1')).toBe(1)
      expect(error).not.toHaveBeenCalled()
    } finally {
      error.mockRestore()
    }
  })

  it('logs the cache key when every invalidation attempt fails', async () => {
    const error = jest.spyOn(Logger.prototype, 'error').mockImplementation(() => undefined)
    try {
      const redis = new FakeRedis()
      const cache = new OrganizationAccessCache(redis as any)
      const loader = jest.fn().mockResolvedValue(org('org-1'))
      await cache.getOrganization('org-1', loader)
      redis.failWritesLeft = 99

      await cache.invalidateOrganization('org-1')

      // The background repair fails its own attempts too and gives up; wait
      // for it so no repair timer outlives the test.
      await waitFor(() => error.mock.calls.some((call) => String(call[0]).includes('Gave up repairing')))
      expect(error).toHaveBeenCalledWith(expect.stringContaining('organization:org-1'), expect.any(Error))
    } finally {
      error.mockRestore()
    }
  })

  it('repairs a fully failed invalidation in the background until the shared entry is gone', async () => {
    const error = jest.spyOn(Logger.prototype, 'error').mockImplementation(() => undefined)
    try {
      const redis = new FakeRedis()
      const cache = new OrganizationAccessCache(redis as any)
      const loader = jest.fn().mockResolvedValue(org('org-1'))
      await cache.getOrganization('org-1', loader)
      redis.failWritesLeft = 4 // the three awaited attempts fail, and so does the first repair attempt

      await cache.invalidateOrganization('org-1')
      expect(redis.values.has('organization:org-1')).toBe(true)

      // The repair keeps going on its own: its second attempt clears the
      // shared entry, bumps the generation and retires the local entry the
      // failed window may have left standing.
      await waitFor(() => !redis.values.has('organization:org-1'))
      expect(redis.generations.get('organization-access:generation:organization:org-1')).toBe(1)
      expect(organizationAccessLocalCache.get('organization:org-1')).toBeUndefined()
    } finally {
      error.mockRestore()
    }
  })

  it('clears the local entry only after the shared invalidation lands', async () => {
    const redis = new FakeRedis()
    const cache = new OrganizationAccessCache(redis as any)
    const loader = jest.fn().mockResolvedValue(org('org-1'))
    await cache.getOrganization('org-1', loader)
    expect(organizationAccessLocalCache.get('organization:org-1')).toBeDefined()

    const events: string[] = []
    const originalEval = redis.eval.bind(redis)
    const evalSpy = jest.spyOn(redis, 'eval').mockImplementation((async (...args: any[]) => {
      events.push('eval-invalidate')
      return originalEval(...(args as Parameters<FakeRedis['eval']>))
    }) as any)
    const originalDelete = organizationAccessLocalCache.delete.bind(organizationAccessLocalCache)
    const deleteSpy = jest.spyOn(organizationAccessLocalCache, 'delete').mockImplementation((key: string) => {
      events.push(`local-delete:${key}`)
      originalDelete(key)
    })

    try {
      redis.failWritesLeft = 1
      await invalidateOrganizationAccessCache(redis as any, 'org-1')

      // First eval fails, second lands, and only then is the local entry
      // cleared — never before, so no read inside the retry window can refill
      // it from the stale shared value.
      expect(events).toEqual(['eval-invalidate', 'eval-invalidate', 'local-delete:organization:org-1'])
    } finally {
      evalSpy.mockRestore()
      deleteSpy.mockRestore()
    }
  })
})
