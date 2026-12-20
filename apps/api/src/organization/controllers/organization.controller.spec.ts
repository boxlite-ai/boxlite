/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ExecutionContext, INestApplication } from '@nestjs/common'
import { Reflector } from '@nestjs/core'
import { AuthGuard } from '@nestjs/passport'
import { DocumentBuilder, SwaggerModule } from '@nestjs/swagger'
import { Test } from '@nestjs/testing'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { FakeRedis } from '../../../test/fake-redis'
import { SystemActionGuard } from '../../auth/system-action.guard'
import { RequiredApiRole, RequiredSystemRole } from '../../common/decorators/required-role.decorator'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { SystemRole } from '../../user/enums/system-role.enum'
import { OrganizationMemberRole } from '../enums/organization-member-role.enum'
import { OrganizationService } from '../services/organization.service'
import { OrganizationUserService } from '../services/organization-user.service'
import { OrganizationController } from './organization.controller'

describe('GET /api/organizations/:organizationId/referrals/count', () => {
  const organizationId = 'abcde000-0000-4000-8000-000000000001'
  const countReferredOrganizations = jest.fn()
  const owner = { role: OrganizationMemberRole.OWNER }
  const member = { role: OrganizationMemberRole.MEMBER }
  const memberships = {
    findOneCached: (_id: string, user: string) => (user === 'member' ? member : owner),
    findOne: (id: string, user: string) => {
      if (id !== organizationId || user === 'admin') return null
      return user === 'owner' ? owner : member
    },
  }
  let app: INestApplication

  beforeAll(async () => {
    const module = await Test.createTestingModule({
      controllers: [OrganizationController],
      providers: [
        {
          provide: OrganizationService,
          useValue: { findOne: (id: string) => ({ id: id.toLowerCase() }), countReferredOrganizations },
        },
        { provide: OrganizationUserService, useValue: memberships },
        { provide: getRedisConnectionToken(), useValue: new FakeRedis() },
      ],
    })
      .useMocker(() => ({}))
      .overrideGuard(AuthGuard('jwt'))
      .useValue({
        canActivate(context: ExecutionContext) {
          const request = context.switchToHttp().getRequest()
          const userId = request.headers['x-test-user']
          request.user = { userId, role: userId === 'admin' ? SystemRole.ADMIN : SystemRole.USER }
          return true
        },
      })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    app = module.createNestApplication()
    app.setGlobalPrefix('api')
    await app.listen(0, '127.0.0.1')
  })

  afterAll(() => app?.close())
  beforeEach(() => {
    countReferredOrganizations.mockClear()
  })

  async function getCount(user: string) {
    return fetch(`${await app.getUrl()}/api/organizations/${organizationId.toUpperCase()}/referrals/count`, {
      headers: { 'x-test-user': user },
    })
  }

  it.each([0, 3])('returns only the referral count of %i for the selected organization to its owner', async (count) => {
    countReferredOrganizations.mockResolvedValueOnce(count)
    const response = await getCount('owner')
    expect(response.status).toBe(200)
    expect(await response.json()).toEqual({ count })
    expect(countReferredOrganizations).toHaveBeenCalledWith(organizationId)
  })

  it.each(['member', 'demoted-owner', 'admin'])('denies %s before counting', async (user) => {
    expect((await getCount(user)).status).toBe(403)
    expect(countReferredOrganizations).not.toHaveBeenCalled()
  })

  it('keeps the count out of the SDK schema', () => {
    const { paths } = SwaggerModule.createDocument(app, new DocumentBuilder().build())
    expect(paths['/api/organizations/{organizationId}']?.get).toBeDefined()
    expect(paths['/api/organizations/{organizationId}/referrals/count']).toBeUndefined()
  })
})

// suspend/unsuspend moved from @RequiredSystemRole(ADMIN) to
// @RequiredApiRole([ADMIN, 'billing']) so Commerce can call them with its own
// credential. SystemActionGuard checks RequiredSystemRole first and only
// falls back to RequiredApiRole when it is absent (system-action.guard.ts),
// so leaving the old decorator in place would have silently kept 'billing'
// locked out even after the auth strategy authenticated it correctly. These
// specs pin both halves of that swap directly against the real metadata,
// not a synthetic stand-in.
describe('OrganizationController suspend/unsuspend role metadata', () => {
  const reflector = new Reflector()

  it.each(['suspend', 'unsuspend'] as const)(
    'replaces RequiredSystemRole with RequiredApiRole([ADMIN, billing]) on %s',
    (method) => {
      const handler = OrganizationController.prototype[method]

      expect(reflector.get(RequiredSystemRole, handler)).toBeUndefined()
      expect(reflector.get(RequiredApiRole, handler)).toEqual([SystemRole.ADMIN, 'billing'])
    },
  )
})

describe('OrganizationController suspend/unsuspend, evaluated through the real guard', () => {
  function httpContext(request: Record<string, unknown>, method: 'suspend' | 'unsuspend'): ExecutionContext {
    return {
      getClass: () => OrganizationController,
      getHandler: () => OrganizationController.prototype[method],
      switchToHttp: () => ({ getRequest: () => request }),
    } as unknown as ExecutionContext
  }

  const guard = () => new SystemActionGuard(new Reflector())

  it.each(['suspend', 'unsuspend'] as const)('still admits an Admin caller to %s', async (method) => {
    const request = { user: { role: SystemRole.ADMIN } }

    await expect(guard().canActivate(httpContext(request, method))).resolves.toBe(true)
  })

  it.each(['suspend', 'unsuspend'] as const)('admits a billing caller to %s', async (method) => {
    const request = { user: { role: 'billing' } }

    await expect(guard().canActivate(httpContext(request, method))).resolves.toBe(true)
  })

  it.each(['suspend', 'unsuspend'] as const)('rejects an ordinary user from %s', async (method) => {
    const request = { user: { role: SystemRole.USER } }

    await expect(guard().canActivate(httpContext(request, method))).resolves.toBe(false)
  })
})
