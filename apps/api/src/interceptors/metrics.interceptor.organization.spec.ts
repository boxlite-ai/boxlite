/*
 * Copyright 2027 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

const mockCapture = jest.fn()
jest.mock('../analytics/services/consent-bound-posthog', () => ({
  ConsentBoundPostHog: jest.fn(() => ({ deliver: mockCapture, shutdown: jest.fn(), on: jest.fn() })),
}))

import { ConflictException, INestApplication, Logger, ValidationPipe } from '@nestjs/common'
import { AuthGuard } from '@nestjs/passport'
import { Test } from '@nestjs/testing'
import type { AddressInfo } from 'node:net'
import { AnalyticsConsentService } from '../analytics/services/analytics-consent.service'
import { AccountFactsService } from '../analytics/services/account-facts.service'
import { AnalyticsService } from '../analytics/services/analytics.service'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { OrGuard } from '../auth/or.guard'
import { SystemActionGuard } from '../auth/system-action.guard'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { TypedConfigService } from '../config/typed-config.service'
import { OrganizationController } from '../organization/controllers/organization.controller'
import { OrganizationInvitationController } from '../organization/controllers/organization-invitation.controller'
import { OrganizationRoleController } from '../organization/controllers/organization-role.controller'
import { OrganizationUserController } from '../organization/controllers/organization-user.controller'
import { OrganizationActionGuard } from '../organization/guards/organization-action.guard'
import { OrganizationBoxLimitsService } from '../organization/services/organization-box-limits.service'
import { OrganizationInvitationService } from '../organization/services/organization-invitation.service'
import { OrganizationRoleService } from '../organization/services/organization-role.service'
import { OrganizationService } from '../organization/services/organization.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { SystemRole } from '../user/enums/system-role.enum'
import { UserService } from '../user/user.service'
import { grantedAnalyticsConsent } from '../../test/granted-analytics-consent'
import { noAccountFacts } from '../../test/no-account-facts'
import { MetricsInterceptor } from './metrics.interceptor'

const CONFIG: Record<string, string> = {
  version: '0.0.0-test',
  'posthog.apiKey': 'phc_test',
  'posthog.host': 'https://posthog.test',
  'posthog.environment': 'test',
}
const config = { get: (key: string) => CONFIG[key], getOrThrow: (key: string) => CONFIG[key] }

const access = { role: 'member', assignedRoleIds: ['private-role'] }
const role = { name: 'private-name', description: 'private-description', permissions: [] }

/** Every request runs the real controller, so the event comes from the route the router reports. */
describe('PostHog events for organization requests', () => {
  let app: INestApplication
  let work: jest.Mock
  let systemRole: SystemRole
  let dispatch: jest.SpyInstance

  beforeEach(async () => {
    mockCapture.mockReset()
    systemRole = SystemRole.USER
    dispatch = jest.spyOn(grantedAnalyticsConsent, 'dispatch')
    jest.spyOn(Logger.prototype, 'error').mockImplementation(() => undefined)
    work = jest.fn(async () => undefined)
    const answer =
      <T>(result?: T) =>
      async () => {
        await work()
        return result
      }
    const invitation = {
      id: 'private-invitation',
      email: 'private-ben@example.com',
      organizationId: 'joined-org',
      organization: { name: 'private-name' },
      assignedRoles: [],
    }
    const moduleRef = await Test.createTestingModule({
      controllers: [
        OrganizationController,
        OrganizationInvitationController,
        OrganizationRoleController,
        OrganizationUserController,
      ],
      providers: [
        AnalyticsService,
        { provide: AnalyticsConsentService, useValue: grantedAnalyticsConsent },
        { provide: AccountFactsService, useValue: noAccountFacts },
        { provide: TypedConfigService, useValue: config },
        {
          provide: OrganizationService,
          useValue: {
            create: answer({ id: 'new-org', name: 'private-name', createdAt: new Date(1), users: [] }),
            delete: answer(),
            setDefaultRegion: answer(),
            updateExperimentalConfig: answer(),
          },
        },
        { provide: OrganizationUserService, useValue: { delete: answer(), updateAccess: answer({}) } },
        {
          provide: OrganizationInvitationService,
          useValue: {
            findOneOrFail: async () => invitation,
            create: answer(invitation),
            update: answer(invitation),
            accept: answer(invitation),
            cancel: answer(),
          },
        },
        {
          provide: OrganizationRoleService,
          useValue: { create: answer(role), update: answer(role), delete: answer() },
        },
        { provide: OrganizationBoxLimitsService, useValue: { resolve: async () => ({}) } },
        { provide: UserService, useValue: { findOne: async () => ({ emailVerified: true }) } },
      ],
    })
      .overrideGuard(AuthGuard('jwt'))
      .useValue({
        // Like the JWT strategy, this takes the organization from a header that nothing has verified yet.
        canActivate: (context: any) => {
          const request = context.switchToHttp().getRequest()
          request.user = {
            role: systemRole,
            userId: 'user-1',
            email: 'private-ben@example.com',
            organizationId: request.get('x-boxlite-organization-id'),
          }
          return true
        },
      })
      .overrideGuard(OrganizationActionGuard)
      .useValue({
        canActivate: (context: any) => {
          const request = context.switchToHttp().getRequest()
          const { organizationId } = request.params
          request.user = {
            ...request.user,
            organizationId,
            organization: { id: organizationId },
            organizationUser: { userId: 'user-1', organizationId },
          }
          return true
        },
      })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .overrideGuard(CombinedAuthGuard)
      .useValue({ canActivate: () => true })
      .overrideGuard(SystemActionGuard)
      .useValue({ canActivate: () => true })
      .overrideGuard(OrGuard)
      .useValue({ canActivate: () => true })
      .compile()
    app = moduleRef.createNestApplication()
    app.setGlobalPrefix('api')
    app.useGlobalPipes(new ValidationPipe({ transform: true }))
    app.useGlobalInterceptors(new MetricsInterceptor(config as never, moduleRef.get(AnalyticsService)))
    await app.listen(0, '127.0.0.1')
  })

  afterEach(async () => {
    await app?.close()
    jest.restoreAllMocks()
  })

  const send = async (method: string, path: string, body?: object) => {
    const { port } = app.getHttpServer().address() as AddressInfo
    const response = await fetch(`http://127.0.0.1:${port}/api/organizations${path}`, {
      method,
      headers: { 'content-type': 'application/json', 'x-boxlite-organization-id': 'forged-org' },
      ...(body && { body: JSON.stringify(body) }),
    })
    return `${Math.floor(response.status / 100)}xx`
  }
  const events = () => mockCapture.mock.calls.map(([event]) => event)
  const requests = () => events().filter(({ event }) => event !== '$groupidentify')

  const results: [name: string, failure: Error | undefined, statusClass: string][] = [
    ['a success', undefined, '2xx'],
    ['a failure', new ConflictException('private-reason'), '4xx'],
  ]
  const memberRequests: [method: string, path: string, operation: string, body?: object][] = [
    ['POST', '/org-1/leave', 'org.leave'],
    ['POST', '/org-1/invitations', 'org.invitation.create', { ...access, email: 'private-ben@example.com' }],
    ['PUT', '/org-1/invitations/private-invitation', 'org.invitation.update', access],
    ['POST', '/org-1/invitations/private-invitation/cancel', 'org.invitation.cancel'],
    ['POST', '/org-1/users/private-member/access', 'org.member.update', access],
    ['DELETE', '/org-1/users/private-member', 'org.member.remove'],
    ['POST', '/org-1/roles', 'org.role.create', role],
    ['PUT', '/org-1/roles/private-role', 'org.role.update', role],
    ['DELETE', '/org-1/roles/private-role', 'org.role.delete'],
    ['PATCH', '/org-1/default-region', 'org.default_region.update', { defaultRegionId: 'private-region' }],
    ['PUT', '/org-1/experimental-config', 'org.experimental_config.update', { otel: { endpoint: 'private-url' } }],
  ]

  describe.each(memberRequests)('%s %s', (method, path, operation, body) => {
    it.each(results)('sends %s once, with no request details', async (_name, failure, statusClass) => {
      if (failure) work.mockRejectedValue(failure)
      expect(await send(method, path, body)).toBe(statusClass)
      expect(work).toHaveBeenCalledTimes(1)

      expect(events()).toHaveLength(1)
      expect(events()[0]).toMatchObject({
        event: 'cloud.api.operation',
        distinctId: 'user-1',
        groups: { organization: 'org-1' },
        properties: { 'api.operation': operation, 'http.status_class': statusClass },
      })
      expect(dispatch.mock.calls[0][0]).toEqual({ users: ['user-1'], organizations: ['org-1'] })
      expect(JSON.stringify(events())).not.toMatch(/private-|forged-org/)
    })
  })

  const joiningRequests: [path: string, operation: string, organization: string, body?: object][] = [
    ['', 'org.create', 'new-org', { name: 'private-name', defaultRegionId: 'us' }],
    ['/invitations/private-invitation/accept', 'org.invitation.accept', 'joined-org'],
  ]

  describe.each(joiningRequests)('POST %s before membership exists', (path, operation, organization, body) => {
    it('takes the organization from the answer, never from the header', async () => {
      expect(await send('POST', path, body)).toBe('2xx')

      expect(requests()).toHaveLength(1)
      expect(requests()[0]).toMatchObject({
        event: 'cloud.api.operation',
        distinctId: 'user-1',
        groups: { organization },
        properties: { 'api.operation': operation, 'http.status_class': '2xx' },
      })
      for (const [subjects] of dispatch.mock.calls) {
        expect(subjects).toEqual({ users: ['user-1'], organizations: [organization] })
      }
      expect(JSON.stringify(requests())).not.toMatch(/private-/)
      expect(JSON.stringify(mockCapture.mock.calls)).not.toContain('forged-org')
    })

    it('sends a failure with the person only', async () => {
      work.mockRejectedValue(new ConflictException('private-reason'))
      expect(await send('POST', path, body)).toBe('4xx')

      expect(events()).toHaveLength(1)
      expect(events()[0]).toMatchObject({
        event: 'cloud.api.operation',
        distinctId: 'user-1',
        properties: { 'api.operation': operation, 'http.status_class': '4xx' },
      })
      expect(events()[0].groups).toBeUndefined()
      expect(dispatch.mock.calls[0][0]).toEqual({ users: ['user-1'], organizations: [] })
      expect(JSON.stringify(mockCapture.mock.calls)).not.toMatch(/private-|forged-org/)
    })
  })

  it('sends nothing when an organization is deleted', async () => {
    expect(await send('DELETE', '/org-1')).toBe('2xx')
    expect(work).toHaveBeenCalledTimes(1)
    expect(mockCapture).not.toHaveBeenCalled()
  })

  it.each([
    ['POST', '/org-1/leave'],
    ['POST', '/invitations/private-invitation/accept'],
  ])('sends nothing for platform staff: %s %s', async (method, path) => {
    systemRole = SystemRole.ADMIN
    expect(await send(method, path)).toBe('2xx')
    expect(work).toHaveBeenCalledTimes(1)
    expect(mockCapture).not.toHaveBeenCalled()
  })
})
