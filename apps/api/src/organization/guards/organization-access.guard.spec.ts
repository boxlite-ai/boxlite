/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

jest.mock('uuid', () => ({
  v4: jest.fn(() => 'mock-uuid'),
  validate: jest.fn(() => true),
}))

import { ExecutionContext } from '@nestjs/common'
import { SystemRole } from '../../user/enums/system-role.enum'
import { OrganizationAccessGuard } from './organization-access.guard'

function httpContext(request: Record<string, unknown>): ExecutionContext {
  return {
    switchToHttp: () => ({
      getRequest: () => request,
    }),
  } as ExecutionContext
}

function createGuard() {
  const organization = { id: 'org-123' }
  const organizationUser = { organizationId: 'org-123', userId: 'user-1' }
  const redis = {
    get: jest.fn().mockResolvedValue(null),
    set: jest.fn().mockResolvedValue('OK'),
  }
  const organizationService = {
    findOne: jest.fn().mockResolvedValue(organization),
  }
  const organizationUserService = {
    findOneCached: jest.fn().mockResolvedValue(organizationUser),
  }

  const guard = new OrganizationAccessGuard(organizationService as any, organizationUserService as any)
  ;(guard as any).redis = redis

  return {
    guard,
    mocks: { organizationService, organizationUserService, redis },
  }
}

describe('OrganizationAccessGuard', () => {
  it.each([false, true])('translates only malformed UUIDs (current permissions: %s)', async (current) => {
    const { guard, mocks } = createGuard()
    const request = () =>
      httpContext({ params: { organizationId: 'bad-uuid' }, user: { userId: 'user-1', role: SystemRole.USER } })
    const outage = Object.assign(new Error('database unavailable'), { code: '57P01' })
    mocks.organizationService.findOne.mockRejectedValueOnce({ code: '22P02' }).mockRejectedValueOnce(outage)
    await expect(guard.canActivate(request(), current)).rejects.toMatchObject({
      status: 400,
      response: { code: 'invalid_argument' },
    })
    await expect(guard.canActivate(request(), current)).rejects.toBe(outage)
    expect(mocks.organizationUserService.findOneCached).not.toHaveBeenCalled()
  })

  it('resolves the legacy REST default prefix to the authenticated API-key organization', async () => {
    const { guard, mocks } = createGuard()
    const request = {
      params: { prefix: 'default' },
      user: {
        userId: 'user-1',
        email: 'user@example.com',
        role: SystemRole.USER,
        organizationId: 'org-123',
        apiKey: { organizationId: 'org-123' },
      },
    }

    await expect(guard.canActivate(httpContext(request))).resolves.toBe(true)

    expect(mocks.organizationService.findOne).toHaveBeenCalledWith('org-123')
    expect(mocks.organizationUserService.findOneCached).toHaveBeenCalledWith('org-123', 'user-1')
    expect(request.user).toMatchObject({
      organizationId: 'org-123',
      organization: { id: 'org-123' },
      organizationUser: { organizationId: 'org-123', userId: 'user-1' },
    })
  })

  it('still rejects explicit organization prefixes that do not match the API key', async () => {
    const { guard, mocks } = createGuard()
    const request = {
      params: { prefix: 'other-org' },
      user: {
        userId: 'user-1',
        email: 'user@example.com',
        role: SystemRole.USER,
        organizationId: 'org-123',
        apiKey: { organizationId: 'org-123' },
      },
    }

    await expect(guard.canActivate(httpContext(request))).resolves.toBe(false)

    expect(mocks.organizationService.findOne).not.toHaveBeenCalled()
    expect(mocks.organizationUserService.findOneCached).not.toHaveBeenCalled()
  })

  // The membership lookup answers for any user: TypeORM drops a where condition
  // whose value is undefined, so a lookup without a user id returns a member.
  it('refuses a machine credential, which names no user, in any organization', async () => {
    const { guard } = createGuard()
    const request = {
      params: { prefix: 'org-123' },
      user: { role: 'runner', runnerId: 'runner-1' },
    }

    await expect(guard.canActivate(httpContext(request))).resolves.toBe(false)
  })
})
