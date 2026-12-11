/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ConflictException, ExecutionContext, NotFoundException } from '@nestjs/common'
import { OrganizationAuthContext } from '../../common/interfaces/auth-context.interface'
import { SystemRole } from '../../user/enums/system-role.enum'
import { Organization } from '../entities/organization.entity'
import { OrganizationAccessGuard } from '../guards/organization-access.guard'
import { OrganizationService } from './organization.service'
import { organizationAccessLocalCache } from './organization-access-cache.service'

const organization = (overrides: Partial<Organization> = {}): Organization =>
  Object.assign(new Organization(), {
    id: 'org-1',
    suspended: false,
    suspensionReason: null,
    suspendedUntil: null,
    suspendedAt: null,
    ...overrides,
  })

// unsuspend() only ever touches organizationRepository; the rest of the
// constructor's dependencies are unused stubs to satisfy DI.
const makeService = (found: Organization | null) => {
  const organizationRepository = {
    findOne: jest.fn().mockResolvedValue(found),
    save: jest.fn().mockImplementation((org: Organization) => Promise.resolve(org)),
    update: jest.fn().mockResolvedValue({ affected: 1 }),
  }
  const configService = { getOrThrow: jest.fn().mockReturnValue(false), get: jest.fn() }
  const redis = {
    eval: jest.fn().mockResolvedValue(1),
    get: jest.fn().mockResolvedValue(null),
    set: jest.fn().mockResolvedValue('OK'),
    del: jest.fn().mockResolvedValue(1),
  }

  const service = new OrganizationService(
    organizationRepository as any,
    {} as any,
    {} as any,
    configService as any,
    {} as any,
    {} as any,
    {} as any,
  )

  ;(service as any).redis = redis
  return { service, organizationRepository, configService, redis }
}

describe('OrganizationService nested virtualization cache', () => {
  it('[R134] treats an authenticated organization missing its admission policy as internal', async () => {
    const { service } = makeService(null)

    await expect(service.isNestedVirtualizationEnabled('org-1')).rejects.toMatchObject({
      status: 500,
      response: { code: 'internal' },
    })
  })

  it.each([true, false])('uses the 60-second cache only when enabled=%s', async (cacheEnabled) => {
    const { service, organizationRepository, configService } = makeService(
      organization({ nestedVirtualizationEnabled: true }),
    )
    configService.get.mockImplementation((key: string) => (key === 'apiModuleCache.enabled' ? cacheEnabled : undefined))

    await expect(service.isNestedVirtualizationEnabled('org-1')).resolves.toBe(true)
    await expect(service.isNestedVirtualizationEnabled('org-1')).resolves.toBe(true)

    expect(organizationRepository.findOne).toHaveBeenCalledTimes(cacheEnabled ? 1 : 2)
  })

  it('reads the dispatch-time policy from the database even when the cache is enabled', async () => {
    const { service, organizationRepository, configService } = makeService(
      organization({ nestedVirtualizationEnabled: false }),
    )
    configService.get.mockImplementation((key: string) => key === 'apiModuleCache.enabled')
    await expect(service.isNestedVirtualizationEnabled('org-1')).resolves.toBe(false)

    organizationRepository.findOne.mockResolvedValue(organization({ nestedVirtualizationEnabled: true }))
    // An administrator's disable must reach the next dispatch on this replica at once.
    await expect(service.readNestedVirtualizationPolicy('org-1')).resolves.toBe(true)
    await expect(service.readNestedVirtualizationPolicy('org-1')).resolves.toBe(true)
    expect(organizationRepository.findOne).toHaveBeenCalledTimes(3)

    // The dispatch read never feeds the admission cache.
    await expect(service.isNestedVirtualizationEnabled('org-1')).resolves.toBe(false)
    expect(organizationRepository.findOne).toHaveBeenCalledTimes(3)
  })

  it('coalesces concurrent cache misses', async () => {
    const { service, organizationRepository, configService } = makeService(
      organization({ nestedVirtualizationEnabled: true }),
    )
    configService.get.mockReturnValue(true)
    let release!: (value: Organization | null) => void
    organizationRepository.findOne.mockReturnValue(new Promise<Organization | null>((resolve) => (release = resolve)))

    const first = service.isNestedVirtualizationEnabled('org-1')
    const second = service.isNestedVirtualizationEnabled('org-1')
    await Promise.resolve()
    release(organization({ nestedVirtualizationEnabled: true }))

    await expect(Promise.all([first, second])).resolves.toEqual([true, true])
    expect(organizationRepository.findOne).toHaveBeenCalledTimes(1)
  })
})

