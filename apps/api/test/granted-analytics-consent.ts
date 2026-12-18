import type { AnalyticsConsentService, AnalyticsSubjects } from '../src/analytics/services/analytics-consent.service'

/** Transport tests exercise person-keyed events from granted users. Database authorization is covered separately. */
export const grantedAnalyticsConsent = {
  async dispatch(_subjects: AnalyticsSubjects, _at: Date, send: (personal: boolean) => Promise<void>) {
    await send(true)
    return true
  },
} as AnalyticsConsentService
