/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

const mockCapture = jest.fn()
jest.mock('../analytics/services/consent-bound-posthog', () => ({
  ConsentBoundPostHog: jest.fn(() => ({ deliver: mockCapture, shutdown: jest.fn(), on: jest.fn() })),
}))

import { ConflictException, INestApplication, Logger } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import type { AddressInfo } from 'node:net'
import { AnalyticsConsentService } from '../analytics/services/analytics-consent.service'
import { AccountFactsService } from '../analytics/services/account-facts.service'
import { AnalyticsService } from '../analytics/services/analytics.service'
import { ApiKeyController } from '../api-key/api-key.controller'
import { ApiKeyService } from '../api-key/api-key.service'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { BoxState } from '../box/enums/box-state.enum'
import { BoxService } from '../box/services/box.service'
import { BoxStateWaiterService } from '../box/services/box-state-waiter.service'
import { CheckpointRecoverService } from '../box/services/checkpoint-recover.service'
import { BoxliteBoxController } from '../boxlite-rest/boxlite-box.controller'
import { CommerceBoxLimitService } from '../boxlite-rest/commerce-box-limit.service'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { TypedConfigService } from '../config/typed-config.service'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { BoxUsageService } from '../usage/services/box-usage.service'
import { SystemRole } from '../user/enums/system-role.enum'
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

/** Every request runs the real controller, so the event comes from the route the router reports. */
describe('PostHog events for Box and API key requests', () => {
  const box = { id: 'box-1', name: 'private-box-name', organizationId: 'org-1', state: BoxState.STARTED }
  const key = { apiKey: { name: 'key', permissions: [], createdAt: new Date(1) }, value: 'private-key-value' }
  let app: INestApplication
  let work: jest.Mock

  beforeEach(async () => {
    mockCapture.mockReset()
    jest.spyOn(Logger.prototype, 'log').mockImplementation(() => undefined)
    jest.spyOn(Logger.prototype, 'error').mockImplementation(() => undefined)
    work = jest.fn(async () => undefined)
    const boxResult = async () => {
      await work()
      return box
    }
    const moduleRef = await Test.createTestingModule({
      controllers: [BoxliteBoxController, ApiKeyController],
      providers: [
        AnalyticsService,
        { provide: AnalyticsConsentService, useValue: grantedAnalyticsConsent },
        { provide: AccountFactsService, useValue: noAccountFacts },
        { provide: TypedConfigService, useValue: config },
        {
          provide: BoxService,
          useValue: {
            create: boxResult,
            start: boxResult,
            stop: boxResult,
            destroy: boxResult,
            updateInboundEnabled: boxResult,
            findOneByIdOrName: async () => ({ ...box, state: BoxState.STOPPED }),
            toBoxDto: async () => box,
            assertCommerciallyAdmitted: () => undefined,
          },
        },
        {
          provide: ApiKeyService,
          useValue: {
            createApiKey: async () => {
              await work()
              return key
            },
          },
        },
        { provide: OrganizationUserService, useValue: {} },
        { provide: BoxStateWaiterService, useValue: { waitForStarted: async () => box } },
        { provide: CommerceBoxLimitService, useValue: { resolveMaxCreatedBoxes: async () => undefined } },
        { provide: CheckpointRecoverService, useValue: {} },
        { provide: BoxUsageService, useValue: {} },
      ],
    })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .overrideGuard(OrganizationResourceActionGuard)
      .useValue({ canActivate: () => true })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate: (context: any) => {
          context.switchToHttp().getRequest().user = {
            role: SystemRole.USER,
            userId: 'user-1',
            organizationId: 'org-1',
            organization: { id: 'org-1' },
            organizationUser: { userId: 'user-1', organizationId: 'org-1', role: 'owner', assignedRoles: [] },
          }
          return true
        },
      })
      .compile()
    app = moduleRef.createNestApplication()
    app.setGlobalPrefix('api')
    app.useGlobalInterceptors(new MetricsInterceptor(config as never, moduleRef.get(AnalyticsService)))
    await app.listen(0, '127.0.0.1')
  })

  afterEach(async () => {
    await app?.close()
    jest.restoreAllMocks()
  })

  describe.each([
    ['POST', '/api/v1/boxes', 'box.create', ['cloud.box.create']],
    ['POST', '/api/v1/cloud/boxes', 'box.create', ['cloud.box.create']],
    ['POST', '/api/v1/boxes/box-1/start', 'box.start', ['cloud.box.start']],
    ['POST', '/api/v1/boxes/box-1/stop', 'box.stop', []],
    ['DELETE', '/api/v1/boxes/box-1', 'box.delete', []],
    ['PUT', '/api/v1/boxes/box-1/network/inbound', 'network.inbound.update', []],
    ['POST', '/api/api-keys', 'api_key.create', []],
  ])('%s %s', (method, path, operation, readiness) => {
    it.each([
      ['a success', undefined, '2xx'],
      ['a failure', new ConflictException('private-reason'), '4xx'],
    ])('sends %s once', async (_name, failure, statusClass) => {
      if (failure) work.mockRejectedValue(failure)
      const { port } = app.getHttpServer().address() as AddressInfo
      const response = await fetch(`http://127.0.0.1:${port}${path}`, {
        method,
        headers: { 'content-type': 'application/json' },
        ...(method !== 'DELETE' && { body: JSON.stringify(path.endsWith('inbound') ? { mode: 'enabled' } : {}) }),
      })
      expect(`${Math.floor(response.status / 100)}xx`).toBe(statusClass)

      const sent = mockCapture.mock.calls.map(([event]) => event)
      expect(new Set(sent.map(({ event }) => event))).toEqual(new Set(['cloud.api.operation', ...readiness]))
      const requests = sent.filter(({ event }) => event === 'cloud.api.operation')
      expect(requests).toHaveLength(1)
      expect(requests[0].properties).toMatchObject({ 'api.operation': operation, 'http.status_class': statusClass })
      expect(JSON.stringify(sent)).not.toMatch(/private-/)
    })
  })
})
