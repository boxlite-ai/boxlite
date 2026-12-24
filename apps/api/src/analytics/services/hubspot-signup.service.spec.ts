/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { Logger } from '@nestjs/common'
import type { DataSource } from 'typeorm'
import type { TypedConfigService } from '../../config/typed-config.service'
import { HubSpotSignupService, hubspotFormsHost } from './hubspot-signup.service'

const hutk = '0123456789abcdef0123456789abcdef'
const email = 'new.user@example.test'
const token = 'pat-na2-secret'
const formId = '1b2c3d4e-5f60-4a7b-8c9d-0e1f2a3b4c5d'

function service(settings: Record<string, string | undefined>, user?: object) {
  const query = jest.fn(async () => (user ? [user] : []))
  const config = {
    get: (key: string) =>
      key === 'hubspot' ? settings : key === 'dashboardUrl' ? 'https://app.boxlite.test' : undefined,
  }
  return new HubSpotSignupService({ query } as unknown as DataSource, config as unknown as TypedConfigService)
}

const configured = { portalId: '247552853', signupFormId: formId, region: 'na2', accessToken: token }
const newUser = { email, emailVerified: true, createdAt: new Date(Date.now() - 60_000) }

describe('HubSpot signup linking', () => {
  let fetchMock: jest.SpyInstance
  let logged: string[]
  beforeEach(() => {
    fetchMock = jest.spyOn(globalThis, 'fetch').mockResolvedValue(new Response(null, { status: 204 }))
    logged = []
    jest.spyOn(Logger.prototype, 'log').mockImplementation((message, context) => {
      logged.push(JSON.stringify([message, context]))
    })
  })
  afterEach(() => jest.restoreAllMocks())

  it.each([
    [undefined, 'api.hsforms.com'],
    ['', 'api.hsforms.com'],
    ['na1', 'api.hsforms.com'],
    ['NA2', 'api-na2.hsforms.com'],
    ['eu1', 'api-eu1.hsforms.com'],
  ])('uses the Forms host for region %s', (region, expected) => {
    expect(hubspotFormsHost(region)).toBe(expected)
  })

  it('submits the record email and the visitor token to the regional secure endpoint', async () => {
    await service(configured, newUser).link('user', hutk)
    expect(fetchMock).toHaveBeenCalledTimes(1)
    const [url, init] = fetchMock.mock.calls[0]
    expect(url).toBe(`https://api-na2.hsforms.com/submissions/v3/integration/secure/submit/247552853/${formId}`)
    expect(init.headers.authorization).toBe(`Bearer ${token}`)
    expect(JSON.parse(init.body)).toEqual({
      fields: [{ objectTypeId: '0-1', name: 'email', value: email }],
      context: { hutk, pageUri: 'https://app.boxlite.test', pageName: 'BoxLite Console' },
    })
    expect(init.signal).toBeInstanceOf(AbortSignal)
  })

  it.each([
    ['no token', { ...configured, accessToken: undefined }, newUser],
    ['no form', { ...configured, signupFormId: undefined }, newUser],
    ['a malformed portal', { ...configured, portalId: '24755x' }, newUser],
    ['an unverified email', configured, { ...newUser, emailVerified: false }],
    ['no email', configured, { ...newUser, email: null }],
    ['an account over a day old', configured, { ...newUser, createdAt: new Date(Date.now() - 25 * 3600_000) }],
    ['an unknown user', configured, undefined],
  ])('sends nothing with %s', async (_case, settings, user) => {
    await service(settings, user).link('user', hutk)
    expect(fetchMock).not.toHaveBeenCalled()
  })

  it('sends nothing for a malformed token', async () => {
    await service(configured, newUser).link('user', 'ABC')
    expect(fetchMock).not.toHaveBeenCalled()
  })

  it.each([
    ['a rejection', () => fetchMock.mockResolvedValue(new Response('bad', { status: 400 })), 'rejected'],
    ['a server error', () => fetchMock.mockResolvedValue(new Response('down', { status: 503 })), 'rejected'],
    ['a timeout', () => fetchMock.mockRejectedValue(new DOMException('timed out', 'TimeoutError')), 'skipped'],
    ['a network error', () => fetchMock.mockRejectedValue(new TypeError('fetch failed')), 'skipped'],
  ])('survives %s and logs no personal data', async (_case, fail, outcome) => {
    fail()
    await expect(service(configured, newUser).link('user', hutk)).resolves.toBeUndefined()
    expect(logged.join('\n')).toContain(`hubspot.signup ${outcome}`)
    for (const secret of [email, hutk, token]) expect(logged.join('\n')).not.toContain(secret)
  })

  it('logs a delivery without personal data', async () => {
    await service(configured, newUser).link('user', hutk)
    expect(logged.join('\n')).toContain('hubspot.signup delivered')
    for (const secret of [email, hutk, token]) expect(logged.join('\n')).not.toContain(secret)
  })
})
