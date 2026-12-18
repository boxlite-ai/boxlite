/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Request } from 'express'
import * as jose from 'jose'
import { JwksClient, JwksRateLimitError, SigningKeyNotFoundError } from 'jwks-rsa'
import { CombinedAuthGuard } from './combined-auth.guard'
import { JwtStrategy } from './jwt.strategy'
import { UserService } from '../user/user.service'
import { LoginEventRecorder } from './login-event.recorder'
import { Context } from '../common/context/context'

import { ReferralRegistrationException } from '../exceptions/referral-registration.exception'

function buildStrategy(protectedRegistration = true, legalEnabled = false) {
  const createdUser = { id: 'user-1', role: 'user', email: 'new@boxlite.dev' }

  const userService = {
    findOne: jest.fn().mockResolvedValue(null),
    create: jest.fn().mockResolvedValue(createdUser),
    update: jest.fn(),
  } as unknown as UserService

  const loginEvents = { recordFirstUse: jest.fn().mockResolvedValue(undefined) } as unknown as LoginEventRecorder

  const strategy = new JwtStrategy(
    { jwksUri: 'https://example.com/.well-known/jwks.json', audience: 'aud', issuer: 'iss' },
    userService,
    {
      get: (key: string) => {
        if (key === 'dashboardUrl') return 'https://console.example.com'
        if (key === 'turnstile' && protectedRegistration) return { sitekey: 'configured' }
        if (key === 'legal' && legalEnabled) return { tosVersion: 'current', privacyVersion: 'current' }
      },
      getOrThrow: () => 'us',
    } as never,
    loginEvents,
  )

  return { strategy, userService, loginEvents }
}

it.each([
  [new JwksRateLimitError('limited'), 503, 'upstream_unavailable'],
  [Object.assign(new Error('DNS'), { code: 'EAI_AGAIN' }), 503, 'upstream_unavailable'],
  [new SigningKeyNotFoundError('unknown kid'), 401, 'unauthenticated'],
] as const)('classifies signing key failure %s', async (error, status, code) => {
  const keys = jest.spyOn(JwksClient.prototype, 'getKeys').mockRejectedValue(error)
  try {
    const { strategy } = buildStrategy()
    const header = Buffer.from(JSON.stringify({ alg: 'RS256', kid: 'key' })).toString('base64url')
    const request = { headers: { authorization: `Bearer ${header}.e30.c2ln` } } as Request
    const failure = new Promise((fail) => Object.assign(strategy, { fail }).authenticate(request))
    const result = failure.then((info) => new CombinedAuthGuard().handleRequest(null, false, [info]))
    await expect(result).rejects.toMatchObject({ status, response: { code } })
  } finally {
    keys.mockRestore()
  }
})

