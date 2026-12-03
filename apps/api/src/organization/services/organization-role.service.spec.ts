/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { OrganizationResourcePermission } from '../enums/organization-resource-permission.enum'
import { OrganizationRole } from '../entities/organization-role.entity'
import { OrganizationRoleService } from './organization-role.service'

const role = (users: Array<{ organizationId: string; userId: string }>) =>
  Object.assign(new OrganizationRole(), { id: 'role-1', organizationId: 'org-1', isGlobal: false, users })

const MEMBERS = [
  { organizationId: 'org-1', userId: 'user-1' },
  { organizationId: 'org-1', userId: 'user-2' },
]

// The service only reads and writes the role repository and Redis; the rest of the
// constructor is unused stubs.
function makeService(found: OrganizationRole | null) {
  const organizationRoleRepository = {
    findOne: jest.fn().mockResolvedValue(found),
    save: jest.fn().mockImplementation((saved: OrganizationRole) => Promise.resolve(saved)),
    remove: jest.fn().mockResolvedValue(undefined),
  }
  const redis = { eval: jest.fn().mockResolvedValue(1) }
  const service = new OrganizationRoleService(organizationRoleRepository as never)
  ;(service as any).redis = redis
  return { service, organizationRoleRepository, redis }
}

// eval(script, 2, generationKey, cacheKey): keep the two key arguments.
const membershipInvalidations = (redis: { eval: jest.Mock }) => redis.eval.mock.calls.map((call) => call.slice(2))

describe('OrganizationRoleService access cache invalidation', () => {
  it('invalidates every member holding the role after its permissions change', async () => {
    const { service, redis } = makeService(role(MEMBERS))

    await service.update('org-1', 'role-1', {
      name: 'ops',
      description: '',
      permissions: [OrganizationResourcePermission.WRITE_BOXES],
    })

    expect(membershipInvalidations(redis).sort()).toEqual([
      ['organization-access:generation:organization-user:org-1:user-1', 'organization-user:org-1:user-1'],
      ['organization-access:generation:organization-user:org-1:user-2', 'organization-user:org-1:user-2'],
    ])
  })

  it('invalidates every member holding the role after it is deleted', async () => {
    const { service, redis } = makeService(role(MEMBERS))

    await service.delete('org-1', 'role-1')

    expect(membershipInvalidations(redis)).toHaveLength(2)
  })

  it('touches no cache when the role has no assigned members', async () => {
    const { service, redis } = makeService(role([]))

    await service.update('org-1', 'role-1', { name: 'ops', description: '', permissions: [] })

    expect(redis.eval).not.toHaveBeenCalled()
  })

  it('leaves the cache alone when a global role update is refused', async () => {
    const { service, redis } = makeService(Object.assign(role(MEMBERS), { isGlobal: true }))

    await expect(service.update('org-1', 'role-1', { name: 'ops', description: '', permissions: [] })).rejects.toThrow(
      'Global roles cannot be updated',
    )

    expect(redis.eval).not.toHaveBeenCalled()
  })
})
