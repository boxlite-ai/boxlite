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
})