describe('OrganizationService dispatch metadata cache', () => {
  it('reuses the shared access cache for explicit cached reads', async () => {
    const { service, organizationRepository, redis } = makeService(organization())

    await service.findOne('org-1', true)
    redis.get.mockImplementation(async (key: string) =>
      key === 'organization:org-1' ? JSON.stringify(organization()) : null,
    )
    await service.findOne('org-1', true)

    expect(organizationRepository.findOne).toHaveBeenCalledTimes(1)
  })

  it('keeps ordinary reads uncached', async () => {
    const { service, organizationRepository } = makeService(organization())

    await service.findOne('org-1')
    await service.findOne('org-1')

    expect(organizationRepository.findOne).toHaveBeenCalledTimes(2)
  })
})

describe('OrganizationService.unsuspend', () => {
  it('unsuspends unconditionally when no ifReason is given', async () => {
    const { service, organizationRepository } = makeService(
      organization({ suspended: true, suspensionReason: 'abuse', suspendedAt: new Date() }),
    )

    await service.unsuspend('org-1')

    expect(organizationRepository.save).toHaveBeenCalledWith(
      expect.objectContaining({ suspended: false, suspensionReason: null, suspendedAt: null }),
    )
  })

  it('unsuspends when ifReason matches the current suspension reason exactly', async () => {
    const { service, organizationRepository } = makeService(
      organization({ suspended: true, suspensionReason: 'abuse' }),
    )

    await service.unsuspend('org-1', 'abuse')

    expect(organizationRepository.save).toHaveBeenCalledWith(expect.objectContaining({ suspended: false }))
  })

  it('invalidates the organization access cache after unsuspending', async () => {
    const { service, redis } = makeService(organization({ suspended: true, suspensionReason: 'abuse' }))

    await service.unsuspend('org-1')

    expect(redis.eval).toHaveBeenCalledWith(
      expect.any(String),
      2,
      'organization-access:generation:organization:org-1',
      'organization:org-1',
    )
  })

  describe('OrganizationService organization access cache invalidation', () => {
    const expectOrganizationInvalidated = (redis: { eval: jest.Mock }) =>
      expect(redis.eval).toHaveBeenCalledWith(
        expect.any(String),
        2,
        'organization-access:generation:organization:org-1',
        'organization:org-1',
      )

    it('invalidates the organization entry after suspending', async () => {
      const { service, redis } = makeService(organization())

      await service.suspend('org-1', 'abuse')

      expectOrganizationInvalidated(redis)
    })

    it('invalidates the organization entry after deleting the organization', async () => {
      const { service, redis } = makeService(organization())
      jest.spyOn(service as unknown as { removeWithEntityManager: () => Promise<void> }, 'removeWithEntityManager')
      const removal = (service as unknown as { removeWithEntityManager: jest.Mock }).removeWithEntityManager
      removal.mockResolvedValue([])

      await service.delete('org-1')

      expect(removal).toHaveBeenCalledTimes(1)
      expect(removal.mock.calls[0][1]).toMatchObject({ id: 'org-1' })
      expectOrganizationInvalidated(redis)
    })

    it('invalidates the organization entry after renaming', async () => {
      const { service, redis } = makeService(organization())

      await service.updateName('org-1', 'Renamed')

      expectOrganizationInvalidated(redis)
    })

    it('invalidates the organization entry after changing the default network egress', async () => {
      const { service, redis } = makeService(organization())

      await service.updateBoxDefaultLimitedNetworkEgress('org-1', true)

      expectOrganizationInvalidated(redis)
    })

    it('invalidates the organization entry after setting the default region', async () => {
      const { service, redis } = makeService(organization({ defaultRegionId: null }))
      ;(service as any).validateOrganizationDefaultRegion = jest.fn().mockResolvedValue(undefined)

      await service.setDefaultRegion('org-1', 'region-1')

      expectOrganizationInvalidated(redis)
    })

    it('invalidates the organization entry after clearing the experimental config', async () => {
      const { service, redis } = makeService(organization())

      await service.updateExperimentalConfig('org-1', null)

      expectOrganizationInvalidated(redis)
    })

    it('drops the local nested-policy entry and the shared organization entry after a policy change', async () => {
      const { service, organizationRepository, configService, redis } = makeService(
        organization({ nestedVirtualizationEnabled: false }),
      )
      configService.get.mockImplementation((key: string) => key === 'apiModuleCache.enabled')
      await expect(service.isNestedVirtualizationEnabled('org-1')).resolves.toBe(false)

      organizationRepository.findOne.mockResolvedValue(organization({ nestedVirtualizationEnabled: true }))
      await service.setNestedVirtualizationEnabled('org-1', true)

      expectOrganizationInvalidated(redis)
      // The next read observes the new policy rather than the cached one.
      await expect(service.isNestedVirtualizationEnabled('org-1')).resolves.toBe(true)
    })

    // A write endpoint receives the identifier as typed in the URL; PostgreSQL matches the
    // uuid either way, so the eviction must reach the entry its canonical form filled.
    it('drops the local nested-policy entry when the policy change arrives with a mixed-case id', async () => {
      const { service, organizationRepository, configService } = makeService(
        organization({ nestedVirtualizationEnabled: false }),
      )
      configService.get.mockImplementation((key: string) => key === 'apiModuleCache.enabled')
      await expect(service.isNestedVirtualizationEnabled('org-1')).resolves.toBe(false)

      organizationRepository.findOne.mockResolvedValue(organization({ nestedVirtualizationEnabled: true }))
      await service.setNestedVirtualizationEnabled('ORG-1', true)

      await expect(service.isNestedVirtualizationEnabled('org-1')).resolves.toBe(true)
    })
  })

  // An admin may have re-suspended for a different reason after a credit hold
  // was placed; releasing the hold must not clear that unrelated suspension.
  it('leaves the organization untouched and throws 409 when ifReason does not match', async () => {
    const { service, organizationRepository } = makeService(
      organization({ suspended: true, suspensionReason: 'manually suspended by an admin' }),
    )

    await expect(service.unsuspend('org-1', 'credits depleted')).rejects.toThrow(ConflictException)
    expect(organizationRepository.save).not.toHaveBeenCalled()
  })

  // suspensionReason is free text an admin or support agent wrote — a caller probing with
  // guessed ifReason values must not be able to read it back out of the error.
  it('does not leak the stored suspension reason into the 409 message', async () => {
    const { service } = makeService(
      organization({ suspended: true, suspensionReason: 'flagged for suspected abuse by support' }),
    )

    await expect(service.unsuspend('org-1', 'credits depleted')).rejects.toMatchObject({
      message: expect.not.stringContaining('flagged for suspected abuse by support'),
    })
  })

  it('leaves the organization untouched and throws 409 when ifReason is given but the org is not suspended', async () => {
    const { service, organizationRepository } = makeService(organization())

    await expect(service.unsuspend('org-1', 'credits depleted')).rejects.toThrow(ConflictException)
    expect(organizationRepository.save).not.toHaveBeenCalled()
  })

  it('throws 404 for an unknown organization', async () => {
    const { service } = makeService(null)

    await expect(service.unsuspend('missing')).rejects.toThrow(NotFoundException)
  })
})