describe('JwtStrategy.validate — local account access', () => {
  it.each([undefined, '', '   ', 42])(
    'rejects an unusable identity before accessing local accounts (%s)',
    async (sub) => {
      const { strategy, userService, loginEvents } = buildStrategy()
      const request = { get: jest.fn() } as unknown as Request

      await expect(strategy.validate(request, { sub })).rejects.toMatchObject({ status: 401 })

      expect(userService.findOne).not.toHaveBeenCalled()
      expect(userService.create).not.toHaveBeenCalled()
      expect(userService.update).not.toHaveBeenCalled()
      expect(loginEvents.recordFirstUse).not.toHaveBeenCalled()
    },
  )

  it('blocks automatic user creation when the last instance enables legal without Turnstile', async () => {
    const request = { get: jest.fn() } as unknown as Request
    const existing = buildStrategy(false, true)
    const lastDisabled = buildStrategy(false, false)
    const fresh = { sub: 'github|new-user', email: 'new@gmail.com' }

    await expect(existing.strategy.validate(request, fresh)).rejects.toMatchObject({
      status: 403,
      response: { code: 'registration_required', message: expect.stringContaining('https://console.example.com') },
    })
    await expect(lastDisabled.strategy.validate(request, fresh)).resolves.toBeDefined()

    const lastEnabled = buildStrategy(false, true)
    await expect(lastEnabled.strategy.validate(request, fresh)).rejects.toMatchObject({
      status: 403,
      response: { code: 'registration_required' },
    })
    expect(existing.userService.create).not.toHaveBeenCalled()
    expect(lastEnabled.userService.create).not.toHaveBeenCalled()
  })

  it('records the first login after automatic registration when protection is disabled', async () => {
    const { strategy, userService, loginEvents } = buildStrategy(false)
    const request = { get: jest.fn().mockReturnValue(undefined) } as unknown as Request
    const payload = { sub: 'user-1', email: 'new@boxlite.dev', email_verified: true, iat: 1000, exp: 4600 }

    await strategy.validate(request, payload)

    expect(userService.create).toHaveBeenCalledWith(
      expect.objectContaining({ id: 'user-1', email: 'new@boxlite.dev', defaultOrganizationDefaultRegionId: 'us' }),
      Context.user({ userId: 'user-1', authMethod: 'jwt' }),
      undefined,
    )
    expect(loginEvents.recordFirstUse).toHaveBeenCalledWith('user-1', payload)
  })

  // The header name is pinned as a literal: OpenAPI publishes it to clients.
  it('hands the raw referral header to account creation', async () => {
    const { strategy, userService } = buildStrategy(false)
    const request = {
      get: jest.fn((name: string) => (name === 'X-BoxLite-Referral-Code' ? ' abcd2345ef ' : undefined)),
    } as unknown as Request

    await strategy.validate(request, { sub: 'user-1', email: 'new@boxlite.dev', email_verified: true })

    expect(userService.create).toHaveBeenCalledWith(
      expect.objectContaining({ id: 'user-1' }),
      Context.user({ userId: 'user-1', authMethod: 'jwt' }),
      ' abcd2345ef ',
    )
  })

  it('does not read the referral header for an existing account', async () => {
    const { strategy, userService } = buildStrategy(false)
    jest.mocked(userService.findOne).mockResolvedValue({
      id: 'user-1',
      name: 'Existing User',
      email: 'new@boxlite.dev',
      emailVerified: true,
      role: 'user',
    } as never)
    const request = { get: jest.fn().mockReturnValue(undefined) } as unknown as Request

    await strategy.validate(request, { sub: 'user-1', email: 'new@boxlite.dev', email_verified: true })

    expect(userService.create).not.toHaveBeenCalled()
    expect(request.get).not.toHaveBeenCalledWith('X-BoxLite-Referral-Code')
  })

  it('refuses the request without recording a login when the referral is refused', async () => {
    const { strategy, userService, loginEvents } = buildStrategy(false)
    const refusal = new ReferralRegistrationException('invalid_referral_code')
    jest.mocked(userService.create).mockRejectedValue(refusal)
    const request = { get: jest.fn().mockReturnValue('ABCD2345EF') } as unknown as Request

    await expect(
      strategy.validate(request, { sub: 'user-1', email: 'new@boxlite.dev', email_verified: true }),
    ).rejects.toBe(refusal)
    expect(loginEvents.recordFirstUse).not.toHaveBeenCalled()
  })

  it.each([undefined, '', '   '])('rejects a new OIDC user without a registration email (%s)', async (email) => {
    const { strategy, userService, loginEvents } = buildStrategy()
    const request = { get: jest.fn() } as unknown as Request

    await expect(strategy.validate(request, { sub: 'github|new-user', email })).rejects.toMatchObject({
      status: 403,
      response: { code: 'registration_required' },
    })

    expect(userService.create).not.toHaveBeenCalled()
    expect(loginEvents.recordFirstUse).not.toHaveBeenCalled()
  })

  it('allows an existing user whose email domain is now disposable', async () => {
    const { strategy, userService, loginEvents } = buildStrategy()
    const user = { id: 'auth0|existing', name: 'Existing User', email: 'existing@mailinator.com', emailVerified: true }
    jest.mocked(userService.findOne).mockResolvedValue(user as never)
    const request = { get: jest.fn() } as unknown as Request

    await expect(
      strategy.validate(request, { sub: user.id, email: user.email, email_verified: true }),
    ).resolves.toMatchObject({ userId: user.id, email: user.email })

    expect(userService.create).not.toHaveBeenCalled()
    expect(loginEvents.recordFirstUse).toHaveBeenCalledTimes(1)
  })

  it('preserves an existing OIDC user login without an email claim', async () => {
    const { strategy, userService, loginEvents } = buildStrategy()
    const user = { id: 'github|existing', name: 'Existing User', email: '', emailVerified: false }
    jest.mocked(userService.findOne).mockResolvedValue(user as never)
    const request = { get: jest.fn() } as unknown as Request

    await expect(strategy.validate(request, { sub: user.id })).resolves.toMatchObject({ userId: user.id })

    expect(userService.create).not.toHaveBeenCalled()
    expect(loginEvents.recordFirstUse).toHaveBeenCalledTimes(1)
  })

  // Third-party MCP clients get access tokens without profile claims (#2404).
  it('keeps a known user email and name when the token carries neither', async () => {
    const { strategy, userService } = buildStrategy()
    const user = {
      id: 'google-oauth2|existing',
      name: 'Existing User',
      email: 'existing@gmail.com',
      emailVerified: true,
    }
    jest.mocked(userService.findOne).mockResolvedValue(user as never)
    const request = { get: jest.fn() } as unknown as Request

    await expect(strategy.validate(request, { sub: user.id })).resolves.toMatchObject({
      userId: user.id,
      email: user.email,
    })

    expect(userService.update).not.toHaveBeenCalled()
  })

  // The login Action is the only email-verification gate; the API trusts the
  // tokens it lets through, whether or not they carry `email_verified`.
  it('admits a known database user whose MCP token carries no email_verified', async () => {
    const { strategy, userService } = buildStrategy()
    const user = { id: 'auth0|existing', name: 'Existing User', email: 'existing@boxlite.dev', emailVerified: true }
    jest.mocked(userService.findOne).mockResolvedValue(user as never)
    const request = { get: jest.fn() } as unknown as Request

    await expect(strategy.validate(request, { sub: user.id })).resolves.toMatchObject({ userId: user.id })

    expect(userService.update).not.toHaveBeenCalled()
  })

  it('preserves an existing user login when the provider updates their email to a disposable domain', async () => {
    const { strategy, userService, loginEvents } = buildStrategy()
    const user = { id: 'github|existing', name: 'Existing User', email: 'existing@gmail.com', emailVerified: true }
    jest.mocked(userService.findOne).mockResolvedValue(user as never)
    const request = { get: jest.fn() } as unknown as Request

    await strategy.validate(request, { sub: user.id, email: 'existing@mailinator.com', email_verified: true })

    expect(userService.create).not.toHaveBeenCalled()
    expect(userService.update).toHaveBeenCalledWith(user.id, { email: 'existing@mailinator.com' })
    expect(loginEvents.recordFirstUse).toHaveBeenCalledTimes(1)
  })
})

