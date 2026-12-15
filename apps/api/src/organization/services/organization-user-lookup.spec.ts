/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { OrganizationUserService } from './organization-user.service'
import { OrganizationMemberRole } from '../enums/organization-member-role.enum'

describe('OrganizationUserService membership lookups', () => {
  const organizationId = 'org-1'
  const userId = 'user-1'

  // TypeORM drops a where condition whose value is undefined, so the repository
  // answers with the organization's member whatever user is asked for.
  function serviceOverOneMember() {
    const member = { organizationId, userId, role: OrganizationMemberRole.OWNER }
    const repository = {
      findOne: jest.fn(async () => member),
      exists: jest.fn(async () => true),
    }
    const redis = { get: jest.fn().mockResolvedValue(null) }
    const service = new OrganizationUserService(
      repository as never,
      {} as never,
      {} as never,
      {} as never,
      {} as never,
      redis as never,
    )
    return { service, repository, redis, member }
  }

  // Machine credentials (runner, proxy, ...) carry no user, and callers such as the
  // preview access check pass their missing user id straight through.
  it('finds no membership for a caller without a user', async () => {
    const { service } = serviceOverOneMember()

    await expect(service.findOne(organizationId, undefined as never)).resolves.toBeNull()
    await expect(service.exists(organizationId, undefined as never)).resolves.toBe(false)
  })

  it.each([
    ['organization', undefined as never, userId],
    ['user', organizationId, undefined as never],
  ] as const)('skips membership reads when the %s ID is missing', async (_identifier, orgId, memberId) => {
    const { service, repository, redis } = serviceOverOneMember()

    await expect(service.findOneCached(orgId, memberId)).resolves.toBeNull()

    expect(redis.get).not.toHaveBeenCalled()
    expect(repository.findOne).not.toHaveBeenCalled()
  })

  it('propagates a database outage after Redis fails', async () => {
    const { service, repository, redis } = serviceOverOneMember()
    const failure = new Error('database unavailable')
    redis.get.mockRejectedValue(new Error('Redis unavailable'))
    repository.findOne.mockRejectedValue(failure)
    await expect(service.findOneCached(organizationId, userId)).rejects.toBe(failure)
  })

  it('reads the membership from the database when Redis cannot serve the cache', async () => {
    const { service, repository, redis, member } = serviceOverOneMember()
    redis.get.mockRejectedValue(new Error('Redis unavailable'))

    // Redis is an accelerator: a transient failure must not deny a current member.
    await expect(service.findOneCached(organizationId, userId)).resolves.toEqual(member)
    expect(repository.findOne).toHaveBeenCalledWith({
      where: { organizationId, userId },
      relations: { assignedRoles: true },
    })
  })
})
