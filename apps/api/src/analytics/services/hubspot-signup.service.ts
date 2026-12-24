/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { Injectable, Logger } from '@nestjs/common'
import { TypedConfigService } from '../../config/typed-config.service'
import { AnalyticsConsentService } from './analytics-consent.service'

/** HubSpot's anonymous visitor token, the `hubspotutk` cookie value. */
export const hubspotVisitorToken = /^[0-9a-f]{32}$/
const eventName = 'hubspot.signup'
const timeoutMs = 3000

/** The Forms API host: `api.hsforms.com` for na1, `api-<region>.hsforms.com` elsewhere. */
export function hubspotFormsHost(region?: string): string {
  const name = region?.trim().toLowerCase()
  return !name || name === 'na1' ? 'api.hsforms.com' : `api-${name}.hsforms.com`
}

type Outcome = { outcome: 'skipped'; reason: string } | { outcome: 'delivered' | 'rejected'; http_status: number }

/**
 * Submits a new account's verified email and the boxlite.ai HubSpot visitor token to the signup
 * form, so HubSpot attaches that browser's earlier website visits to the contact.
 */
@Injectable()
export class HubSpotSignupService {
  private readonly logger = new Logger('HubSpotSignup')
  private readonly url?: string
  private readonly accessToken?: string
  private readonly pageUri?: string

  constructor(
    private readonly consent: AnalyticsConsentService,
    config: TypedConfigService,
  ) {
    const { portalId, signupFormId, region, accessToken } = config.get('hubspot') ?? {}
    if (portalId && signupFormId && accessToken && /^[0-9]+$/.test(portalId) && /^[0-9a-f-]{36}$/.test(signupFormId)) {
      const path = `/submissions/v3/integration/secure/submit/${portalId}/${signupFormId}`
      this.url = `https://${hubspotFormsHost(region)}${path}`
      this.accessToken = accessToken
      this.pageUri = config.get('dashboardUrl')
    }
  }

  /** Never throws: a failure here must not affect the Console. A failed send is not retried. */
  async link(userId: string, organizationId: string, hutk: string): Promise<void> {
    if (!this.url || !this.accessToken) return this.log({ outcome: 'skipped', reason: 'not_configured' })
    if (!hubspotVisitorToken.test(hutk)) return this.log({ outcome: 'skipped', reason: 'invalid_token' })
    let failure = 'claim_failed'
    try {
      const email = await this.consent.claimHubSpotSignup(userId, organizationId)
      if (!email) return this.log({ outcome: 'skipped', reason: 'claim_not_accepted' })
      failure = 'unreachable'
      const response = await fetch(this.url, {
        method: 'POST',
        headers: { authorization: `Bearer ${this.accessToken}`, 'content-type': 'application/json' },
        body: JSON.stringify({
          fields: [{ objectTypeId: '0-1', name: 'email', value: email }],
          context: { hutk, ...(this.pageUri && { pageUri: this.pageUri, pageName: 'BoxLite Console' }) },
        }),
        signal: AbortSignal.timeout(timeoutMs),
      })
      this.log({ outcome: response.ok ? 'delivered' : 'rejected', http_status: response.status })
    } catch {
      this.log({ outcome: 'skipped', reason: failure })
    }
  }

  private log(result: Outcome): void {
    this.logger.log(eventName + ' ' + result.outcome, { 'event.name': eventName, ...result })
  }
}
