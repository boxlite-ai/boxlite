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
  const store = new Map<string, string>()
  const redis = {
    get: jest.fn(async (key: string) => store.get(key) ?? null),
    set: jest.fn(async (key: string, value: string) => {
      store.set(key, value)
      return 'OK'
    }),
    eval: jest.fn(async (_script: string, numKeys: number, generationKey: string, cacheKey: string) => {
      const current = store.get(generationKey) ?? '0'
      const generation = store.get(`${cacheKey}:generation`) ?? '0'
      if (current !== generation) return 0
      store.set(generationKey, generation)
      return 1
    }),
  }
  const organizationService = {
    findOne: jest.fn().mockResolvedValue(organization),
  }
  const organizationUserService = {
    findOne: jest.fn().mockResolvedValue(organizationUser),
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
    expect(mocks.organizationUserService.findOne).not.toHaveBeenCalled()
    expect(mocks.organizationUserService.findOneCached).not.toHaveBeenCalled()
    expect(request.user).toMatchObject({
      organizationId: 'org-123',
      organization: { id: 'org-123' },
    })
    expect(request.user).not.toHaveProperty('organizationUser')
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

  it('coalesces organization and membership reads for concurrent requests', async () => {
    const { guard, mocks } = createGuard()
    let release!: (value: Record<string, unknown>) => void
    const pending = new Promise<Record<string, unknown>>((resolve) => (release = resolve))
    mocks.organizationService.findOne.mockReturnValue(pending)
    const request = () => ({
      params: { prefix: 'org-123' },
      user: {
        userId: 'user-1',
        email: 'user@example.com',
        role: SystemRole.USER,
        organizationId: 'org-123',
      },
    })

    const first = guard.canActivate(httpContext(request()))
    const second = guard.canActivate(httpContext(request()))
    release({ id: 'org-123' })

    await expect(Promise.all([first, second])).resolves.toEqual([true, true])
    expect(mocks.organizationService.findOne).toHaveBeenCalledTimes(1)
    expect(mocks.organizationUserService.findOne).toHaveBeenCalledTimes(1)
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
