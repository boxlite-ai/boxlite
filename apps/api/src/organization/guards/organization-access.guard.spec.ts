/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

jest.mock('uuid', () => ({
  v4: jest.fn(() => 'mock-uuid'),
  validate: jest.fn(() => true),
}))

import { ArgumentsHost, ExecutionContext } from '@nestjs/common'
import { QueryFailedError } from 'typeorm'
import { AllExceptionsFilter } from '../../filters/all-exceptions.filter'
import { OrganizationUserService } from '../services/organization-user.service'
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

async function expectAccessError(attempt: Promise<boolean>, expectedStatus: number, code: string) {
  const json = jest.fn()
  const status = jest.fn().mockReturnValue({ json })
  const host = {
    switchToHttp: () => ({
      getRequest: () => ({ path: '/api/v1/boxes', url: '/api/v1/boxes' }),
      getResponse: () => ({ status, setHeader: jest.fn() }),
    }),
  } as ArgumentsHost
  try {
    await attempt
  } catch (error) {
    await new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never).catch(error, host)
  }
  expect(status).toHaveBeenCalledWith(expectedStatus)
  expect(json).toHaveBeenCalledWith(expect.objectContaining({ code }))
}

describe('OrganizationAccessGuard', () => {
  it('[R133] reports a failed organization query after a cache miss', async () => {
    const { guard, mocks } = createGuard()
    mocks.organizationService.findOne.mockRejectedValue(
      new QueryFailedError('SELECT', [], Object.assign(new Error('Postgres unavailable'), { code: '57P01' })),
    )
    await expectAccessError(
      guard.canActivate(
        httpContext({ params: { organizationId: 'org-123' }, user: { userId: 'user-1', role: SystemRole.USER } }),
      ),
      503,
      'database_error',
    )
    expect(mocks.organizationUserService.findOneCached).not.toHaveBeenCalled()
  })

  it('[R162] reports a membership database outage after an unsuccessful Redis read', async () => {
    const { mocks } = createGuard()
    const repository = {
      findOne: jest
        .fn()
        .mockRejectedValue(
          new QueryFailedError('SELECT', [], Object.assign(new Error('Postgres unavailable'), { code: '57P01' })),
        ),
    }
    mocks.redis.get.mockRejectedValue(new Error('Redis unavailable'))
    const memberships = new OrganizationUserService(
      repository as never,
      {} as never,
      {} as never,
      {} as never,
      {} as never,
      mocks.redis as never,
    )
    const guard = new OrganizationAccessGuard(mocks.organizationService as never, memberships)
    Object.assign(guard, { redis: mocks.redis })

    await expectAccessError(
      guard.canActivate(
        httpContext({ params: { organizationId: 'org-123' }, user: { userId: 'user-1', role: SystemRole.USER } }),
      ),
      503,
      'database_error',
    )
  })

  it.each([false, true])(
    '[R177] rejects a malformed organization UUID (current permissions: %s)',
    async (currentPermissions) => {
      const { guard, mocks } = createGuard()
      mocks.organizationService.findOne.mockRejectedValue(
        new QueryFailedError(
          'SELECT',
          [],
          Object.assign(new Error('invalid input syntax for uuid'), { code: '22P02' }),
        ),
      )
      const request = { params: { organizationId: 'bad-uuid' }, user: { userId: 'user-1', role: SystemRole.USER } }
      await expectAccessError(guard.canActivate(httpContext(request), currentPermissions), 400, 'invalid_argument')
    },
  )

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