describe('JwtStrategy.verifyToken', () => {
  afterEach(() => jest.restoreAllMocks())

  it('returns the payload of a token without profile claims', async () => {
    const { strategy } = buildStrategy()
    const payload = { sub: 'auth0|123' }
    jest.spyOn(jose, 'jwtVerify').mockResolvedValue({
      payload,
      protectedHeader: { alg: 'RS256' },
    } as any)

    await expect(strategy.verifyToken('verified-token')).resolves.toMatchObject(payload)
  })

  // Rauthy signs tokens for MCP clients it registers dynamically with EdDSA.
  async function signedBy(alg: 'EdDSA' | 'RS256' | 'ES256') {
    const { strategy } = buildStrategy()
    const { publicKey, privateKey } = await jose.generateKeyPair(alg, { crv: alg === 'EdDSA' ? 'Ed25519' : undefined })
    const jwk = { ...(await jose.exportJWK(publicKey)), alg, kid: 'k1' }
    ;(strategy as unknown as { JWKS: unknown }).JWKS = jose.createLocalJWKSet({ keys: [jwk] })
    const token = await new jose.SignJWT({ sub: 'u1', scope: 'write:boxes' })
      .setProtectedHeader({ alg, kid: 'k1' })
      .setIssuer('iss')
      .setAudience(['dyn$client', 'http://localhost:3001/mcp'])
      .setExpirationTime('5m')
      .sign(privateKey)
    return { strategy, token }
  }

  it.each(['EdDSA', 'RS256'] as const)('accepts an MCP token signed with %s', async (alg) => {
    const { strategy, token } = await signedBy(alg)
    await expect(strategy.verifyMcpToken(token, 'http://localhost:3001/mcp')).resolves.toMatchObject({ sub: 'u1' })
  })

  it('rejects an MCP token signed with another algorithm', async () => {
    const { strategy, token } = await signedBy('ES256')
    await expect(strategy.verifyMcpToken(token, 'http://localhost:3001/mcp')).rejects.toThrow(jose.errors.JOSEError)
  })

  it('keeps EdDSA out of every non-MCP verification', async () => {
    const { strategy, token } = await signedBy('EdDSA')
    await expect(strategy.verifyToken(token, 'http://localhost:3001/mcp')).rejects.toThrow(
      jose.errors.JOSEAlgNotAllowed,
    )
  })
})
