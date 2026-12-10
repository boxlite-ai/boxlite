/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { HttpStatus, ServiceUnavailableException } from '@nestjs/common'
import { CombinedAuthGuard } from './combined-auth.guard'

import { ReferralRegistrationException } from '../exceptions/referral-registration.exception'

describe('CombinedAuthGuard.handleRequest', () => {
  // Codes pinned as literals: clients branch on these exact strings.
  it.each([
    ['invalid_referral_code', HttpStatus.UNPROCESSABLE_ENTITY],
    ['referral_unavailable', HttpStatus.SERVICE_UNAVAILABLE],
  ] as const)('delivers a %s referral rejection to the client intact', (code, status) => {
    const guard = new CombinedAuthGuard()
    const rejection = new ReferralRegistrationException(code)

    let thrown: unknown
    try {
      guard.handleRequest(rejection, false)
    } catch (error) {
      thrown = error
    }

    // A 401 would send the invitee through a login that cannot help, and count
    // against their failed-authentication budget.
    expect(thrown).toBe(rejection)
    expect((thrown as ReferralRegistrationException).getStatus()).toBe(status)
    expect((thrown as ReferralRegistrationException).getResponse()).toMatchObject({ code })
  })

  it('[R145] answers a rejected credential with a generic 401', () => {
    const guard = new CombinedAuthGuard()

    // A caller must not learn which strategy rejected it: a wrong key and an
    // unknown key have to look identical.
    expect(() => guard.handleRequest(null, false, new Error('jwt malformed'))).toThrow(
      expect.objectContaining({ status: 401, response: { message: 'Invalid credentials', code: 'unauthenticated' } }),
    )
  })

  it('[R118] answers missing credentials with 401 and unauthenticated', () => {
    const guard = new CombinedAuthGuard()

    expect(() => guard.handleRequest(null, false)).toThrow(
      expect.objectContaining({ status: 401, response: { message: 'Invalid credentials', code: 'unauthenticated' } }),
    )
  })

  it('returns the authenticated user on success', () => {
    const guard = new CombinedAuthGuard()
    const user = { userId: 'user-1' }

    expect(guard.handleRequest(null, user)).toBe(user)
  })

  // passport-jwt fails its strategy with whatever the JWKS provider hands back,
  // and Passport delivers that among the failures of the strategies it tried.
  it.each([
    ['the only failure', (outage: ServiceUnavailableException) => outage],
    ['one of several', (outage: ServiceUnavailableException) => [new Error('Invalid credentials'), outage]],
  ])('[R159] answers an identity-provider outage with 503 when it is %s', (_, delivered) => {
    const guard = new CombinedAuthGuard()
    const outage = new ServiceUnavailableException({
      message: 'The identity provider is unavailable.',
      code: 'upstream_unavailable',
    })
    // Passport passes handleRequest the failures of every strategy it tried.
    const handleRequest = guard.handleRequest.bind(guard) as (err: unknown, user: unknown, info: unknown) => unknown

    let thrown: unknown
    try {
      handleRequest(null, false, delivered(outage))
    } catch (error) {
      thrown = error
    }

    // A 503 also keeps the outage out of the failed-authentication budget: a
    // caller with valid keys could not have prevented it.
    expect(thrown).toBe(outage)
    expect(outage.getStatus()).toBe(HttpStatus.SERVICE_UNAVAILABLE)
  })
})
