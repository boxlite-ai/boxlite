/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

/**
 * What one sign-in, or one renewed token, leaves behind: the real Auth0
 * Post-Login Action puts its claims on the token, the real recorder reads
 * them, and the event goes to the log and to PostHog. Only this test catches
 * the Action and the API disagreeing on the claim.
 */
const mockDeliver = jest.fn()
jest.mock('../analytics/services/consent-bound-posthog', () => ({
  ConsentBoundPostHog: jest.fn(() => ({ deliver: mockDeliver, shutdown: async () => undefined, on: jest.fn() })),
}))

import { Logger } from '@nestjs/common'
import { Redis } from 'ioredis'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { runInNewContext } from 'node:vm'
import { grantedAnalyticsConsent } from '../../test/granted-analytics-consent'
import { noAccountFacts } from '../../test/no-account-facts'
import { AnalyticsService } from '../analytics/services/analytics.service'
import { TypedConfigService } from '../config/typed-config.service'
import { IssuedToken, LoginEventRecorder } from './login-event.recorder'

const HOUR_MS = 60 * 60 * 1000
const CONSOLE = { protocol: 'oidc-basic-profile', redirect_uri: 'https://app.example.com/callback' }
const CLI = { protocol: 'oidc-basic-profile', redirect_uri: 'http://127.0.0.1:5555/callback' }

type Claims = Record<string, unknown>

function loadPolicy() {
  const source = readFileSync(join(__dirname, '../../../infra/bootstrap/auth0/login-policy.js'), 'utf8')
    .replace('__BOXLITE_CLIENT_ID_JSON__', JSON.stringify('spa_123'))
    .replace(/__[A-Z0-9_]+_JSON__/g, JSON.stringify(''))
  const policy: Record<string, (event: unknown, api: unknown) => Promise<void>> = {}
  runInNewContext(source, { exports: policy })
  return policy
}

/** The claims on the token Auth0 issues for a person who last signed in `age` milliseconds ago. */
async function claimsFor(transaction: Record<string, string>, age: number): Promise<Claims> {
  const claims: Claims = {}
  await loadPolicy().onExecutePostLogin(
    {
      authentication: { methods: [{ name: 'federated', timestamp: new Date(Date.now() - age).toISOString() }] },
      client: { client_id: 'spa_123' },
      connection: { name: 'github', strategy: 'github' },
      transaction,
      user: { user_id: 'github|55', email: 'ada@example.com', email_verified: true, name: 'Ada' },
    },
    { accessToken: { setCustomClaim: (name: string, value: unknown) => (claims[name] = value) } },
  )
  return claims
}

describe('the sign-in event, from the Auth0 policy to the log and PostHog', () => {
  const settings: Record<string, string> = { 'posthog.apiKey': 'phc_test', 'posthog.host': 'https://us.posthog.com' }
  let analytics: AnalyticsService
  let log: jest.SpyInstance

  beforeEach(() => {
    mockDeliver.mockReset()
    log = jest.spyOn(Logger.prototype, 'log').mockImplementation(() => undefined)
    analytics = new AnalyticsService(
      { get: (key: string) => settings[key] } as unknown as TypedConfigService,
      grantedAnalyticsConsent as never,
      noAccountFacts as never,
    )
  })

  afterEach(async () => {
    await analytics.onApplicationShutdown()
    jest.restoreAllMocks()
  })

  /** The API's first request with a token carrying `claims`. */
  async function firstUse(claims: Claims) {
    const claimed = new Set<string>()
    const redis = { set: async (key: string) => (claimed.has(key) ? null : (claimed.add(key), 'OK')) }
    const now = Math.floor(Date.now() / 1000)
    const token = { ...claims, iat: now, exp: now + 3600 } as IssuedToken
    await new LoginEventRecorder(redis as unknown as Redis).recordFirstUse('github|55', token)
    return {
      logged: log.mock.calls
        .filter(([message]) => message === 'user.login success')
        .map(([, attributes]) => attributes),
      sent: mockDeliver.mock.calls.map(([event]) => event.event),
    }
  }

  it.each([
    ['signing in to the Console', CONSOLE, 0, 'true', ['user.login']],
    ['signing in to the CLI from a browser that already has a session', CLI, HOUR_MS, 'true', ['user.login']],
    ['a second Console tab an hour later', CONSOLE, HOUR_MS, 'false', []],
    ['a refresh token', { protocol: 'oauth2-refresh-token' }, 0, 'false', []],
  ])('%s', async (_case, transaction, age, newSignIn, expectedInPostHog) => {
    const { logged, sent } = await firstUse(await claimsFor(transaction, age))

    expect(sent).toEqual(expectedInPostHog)
    // Other systems read the log to see that a person came back, so a renewal stays in it.
    expect(logged).toEqual([
      expect.objectContaining({
        'event.name': 'user.login',
        'event.outcome': 'success',
        'correlation.id': 'github|55',
        'event.timestamp': expect.any(String),
        'auth.new_sign_in': newSignIn,
      }),
    ])
  })

  it('sends a token from a provider that does not say, and leaves the field out', async () => {
    const { logged, sent } = await firstUse({})

    expect(sent).toEqual(['user.login'])
    expect(logged).toHaveLength(1)
    expect(logged[0]).not.toHaveProperty(['auth.new_sign_in'])
  })
})