describe('OrganizationService.handleUserEmailVerifiedEvent', () => {
  const verificationReason = 'Please verify your email address'

  const eventContext = (found: Organization) => {
    const entityManager = {
      findOne: jest.fn().mockResolvedValue({ organization: found }),
      save: jest.fn().mockImplementation((org: Organization) => Promise.resolve(org)),
    }
    const { service } = makeService(null)
    return {
      service,
      entityManager,
      payload: { entityManager, userId: 'user-1', afterCommit: jest.fn() } as any,
    }
  }

  it('clears the default organization suspension created by email verification', async () => {
    const suspendedAt = new Date()
    const { service, entityManager, payload } = eventContext(
      organization({ suspended: true, suspensionReason: verificationReason, suspendedAt }),
    )

    await service.handleUserEmailVerifiedEvent(payload)

    expect(entityManager.save).toHaveBeenCalledWith(
      Organization,
      expect.objectContaining({ suspended: false, suspensionReason: null, suspendedAt: null }),
    )
    expect(payload.afterCommit).toHaveBeenCalledWith(expect.any(Function))
  })

  it('preserves an unrelated administrator or billing suspension', async () => {
    const suspended = organization({ suspended: true, suspensionReason: 'Payment method required' })
    const { service, entityManager, payload } = eventContext(suspended)

    await service.handleUserEmailVerifiedEvent(payload)

    expect(entityManager.save).not.toHaveBeenCalled()
    expect(suspended).toMatchObject({ suspended: true, suspensionReason: 'Payment method required' })
  })

  it('does nothing when the organization is already active', async () => {
    const { service, entityManager, payload } = eventContext(organization())

    await service.handleUserEmailVerifiedEvent(payload)

    expect(entityManager.save).not.toHaveBeenCalled()
  })
})

