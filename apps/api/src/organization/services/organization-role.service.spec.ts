/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { OrganizationResourcePermission } from '../enums/organization-resource-permission.enum'
import { TransactionalEvent } from '../../common/events/transactional.event'
import { OrganizationRole } from '../entities/organization-role.entity'
import { OrganizationRoleService } from './organization-role.service'

const role = (users: Array<{ organizationId: string; userId: string }>) =>
  Object.assign(new OrganizationRole(), {
    id: 'role-1',
    organizationId: 'org-1',
    isGlobal: false,
    permissions: [],
    users,
  })

const MEMBERS = [
  { organizationId: 'org-1', userId: 'user-1' },
  { organizationId: 'org-1', userId: 'user-2' },
]

// The service only reads and writes roles and Redis here: these members lose nothing, so
// no event is sent. The controller's integration suite covers lost permissions.
function makeService(found: OrganizationRole | null, eventEmitter: unknown = {}) {
  const manager = {
    query: jest.fn(),
    findOne: jest.fn(async (entity: unknown) => (entity === OrganizationRole ? found : null)),
    find: jest.fn().mockResolvedValue([]),
    save: jest.fn(async (_entity: unknown, saved: OrganizationRole) => saved),
  }
  const organizationRoleRepository = {
    findOne: jest.fn().mockResolvedValue(found),
    existsBy: jest.fn().mockResolvedValue(true),
    manager: { transaction: jest.fn(async (operation) => operation(manager)) },
  }
  const redis = { eval: jest.fn().mockResolvedValue(1) }
  const service = new OrganizationRoleService(organizationRoleRepository as never, eventEmitter as never)
  ;(service as any).redis = redis
  return { service, organizationRoleRepository, redis, manager }
}

// The row that the conditional role delete returns.
const GONE = { permissions: [] }

