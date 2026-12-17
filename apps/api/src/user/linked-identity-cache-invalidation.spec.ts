/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TypedConfigService } from '../config/typed-config.service'
import { LinkedIdentityService } from './linked-identity.service'
import { RESEED_MOVED_KEY_VALIDATION, SET_API_KEY_VALIDATION_IF_ORGANIZATION_ACTIVE } from '../common/utils/api-key'

const withoutLegal = { get: () => undefined } as unknown as TypedConfigService

describe('LinkedIdentityService access cache invalidation', () => {
  function makeService(secondary: { id: string } | null, memberships: unknown[]) {
    const queryBuilder = {
      setLock: () => queryBuilder,
      where: () => queryBuilder,
      getOne: async () => secondary,
    }
    const entityManager = {
      createQueryBuilder: () => queryBuilder,
      findOne: async () => ({ id: 'primary' }),
      find: jest.fn().mockResolvedValue([]),
      query: jest.fn(async (sql: string, params: unknown[]) => {
        if (sql.includes('FROM "organization_user" WHERE "userId" = $1')) {
          return params[0] === 'secondary' ? memberships : []
        }
        if (sql.includes('RETURNING id')) return [[], 0]
        return []
      }),
    }
    const dataSource = {
      transaction: async (operation: (manager: typeof entityManager) => Promise<unknown>) => operation(entityManager),
    }
    const redis = { eval: jest.fn().mockResolvedValue(1), del: jest.fn() }
    const service = new LinkedIdentityService(dataSource as any, redis as any, withoutLegal)
    return { service, redis }
  }

  it('invalidates both users after memberships move', async () => {
    const membership = { organizationId: 'org-1', role: 'member', isDefaultForUser: false }
    const { service, redis } = makeService({ id: 'secondary' }, [membership])

    await service.adopt('primary', 'secondary')

    expect(redis.eval).toHaveBeenCalledTimes(2)
    for (const userId of ['primary', 'secondary']) {
      expect(redis.eval).toHaveBeenCalledWith(
        expect.any(String),
        2,
        `organization-access:generation:organization-user:org-1:${userId}`,
        `organization-user:org-1:${userId}`,
      )
    }
  })

  it('touches no cache when the secondary user no longer exists', async () => {
    const { service, redis } = makeService(null, [])

    await expect(service.adopt('primary', 'secondary')).resolves.toBeUndefined()

    expect(redis.eval).not.toHaveBeenCalled()
    expect(redis.del).not.toHaveBeenCalled()
  })

  it('touches no membership cache when the secondary has nothing to move', async () => {
    const { service, redis } = makeService({ id: 'secondary' }, [])

    await expect(service.adopt('primary', 'secondary')).resolves.toBeUndefined()

    expect(redis.eval).not.toHaveBeenCalled()
  })

  it('reseeds each moved key with a short-lived key-only entry in the same EVAL that drops the cached owner', async () => {
    const movedRow = {
      organizationId: 'org-1',
      userId: 'secondary',
      name: 'ci',
      keyHash: 'hash-1',
      keyPrefix: 'blk_test_',
      keySuffix: 'ci',
      permissions: ['write:boxes'],
      createdAt: new Date('2026-01-01T00:00:00Z'),
      lastUsedAt: null,
      expiresAt: null,
    }
    const ops: string[] = []
    const find = jest.fn().mockResolvedValue([{ ...movedRow }])
    const query = jest.fn(async (sql: string, params: unknown[]) => {
      if (sql.includes('FROM "organization_user" WHERE "userId" = $1')) {
        return params[0] === 'secondary' ? [{ organizationId: 'org-1', role: 'member', isDefaultForUser: false }] : []
      }
      if (sql.includes('RETURNING id')) return [[], 0]
      return []
    })
    const queryBuilder = {
      setLock: () => queryBuilder,
      where: () => queryBuilder,
      getOne: async () => ({ id: 'secondary' }),
    }
    const entityManager = {
      createQueryBuilder: () => queryBuilder,
      findOne: async () => ({ id: 'primary' }),
      find,
      query,
    }
    const dataSource = {
      transaction: async (operation: (manager: typeof entityManager) => Promise<unknown>) => operation(entityManager),
    }
    const redis = {
      set: jest.fn(async (key: string) => {
        ops.push(`set:${key}`)
        return 'OK'
      }),
      del: jest.fn(async (key: string) => {
        ops.push(`del:${key}`)
        return 1
      }),
      eval: jest.fn(async (...args: unknown[]) => {
        ops.push(`eval:${args[2] as string}`)
        return 1
      }),
    }
    const service = new LinkedIdentityService(dataSource as any, redis as any, withoutLegal)

    await service.adopt('primary', 'secondary')

    // The bare entry serves the key at once while the owner is resolved fresh:
    // it carries the new owner and no user, so the next lookup upgrades it. The
    // drop and the reseed are one EVAL, so no fill can land between them; the
    // folded account's id rides along as the fence's stale-owner match. The
    // drop runs inside that EVAL — the outer del only carries the other
    // groups' cache keys, none of which moved here.
    expect(ops[0]).toBe('set:api-key:user-changed:secondary')
    expect(ops[1]).toBe('eval:api-key:validation:v2:hash-1')
    expect(redis.del).not.toHaveBeenCalled()
    const call = redis.eval.mock.calls.find(
      (args) => (args[2] as string) === 'api-key:validation:v2:hash-1',
    ) as unknown[]
    const [script, numKeys, validationKey, orgBlockedKey, revokedKey, legacyKey, payload, ttlMs, previousOwner] = call
    expect(String(script)).toContain('cjson.decode')
    expect(numKeys).toBe(4)
    expect(validationKey).toBe('api-key:validation:v2:hash-1')
    expect(orgBlockedKey).toBe('api-key:org-blocked:org-1')
    expect(revokedKey).toBe('api-key:revoked:hash-1')
    expect(legacyKey).toBe('api-key:validation:hash-1')
    const reseeded = JSON.parse(payload as string)
    expect(reseeded).toEqual(JSON.parse(JSON.stringify({ ...movedRow, userId: 'primary' })))
    expect(reseeded.user).toBeUndefined()
    expect(ttlMs).toBe(60_000)
    expect(previousOwner).toBe('secondary')
  })

  it('tombstones the folded account before the reseeds so a stale fill cannot upgrade the bare entry', async () => {
    const movedRow = {
      organizationId: 'org-1',
      userId: 'secondary',
      name: 'ci',
      keyHash: 'hash-1',
      keyPrefix: 'blk_test_',
      keySuffix: 'ci',
      permissions: ['write:boxes'],
      createdAt: new Date('2026-01-01T00:00:00Z'),
      lastUsedAt: null,
      expiresAt: null,
    }
    const find = jest.fn().mockResolvedValue([{ ...movedRow }])
    const query = jest.fn(async (sql: string, params: unknown[]) => {
      if (sql.includes('FROM "organization_user" WHERE "userId" = $1')) {
        return params[0] === 'secondary' ? [{ organizationId: 'org-1', role: 'member', isDefaultForUser: false }] : []
      }
      if (sql.includes('RETURNING id')) return [[], 0]
      return []
    })
    const queryBuilder = {
      setLock: () => queryBuilder,
      where: () => queryBuilder,
      getOne: async () => ({ id: 'secondary' }),
    }
    const entityManager = {
      createQueryBuilder: () => queryBuilder,
      findOne: async () => ({ id: 'primary' }),
      find,
      query,
    }
    const dataSource = {
      transaction: async (operation: (manager: typeof entityManager) => Promise<unknown>) => operation(entityManager),
    }
    const redis = {
      set: jest.fn().mockResolvedValue('OK'),
      del: jest.fn().mockResolvedValue(1),
      eval: jest.fn().mockResolvedValue(1),
    }
    const service = new LinkedIdentityService(dataSource as any, redis as any, withoutLegal)

    await service.adopt('primary', 'secondary')

    // Issued first on the connection, the tombstone reaches Redis before the
    // reseed EVAL, so any fill still carrying the folded account's owner meets
    // the marker and is skipped with 2 instead of upgrading the bare entry.
    expect(redis.set).toHaveBeenCalledWith('api-key:user-changed:secondary', '1', 'PX', 60_000)
    expect(redis.set.mock.invocationCallOrder[0]).toBeLessThan(redis.eval.mock.invocationCallOrder[0])
  })

  it('drops the legacy entry with the reseed and fences a stale secondary fill', async () => {
    const movedRow = {
      organizationId: 'org-1',
      userId: 'secondary',
      name: 'ci',
      keyHash: 'hash-1',
      keyPrefix: 'blk_test_',
      keySuffix: 'ci',
      permissions: ['write:boxes'],
      createdAt: new Date('2026-01-01T00:00:00Z'),
      lastUsedAt: null,
      expiresAt: null,
    }
    const flat = JSON.stringify({ ...movedRow })
    const values = new Map<string, string>([
      ['api-key:validation:v2:hash-1', flat],
      ['api-key:validation:hash-1', flat],
    ])
    const redis = {
      set: jest.fn(async (key: string, value: string) => (values.set(key, value), 'OK')),
      del: jest.fn(async (...keys: string[]) => keys.filter((key) => values.delete(key)).length),
      eval: jest.fn(async (script: string, _numKeys: number, ...keysAndArgs: unknown[]) => {
        if (script === RESEED_MOVED_KEY_VALIDATION) {
          const [v2, orgBlocked, revoked, legacy, barePayload, , folded] = keysAndArgs as string[]
          if (values.has(orgBlocked) || values.has(revoked)) {
            values.delete(v2)
            values.delete(legacy)
            return 0
          }
          values.delete(legacy)
          const existing = values.get(v2)
          if (existing) {
            const parsed = JSON.parse(existing)
            const owner = parsed?.user?.userId ?? parsed?.userId
            if (owner != null && owner !== folded) return 2
          }
          values.set(v2, barePayload)
          return 1
        }
        if (script === SET_API_KEY_VALIDATION_IF_ORGANIZATION_ACTIVE) {
          const [v2, orgBlocked, revoked, userChanged, legacy, wrappedPayload, , flatPayload] = keysAndArgs as string[]
          if (values.has(orgBlocked) || values.has(revoked)) return 0
          if (values.has(userChanged)) return 2
          values.set(v2, wrappedPayload)
          if (legacy) values.set(legacy, flatPayload)
          return 1
        }
        return 0
      }),
    }
    const find = jest.fn().mockResolvedValue([{ ...movedRow }])
    const query = jest.fn(async (sql: string, params: unknown[]) => {
      if (sql.includes('FROM "organization_user" WHERE "userId" = $1')) {
        return params[0] === 'secondary' ? [{ organizationId: 'org-1', role: 'member', isDefaultForUser: false }] : []
      }
      if (sql.includes('RETURNING id')) return [[], 0]
      return []
    })
    const queryBuilder = {
      setLock: () => queryBuilder,
      where: () => queryBuilder,
      getOne: async () => ({ id: 'secondary' }),
    }
    const entityManager = {
      createQueryBuilder: () => queryBuilder,
      findOne: async () => ({ id: 'primary' }),
      find,
      query,
    }
    const dataSource = {
      transaction: async (operation: (manager: typeof entityManager) => Promise<unknown>) => operation(entityManager),
    }
    const service = new LinkedIdentityService(dataSource as any, redis as any, withoutLegal)

    await service.adopt('primary', 'secondary')

    // The reseed dropped the previous release's flat entry — old replicas must
    // re-resolve the owner from PostgreSQL — and left the bare entry standing.
    expect(values.has('api-key:validation:hash-1')).toBe(false)
    const bare = JSON.parse(values.get('api-key:validation:v2:hash-1') as string)
    expect(bare.userId).toBe('primary')
    expect(bare.user).toBeUndefined()
    expect(values.get('api-key:user-changed:secondary')).toBe('1')

    // A stale fill still carrying the folded account's owner meets the
    // tombstone and is skipped with 2, leaving the bare entry untouched; the
    // flat entry stays gone behind it.
    const fill = (await redis.eval(
      SET_API_KEY_VALIDATION_IF_ORGANIZATION_ACTIVE,
      5,
      'api-key:validation:v2:hash-1',
      'api-key:org-blocked:org-1',
      'api-key:revoked:hash-1',
      'api-key:user-changed:secondary',
      'api-key:validation:hash-1',
      JSON.stringify({
        apiKey: { ...movedRow },
        user: { userId: 'secondary', role: 'user', email: 'ada@example.com' },
      }),
      10_800_000,
      flat,
    )) as number
    expect(fill).toBe(2)
    expect(JSON.parse(values.get('api-key:validation:v2:hash-1') as string)).toEqual(bare)
    expect(values.has('api-key:validation:hash-1')).toBe(false)
  })
})