describe('OrganizationService.assertOrganizationIsNotSuspended', () => {
  beforeEach(() => {
    organizationAccessLocalCache.clear()
  })

  it('does not throw for an active organization', () => {
    const { service } = makeService(organization())

    expect(() => service.assertOrganizationIsNotSuspended(organization())).not.toThrow()
  })

  // suspensionReason is free text an admin or support agent wrote and may describe a case
  // (e.g. a fraud investigation) in more detail than "you are suspended" should disclose.
  it.each(['temporary', 'indefinite'])(
    '[R022] rejects a %s suspension without leaking its reason on cache hits',
    async (kind) => {
      const suspendedUntil = kind === 'temporary' ? new Date(Date.now() + 60_000) : null
      const { service, organizationRepository } = makeService(
        organization({ suspended: true, suspendedUntil, suspensionReason: 'flagged for suspected abuse by support' }),
      )
      const guard = new OrganizationAccessGuard(service, {
        findOneCached: jest.fn().mockResolvedValue({ organizationId: 'org-1', userId: 'user-1' }),
      } as any)
      const cache = new Map<string, string>()
      ;(guard as any).redis = {
        get: async (key: string) => cache.get(key) ?? null,
        set: async (key: string, value: string) => cache.set(key, value),
        eval: async (_script: string, _count: number, _generationKey: string, key: string, ...args: string[]) => {
          if (args.length === 0) {
            cache.delete(key)
            return 1
          }
          cache.set(key, args[1])
          return 1
        },
      }

      for (let read = 0; read < 2; read++) {
        const request = {
          params: { organizationId: 'org-1' },
          user: { userId: 'user-1', role: SystemRole.USER },
        }
        const context = { switchToHttp: () => ({ getRequest: () => request }) } as ExecutionContext
        await expect(guard.canActivate(context)).resolves.toBe(true)
        const found = (request.user as OrganizationAuthContext).organization

        expect(() => service.assertOrganizationIsNotSuspended(found)).toThrow(
          expect.objectContaining({
            status: 403,
            response: { message: 'Organization is suspended', code: 'permission_denied' },
            message: expect.not.stringContaining('flagged for suspected abuse by support'),
          }),
        )
        expect(found.suspendedUntil).toEqual(suspendedUntil)
      }
      expect(organizationRepository.findOne).toHaveBeenCalledTimes(1)
    },
  )

  it('does not throw once a temporary suspension has expired', () => {
    const { service } = makeService(organization())
    const expired = organization({ suspended: true, suspendedUntil: new Date(Date.now() - 1000) })

    expect(() => service.assertOrganizationIsNotSuspended(expired)).not.toThrow()
  })
})