// One delete attempt runs three statements: the assignment delete returns the
// memberships that lost the role, the invitation delete returns nothing, and the
// conditional role delete returns the role row or nothing when an assignment landed
// in between. Each comes back from the driver as [rows, rowCount]. `attempts` gives
// those outcomes for each attempt in order.
function deleteStatements(manager: { query: jest.Mock }, attempts: Array<[memberships: unknown[], gone: unknown[]]>) {
  const results = attempts.flatMap(([memberships, gone]) => [
    [memberships, memberships.length],
    [[], 0],
    [gone, gone.length],
  ])
  const statement = async () => results.shift()
  manager.query.mockImplementation(statement)
  return statement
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

  it('invalidates every member that lost the role after it is deleted, in one attempt', async () => {
    const { service, redis, manager, organizationRoleRepository } = makeService(role(MEMBERS))
    deleteStatements(manager, [[MEMBERS, [GONE]]])

    await service.delete('org-1', 'role-1')

    expect(membershipInvalidations(redis)).toHaveLength(2)
    expect(organizationRoleRepository.manager.transaction).toHaveBeenCalledTimes(1)
    expect(organizationRoleRepository.existsBy).not.toHaveBeenCalled()
    expect(manager.query.mock.calls[0][0]).toMatch(
      /^DELETE FROM organization_role_assignment WHERE "roleId" = \$1 RETURNING/,
    )
  })

  it('retries when an assignment lands during the delete and invalidates that membership too', async () => {
    const { service, redis, manager, organizationRoleRepository } = makeService(role(MEMBERS))
    const late = { organizationId: 'org-1', userId: 'late-user' }
    deleteStatements(manager, [
      [MEMBERS, []],
      [[...MEMBERS, late], [GONE]],
    ])

    await service.delete('org-1', 'role-1')

    expect(organizationRoleRepository.manager.transaction).toHaveBeenCalledTimes(2)
    expect(membershipInvalidations(redis).map(([, cacheKey]) => cacheKey)).toEqual([
      'organization-user:org-1:user-1',
      'organization-user:org-1:user-2',
      'organization-user:org-1:late-user',
    ])
  })

  it('retries when the role foreign key fires for an assignment committed while the delete waited', async () => {
    const { service, redis, manager, organizationRoleRepository } = makeService(role(MEMBERS))
    const late = { organizationId: 'org-1', userId: 'late-user' }
    const real = deleteStatements(manager, [
      [MEMBERS, [GONE]],
      [[...MEMBERS, late], [GONE]],
    ])
    const foreignKey = Object.assign(new Error('delete on table violates foreign key constraint'), {
      driverError: { code: '23503', constraint: 'organization_role_assignment_roleId_fk' },
    })
    // The third statement of the first attempt: the insert committed while the delete waited.
    let statement = 0
    manager.query.mockImplementation(async () => {
      const result = await real()
      return statement++ === 2 ? Promise.reject(foreignKey) : result
    })

    await service.delete('org-1', 'role-1')

    expect(organizationRoleRepository.manager.transaction).toHaveBeenCalledTimes(2)
    expect(membershipInvalidations(redis).map(([, cacheKey]) => cacheKey)).toEqual([
      'organization-user:org-1:user-1',
      'organization-user:org-1:user-2',
      'organization-user:org-1:late-user',
    ])
  })

  it('surfaces a foreign-key error from an unrelated constraint instead of retrying', async () => {
    const { service, redis, manager } = makeService(role(MEMBERS))
    const real = deleteStatements(manager, [[MEMBERS, [GONE]]])
    const unrelated = Object.assign(new Error('unrelated'), {
      driverError: { code: '23503', constraint: 'organization_user_organizationId_fk' },
    })
    let statement = 0
    manager.query.mockImplementation(async () => {
      const result = await real()
      return statement++ === 2 ? Promise.reject(unrelated) : result
    })

    await expect(service.delete('org-1', 'role-1')).rejects.toBe(unrelated)
    expect(redis.eval).not.toHaveBeenCalled()
  })

  it('stops without invalidating when a concurrent delete already removed the role', async () => {
    const { service, redis, manager, organizationRoleRepository } = makeService(role(MEMBERS))
    deleteStatements(manager, [[MEMBERS, []]])
    organizationRoleRepository.existsBy.mockResolvedValue(false)

    await service.delete('org-1', 'role-1')

    expect(organizationRoleRepository.manager.transaction).toHaveBeenCalledTimes(1)
    expect(redis.eval).not.toHaveBeenCalled()
  })

  it('gives up with a conflict when assignments keep landing', async () => {
    const { service, redis, manager, organizationRoleRepository } = makeService(role(MEMBERS))
    deleteStatements(manager, [
      [MEMBERS, []],
      [MEMBERS, []],
      [MEMBERS, []],
    ])

    await expect(service.delete('org-1', 'role-1')).rejects.toThrow('The role is being assigned')
    expect(organizationRoleRepository.manager.transaction).toHaveBeenCalledTimes(3)
    expect(redis.eval).not.toHaveBeenCalled()
  })

  it('invalidates the memberships without waiting for the lost keys to leave their caches', async () => {
    const found = Object.assign(role(MEMBERS), { permissions: [OrganizationResourcePermission.WRITE_BOXES] })
    let clearKeys: () => void = () => {}
    const slow = new Promise<void>((resolve) => (clearKeys = resolve))
    const emitAsync = async (_name: string, event: TransactionalEvent) => event.afterCommit(() => slow)
    const { service, redis, manager } = makeService(found, { emitAsync })
    manager.find.mockResolvedValue([{ userId: 'user-1', assignedRoles: [] }])

    const update = service.update('org-1', 'role-1', {
      name: 'ops',
      description: '',
      permissions: [OrganizationResourcePermission.DELETE_BOXES],
    })
    await new Promise(setImmediate)
    const invalidated = redis.eval.mock.calls.length
    clearKeys()
    await update

    expect(invalidated).toBe(MEMBERS.length)
  })

  it('touches no cache when the role has no assigned members', async () => {
    const { service, redis } = makeService(role([]))

    await service.update('org-1', 'role-1', {
      name: 'ops',
      description: '',
      permissions: [OrganizationResourcePermission.WRITE_BOXES],
    })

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
