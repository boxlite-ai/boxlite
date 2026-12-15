// @vitest-environment jsdom
import { afterEach, expect, it } from 'vitest'
import { readPendingPlanUpgrade, rememberPlanUpgrade } from './pending-plan-upgrade'

afterEach(() => sessionStorage.clear())

it('resumes a plain pending upgrade', () => {
  rememberPlanUpgrade({ userId: 'user', organizationId: 'org', planId: 'team' })
  expect(readPendingPlanUpgrade()).toMatchObject({ userId: 'user', organizationId: 'org', planId: 'team' })
})

it('ignores a record left by the retired Welcome checkout', () => {
  const welcome = { priceMonthlyCents: 500, phase: 'payment' }
  sessionStorage.setItem(
    'boxlite.billing.pendingUpgrade',
    JSON.stringify({ userId: 'user', organizationId: 'org', planId: 'go', welcome, expiresAt: Date.now() + 60_000 }),
  )
  expect(readPendingPlanUpgrade()).toBeNull()
})
