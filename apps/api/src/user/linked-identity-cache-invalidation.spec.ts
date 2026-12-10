/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { LinkedIdentityService } from './linked-identity.service'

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
    const service = new LinkedIdentityService(dataSource as any, redis as any)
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

  it('reseeds each moved key with a short-lived key-only entry after dropping the cached owner', async () => {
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
    const query = jest.fn(async (sql: string, params: unknown[]) => {
      if (sql.includes('FROM "organization_user" WHERE "userId" = $1')) {
        return params[0] === 'secondary'
          ? [{ organizationId: 'org-1', role: 'member', isDefaultForUser: false }]
          : []
      }
      if (sql.includes('FROM "api_key" WHERE "userId" IN')) return [{ ...movedRow }]
      if (sql.includes('RETURNING id')) return [[], 0]
      return []
    })
    const queryBuilder = { setLock: () => queryBuilder, where: () => queryBuilder, getOne: async () => ({ id: 'secondary' }) }
    const entityManager = { createQueryBuilder: () => queryBuilder, findOne: async () => ({ id: 'primary' }), query }
    const dataSource = { transaction: async (operation: (manager: typeof entityManager) => Promise<unknown>) => operation(entityManager) }
    const redis = {
      del: jest.fn(async (key: string) => {
        ops.push(`del:${key}`)
        return 1
      }),
      eval: jest.fn(async (...args: unknown[]) => {
        ops.push(`eval:${args[2] as string}`)
        return 1
      }),
    }
    const service = new LinkedIdentityService(dataSource as any, redis as any)

    await service.adopt('primary', 'secondary')

    // The bare entry serves the key at once while the owner is resolved fresh:
    // it carries the new owner and no user, so the next lookup upgrades it.
    // The owner is dropped and reseeded before the membership caches update.
    expect(ops.slice(0, 2)).toEqual(['del:api-key:validation:v2:hash-1', 'eval:api-key:validation:v2:hash-1'])
    const call = redis.eval.mock.calls.find(
      (args) => (args[2] as string) === 'api-key:validation:v2:hash-1',
    ) as unknown[]
    const [, numKeys, validationKey, orgBlockedKey, revokedKey, payload, ttlMs] = call
    expect(numKeys).toBe(3)
    expect(validationKey).toBe('api-key:validation:v2:hash-1')
    expect(orgBlockedKey).toBe('api-key:org-blocked:org-1')
    expect(revokedKey).toBe('api-key:revoked:hash-1')
    const reseeded = JSON.parse(payload as string)
    expect(reseeded).toEqual(JSON.parse(JSON.stringify({ ...movedRow, userId: 'primary' })))
    expect(reseeded.user).toBeUndefined()
    expect(ttlMs).toBe(60_000)
  })
})
