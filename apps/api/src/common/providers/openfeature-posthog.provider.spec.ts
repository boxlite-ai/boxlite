/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { createServer } from 'node:http'
import { AddressInfo } from 'node:net'
import { OpenFeaturePostHogProvider } from './openfeature-posthog.provider'
import { AnalyticsConsentService } from '../../analytics/services/analytics-consent.service'
import { noAccountFacts } from '../../../test/no-account-facts'
import { AnalyticsService } from '../../analytics/services/analytics.service'
import { TypedConfigService } from '../../config/typed-config.service'
import { readPostHogRequest } from '../../../test/posthog-request'

it('evaluates identified rollouts after refusal without ingesting an exposure event', async () => {
  const requests: { path: string; body: Record<string, unknown> }[] = []
  let enabled = true
  const server = createServer(async (req, res) => {
    requests.push({ path: req.url!, body: await readPostHogRequest(req) })
    res.setHeader('Content-Type', 'application/json')
    res.end(
      JSON.stringify({
        flags: {
          rollout: { key: 'rollout', value: enabled },
          variant: { key: 'variant', value: 'beta' },
          limits: { key: 'limits', value: { max: 3 } },
        },
      }),
    )
  })
  await new Promise<void>((r) => server.listen(0, '127.0.0.1', r))
  const host = 'http://127.0.0.1:' + (server.address() as AddressInfo).port
  const config: Record<string, string> = { 'posthog.apiKey': 'phc_test', 'posthog.host': host }
  const consent = Object.create(AnalyticsConsentService.prototype) as AnalyticsConsentService
  const check = jest.spyOn(consent, 'dispatch').mockResolvedValue(false)
  const analytics = new AnalyticsService(
    { get: (key: string) => config[key] } as TypedConfigService,
    consent,
    noAccountFacts,
  )
  const provider = new OpenFeaturePostHogProvider({
    apiKey: 'phc_test',
    clientOptions: { host },
    reportExposure: (flag, value, user, org) =>
      analytics.capture(
        { event: '$feature_flag_called', distinctId: user, properties: { flag, value } },
        { users: [user], organizations: org ? [org] : [] },
      ),
  })
  try {
    const context = { targetingKey: 'actor', organizationId: 'organization' }
    const logger = { debug: jest.fn(), info: jest.fn(), warn: jest.fn(), error: jest.fn() }
    for (enabled of [true, false]) {
      const result = await provider.resolveBooleanEvaluation('rollout', !enabled, context, logger)
      expect(result.value).toBe(enabled)
    }
    expect((await provider.resolveStringEvaluation('variant', 'control', context, logger)).value).toBe('beta')
    expect((await provider.resolveObjectEvaluation('limits', { max: 1 }, context, logger)).value).toEqual({ max: 3 })
    expect((await provider.resolveObjectEvaluation('missing', { max: 1 }, context, logger)).value).toEqual({ max: 1 })
    await provider.onClose()
    await analytics.onApplicationShutdown()
    expect(check).toHaveBeenCalledTimes(3)
    expect(requests).toHaveLength(5)
    for (const { path, body } of requests) {
      expect(path).toMatch(/^\/flags\/\?v=4(?:&|$)/)
      expect(body).toMatchObject({ distinct_id: 'actor', groups: { organization: 'organization' } })
    }
  } finally {
    await provider.onClose()
    await analytics.onApplicationShutdown()
    await new Promise<void>((r) => server.close(() => r()))
  }
})
