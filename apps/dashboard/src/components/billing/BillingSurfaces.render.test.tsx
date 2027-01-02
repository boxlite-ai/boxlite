// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { act, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter, useLocation } from 'react-router-dom'
import { within } from '@testing-library/dom'
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest'
import { type OrganizationPlan, type OrganizationWallet, type Plan } from '@/billing-api'
import { CycleOverview } from './CycleOverview'
import { PlanComparison } from './PlanComparison'

vi.mock('@/hooks/queries/useUsagePricesQuery', () => ({ useUsagePricesQuery: () => ({ data: undefined }) }))
vi.mock('@/hooks/use-mobile', () => ({ useIsMobile: () => false }))
const wallet: OrganizationWallet = {
  name: 'Test',
  balanceCents: 2000,
  ongoingBalanceCents: 1000,
  creditDetails: [],
  creditCardConnected: true,
}
const catalog: Plan[] = [
  {
    id: 'starter',
    name: 'NoSubscription',
    priceMonthlyCents: 1900,
    includedQuotaCents: 3000,
    concurrencyLimit: 20,
    selfServe: true,
  },
  {
    id: 'pro',
    name: 'Starter',
    priceMonthlyCents: 14900,
    includedQuotaCents: 25000,
    concurrencyLimit: 100,
    selfServe: true,
  },
  {
    id: 'max',
    name: 'Team',
    priceMonthlyCents: 49900,
    includedQuotaCents: 90000,
    concurrencyLimit: 1000,
    selfServe: true,
  },
]
const plan: OrganizationPlan = {
  planId: 'pro',
  planName: 'Pro',
  status: 'active',
  cycleFrom: new Date('2026-08-01'),
  cycleTo: new Date('2026-09-01'),
  includedQuotaCents: 25000,
  quotaConsumedCents: 6250,
  quotaRemainingCents: 18750,
}
let root: Root | undefined
beforeAll(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
})
afterEach(() => {
  act(() => root?.unmount())
  document.body.innerHTML = ''
  vi.useRealTimers()
})
function render(content: ReactNode) {
  const host = document.createElement('div')
  document.body.append(host)
  act(() => {
    root = createRoot(host)
    root.render(content)
  })
  return host
}
function RouteProbe() {
  return <output>{useLocation().pathname}</output>
}

describe('billing surface contracts', () => {
  it('distinguishes the destinations of repeated upgrade actions by accessible name', () => {
    const host = render(
      <MemoryRouter>
        <PlanComparison
          plans={[
            { ...catalog[0], priceMonthlyCents: 0 },
            { ...catalog[1], priceMonthlyCents: 1000 },
            { ...catalog[2], priceMonthlyCents: 10000 },
          ]}
        />
      </MemoryRouter>,
    )
    const view = within(host)
    expect(view.getByRole('button', { name: 'Upgrade to Starter' }).textContent).toContain('Upgrade')
    expect(view.getByRole('button', { name: 'Upgrade to Team' }).textContent).toContain('Upgrade')
    expect(view.getByRole('link', { name: 'Book a call about Custom' }).textContent).toContain('Book a call')
  })

  it('uses catalog money for the subscription value comparison', () => {
    const host = render(
      <MemoryRouter>
        <PlanComparison plans={catalog} />
      </MemoryRouter>,
    )
    expect(host.querySelector('thead')?.textContent).toContain('$149')
    expect(host.querySelector('thead')?.textContent).toContain('$250 included usage')
    const quota = [...host.querySelectorAll('tr')].find(
      (tr) => tr.querySelector('th')?.textContent === 'Included usage value',
    )
    expect(quota?.textContent).toContain('$250')
  })

  it('compares documented limits, prices and bonuses without inventing billing cycles', () => {
    const host = render(
      <MemoryRouter>
        <PlanComparison plans={catalog} organizationPlan={plan} />
      </MemoryRouter>,
    )
    const row = (label: string) =>
      [...host.querySelectorAll('tr')].find((tr) => tr.querySelector('th')?.textContent === label)!
    expect(host.querySelector('thead')?.textContent).toContain('Starter')
    expect(host.querySelector('thead')?.textContent).toContain('Starter$149')
    expect(host.querySelector('thead')?.textContent).not.toContain('/ month')
    expect(row('Included usage value').textContent).toContain('$30$250$900')
    expect(within(host).getByRole('row', { name: /Published Box size/ }).textContent).toContain('1C · 2G · 10G')
    const totals = row('Total Boxes (including stopped)')
    expect([...totals.querySelectorAll('td')].map((td) => td.textContent)).toEqual([
      '20',
      '100',
      '1,000',
      'By agreement',
    ])
    expect([...row('Published running count').querySelectorAll('td')].map((td) => td.textContent)).toEqual([
      '2',
      '80',
      '1,000',
      'By agreement',
    ])
    expect([...row('Retention reference point').querySelectorAll('td')].map((td) => td.textContent)).toEqual([
      'Payment becomes overdue',
      'Subscription ends',
      'Subscription ends',
      'By agreement',
    ])
    expect(row('Maximum time after that point').textContent).toContain('24 hours48 hours72 hours')
    expect(row('Hosted secrets').querySelectorAll('td')[2].textContent).toBe('Unlimited')
    expect(row('Box usage dashboard').querySelectorAll('td')[2].textContent).toBe('Included')
    expect(row('Key management')).toBeUndefined()
    expect(row('Enterprise SSO').textContent).toContain('Coming soon')
  })
  it('distinguishes a zero Box allowance from unlimited and unknown', () => {
    const plans = catalog.map((entry, i) => ({ ...entry, concurrencyLimit: [0, null, -1][i] }))
    const host = render(
      <MemoryRouter>
        <PlanComparison plans={plans} />
      </MemoryRouter>,
    )
    const total = within(host).getByRole('row', { name: /Total Boxes \(including stopped\)/ })
    expect(
      within(total)
        .getAllByRole('cell')
        .map((cell) => cell.textContent),
    ).toEqual(['0', 'Unlimited', '—Not specified', 'By agreement'])
  })
  it.each([
    [1, '1 Second'],
    [3600, '1 Hour'],
    [5400, '1h 30m'],
    [86401, '1d 1s'],
  ])('shows the exact %i-second offer alongside the regular price', (durationSeconds, label) => {
    const host = render(
      <MemoryRouter>
        <PlanComparison
          plans={[
            { ...catalog[1], name: 'Starter', priceMonthlyCents: 1000 },
            { ...catalog[2], name: 'Team', priceMonthlyCents: 10000 },
          ]}
          trialOffers={[
            { name: 'Team', eligible: true, durationSeconds },
            { name: 'Starter', eligible: true, durationSeconds: 259200 },
          ]}
        />
      </MemoryRouter>,
    )
    const [, starter, team] = host.querySelectorAll('thead th')
    expect(starter.textContent).toContain('Free Trial 3 Days')
    expect(team.textContent).toContain('Team$100')
    expect(team.textContent).toContain(`Free Trial ${label}`)
    const row = [...host.querySelectorAll('tr')].find((tr) => tr.cells[0].textContent === 'Trial eligibility')!
    expect(row.cells[2].textContent).toBe(`${String(label).toLowerCase()} · card verification required`)
  })
  it('keeps documented benefits attached to named tiers when the catalogue is reordered or incomplete', () => {
    const host = render(
      <MemoryRouter>
        <PlanComparison
          plans={[
            { ...catalog[2], name: 'Team' },
            { ...catalog[0], name: 'NoSubscription' },
            { ...catalog[1], name: 'Unrecognized', priceMonthlyCents: 1234 },
          ]}
        />
      </MemoryRouter>,
    )
    const headers = host.querySelectorAll('thead th')
    expect(headers[1].textContent).toContain('Team$499')
    expect(headers[2].textContent).toContain('Pay as you go')
    expect(headers[3].textContent).toContain('Unrecognized$12.34')
    const row = [...host.querySelectorAll('tr')].find((tr) => tr.querySelector('th')?.textContent === 'Hosted secrets')!
    expect([...row.querySelectorAll('td')].map((td) => td.textContent)).toEqual([
      'Unlimited',
      '2',
      '—Not specified',
      'By agreement',
    ])
  })
  it.each([undefined, { ...plan, status: 'canceled' as const }])(
    'shows PAYG as current without an active subscription',
    (subscription) => {
      const host = render(
        <MemoryRouter>
          <PlanComparison
            plans={catalog.map((entry, index) => ({ ...entry, priceMonthlyCents: [0, 1000, 10000][index] }))}
            organizationPlan={subscription}
          />
          <RouteProbe />
        </MemoryRouter>,
      )
      const payg = host.querySelectorAll('thead th')[1]
      const button = payg.querySelector('button')
      expect(button?.textContent).toBe('Current plan')
      expect(button?.disabled).toBe(true)
      act(() => button?.click())
      expect(host.querySelector('output')?.textContent).toBe('/')
    },
  )
  it('exposes unspecified allowances and benefits to screen readers', () => {
    const host = render(
      <MemoryRouter>
        <PlanComparison plans={[...catalog, { ...catalog[2], id: 'extra', name: 'Extra' }]} />
      </MemoryRouter>,
    )
    for (const label of ['Usage funding', 'Trial eligibility', 'Volumes']) {
      const row = [...host.querySelectorAll('tr')].find((tr) => tr.querySelector('th')?.textContent === label)!
      expect(row.querySelector('[aria-hidden="true"]')?.textContent).toBe('—')
      expect(row.querySelector('.sr-only')?.textContent).toBe('Not specified')
    }
  })
  it('uses the catalog amount for Team funding and handles an unlimited allowance', () => {
    const host = render(
      <MemoryRouter>
        <PlanComparison plans={[catalog[2], { ...catalog[1], includedQuotaCents: null }]} />
      </MemoryRouter>,
    )
    const funding = [...host.querySelectorAll('tr')].find((r) => r.cells[0].textContent === 'Usage funding')
    if (!funding) throw new Error('Missing Usage funding row')
    expect(funding.cells[1].textContent).toBe('$900 included quota, then wallet')
    expect(funding.cells[2].textContent).toBe('Unlimited')
  })
  it('handles empty and extra catalogue entries without inventing benefits', () => {
    const host = render(
      <MemoryRouter>
        <PlanComparison plans={[]} />
        <PlanComparison plans={[...catalog, { ...catalog[2], id: 'extra', name: 'Extra' }]} />
      </MemoryRouter>,
    )
    expect(host.textContent).toContain('No plans are available right now.')
    const row = within(host).getByRole('row', { name: /Published Box size/ })
    expect(within(row).getAllByRole('cell')[3].textContent).toBe('—Not specified')
  })
  it('presents PAYG without a monthly price and prevents non-owner plan actions', () => {
    const host = render(
      <MemoryRouter>
        <PlanComparison
          plans={[{ ...catalog[0], name: 'NoSubscription', priceMonthlyCents: 0 }, ...catalog.slice(1)]}
          canManage={false}
        />
        <RouteProbe />
      </MemoryRouter>,
    )
    expect(host.querySelectorAll('thead th')[1].textContent).toContain('Pay as you go')
    expect(host.querySelectorAll('thead th')[1].textContent).not.toContain('$0')
    expect([...host.querySelectorAll('button')].every((button) => button.disabled)).toBe(true)
    expect(host.querySelectorAll('colgroup col[class]')).toHaveLength(1)
    expect(host.querySelector('a[href="mailto:support@boxlite.ai"]')).toBeNull()
  })
  it('offers contact instead of checkout when catalogue prices differ from the displayed design', () => {
    const host = render(
      <MemoryRouter>
        <PlanComparison plans={catalog} organizationPlan={plan} />
        <RouteProbe />
      </MemoryRouter>,
    )
    expect(host.querySelector('thead')?.textContent).toContain('Starter$149')
    expect(host.querySelectorAll('thead a[href="https://boxlite.ai/contact"]')).toHaveLength(3)
    expect(within(host).getByRole('link', { name: 'Contact us about Team' }).textContent).toContain('Contact us')
    expect([...host.querySelectorAll('thead button')].every((button) => button.disabled)).toBe(true)
    expect(host.querySelector('output')?.textContent).toBe('/')
  })
  it.each([true, false])('shows the legacy column last and prevents selecting it for owner=%s', (canManage) => {
    const legacy = {
      ...catalog[1],
      id: 'legacy',
      name: 'Starter (legacy)',
      priceMonthlyCents: 500,
      includedQuotaCents: 2000,
      concurrencyLimit: 40,
      selfServe: true,
    }
    const starter = {
      ...catalog[1],
      name: 'Starter',
      priceMonthlyCents: 1000,
      includedQuotaCents: 10000,
      concurrencyLimit: 80,
    }
    const host = render(
      <MemoryRouter>
        <PlanComparison
          plans={[catalog[0], legacy, starter, { ...catalog[2], priceMonthlyCents: 10000, includedQuotaCents: 100000 }]}
          canManage={canManage}
          trialOffers={[
            { name: legacy.name, eligible: true, durationSeconds: 259200 },
            { name: starter.name, eligible: true, durationSeconds: 259200 },
          ]}
        />
      </MemoryRouter>,
    )
    const headers = host.querySelectorAll('thead th')
    expect(headers[2].textContent).toContain('Starter$10')
    expect(headers[4].textContent).toContain('Custom')
    expect(headers[5].textContent).toBe('Starter (legacy)$5/mo')
    expect(headers[5].querySelector('button, a')).toBeNull()
    const row = (label: string) => {
      const found = [...host.querySelectorAll('tr')].find((r) => r.cells[0].textContent === label)
      if (!found) throw new Error(`Missing row ${label}`)
      return found.cells
    }
    const funding = row('Usage funding')
    expect(funding[1].textContent).toBe('Usage charged to your wallet')
    expect(funding[4].textContent).toBe('By agreement')
    expect(funding[2].textContent).toBe('$100 included quota, then wallet')
    expect(funding[3].textContent).toBe('$1,000 included quota, then wallet')
    expect(funding[5].textContent).toBe('$20 included quota, then wallet')
    const domains = row('Bring your own domains')
    expect([1, 2, 3, 5].map((index) => domains[index].textContent)).toEqual(['0', '0', '10', '0'])
    const included = row('Included usage value')
    expect(included[2].textContent).toBe('$100')
    expect(included[3].textContent).toBe('$1,000')
    expect(included[5].textContent).toBe('$20')
    expect(row('Usage per dollar')[3].textContent).toBe('10× PAYG')
    expect(host.textContent).toContain('Total Boxes (including stopped)')
    expect(row('Total Boxes (including stopped)')[2].textContent).toBe('80')
    expect(row('Published running count')[2].textContent).toBe('80')
    expect(row('Published Box size')[2].textContent).toBe('2C · 4G · 20G')
    expect(row('Total Boxes (including stopped)')[5].textContent).toBe('40')
    expect(row('Trial eligibility')[2].textContent).toContain('3 days · card verification required')
  })
  it.each([
    { organizationPlan: { ...plan, planId: 'legacy' }, label: 'Current plan' },
    { organizationPlan: { ...plan, pendingPlanId: 'legacy', cycleTo: new Date(2026, 8, 1) }, label: 'Starts Sep 1' },
  ])('keeps the legacy subscription status $label', ({ organizationPlan, label }) => {
    const legacy = { ...catalog[1], id: 'legacy', name: 'Starter (legacy)', priceMonthlyCents: 500 }
    const host = render(
      <MemoryRouter>
        <PlanComparison plans={[catalog[1], legacy]} organizationPlan={organizationPlan} />
      </MemoryRouter>,
    )
    const status = host.querySelector('thead th:last-child button')
    expect(status?.textContent).toBe(label)
    expect(status?.hasAttribute('disabled')).toBe(true)
  })
  it.each([1000, 500, 499])('checks the Starter catalogue price before checkout (%i cents)', (priceMonthlyCents) => {
    const host = render(
      <MemoryRouter>
        <PlanComparison plans={[{ ...catalog[1], priceMonthlyCents }]} />
        <RouteProbe />
      </MemoryRouter>,
    )
    const starter = host.querySelectorAll('thead th')[1]
    expect(starter.textContent).toContain(`Starter$${priceMonthlyCents / 100}`)
    if (priceMonthlyCents === 1000) {
      expect(starter.querySelector('a')).toBeNull()
      const button = starter.querySelector('button')!
      expect(button.disabled).toBe(false)
      act(() => button.click())
      expect(host.querySelector('output')?.textContent).toBe('/dashboard/billing/plan/pro')
    } else {
      expect(starter.querySelector('button')).toBeNull()
      expect(starter.querySelector('a')?.getAttribute('href')).toBe('https://boxlite.ai/contact')
      expect(host.querySelector('output')?.textContent).toBe('/')
    }
  })
  it('keeps the settled total, source meters and individual credit expirations distinct', () => {
    const grantedAt = new Date(2026, 11, 1).getTime() / 1000
    const expiresAt = new Date(2026, 11, 31).getTime() / 1000
    const host = render(
      <CycleOverview
        wallet={{
          ...wallet,
          balanceCents: 8845,
          ongoingBalanceCents: 8745,
          creditDetails: [
            {
              type: 'planIncluded',
              includeCreditCents: 2000,
              remainingCreditCents: 1845,
              consumedCreditCents: 155,
              grantedAt: new Date(2026, 11, 3).getTime() / 1000,
              expiresAt: new Date(2027, 0, 3).getTime() / 1000,
            },
            {
              type: 'granted',
              includeCreditCents: 3000,
              remainingCreditCents: 2000,
              consumedCreditCents: 1000,
              grantedAt,
              expiresAt,
            },
            {
              type: 'granted',
              includeCreditCents: 5000,
              remainingCreditCents: 4000,
              consumedCreditCents: 1000,
              grantedAt,
              expiresAt,
            },
            {
              type: 'purchased',
              includeCreditCents: 5000,
              remainingCreditCents: 5000,
              consumedCreditCents: 0,
              grantedAt: new Date(2026, 10, 1).getTime() / 1000,
            },
          ],
        }}
        organizationPlan={plan}
        catalogPlan={catalog[1]}
      />,
    )
    const view = within(host)
    expect(view.getByRole('heading', { name: 'Credit detail' })).toBeDefined()
    const table = view.getByRole('table', { name: 'Credit detail' })
    const rows = within(table).getAllByRole('row')
    expect(rows.map((row) => [...row.children].map((cell) => cell.textContent))).toEqual([
      ['#', 'Credits received', 'Credit type', 'Usage', 'Granted on', 'Expires on'],
      ['1', '$20.00', 'Plan Included', '7.75%', 'Dec 3, 2026', 'Jan 3, 2027'],
      ['2', '$30.00', 'Granted', '33.33%', 'Dec 1, 2026', 'Dec 31, 2026'],
      ['3', '$50.00', 'Granted', '20%', 'Dec 1, 2026', 'Dec 31, 2026'],
      ['4', '$50.00', 'Purchased', '0%', 'Nov 1, 2026', 'Never'],
    ])
    expect(view.getByRole('heading', { name: 'Subscribed Plan' })).toBeDefined()
    expect(host.textContent).toContain('Pro$149/mo')
    expect(host.textContent).toContain('Settled credit balance$88.45')
    expect(host.textContent).not.toContain('$87.45')
    expect(host.textContent).toContain('Plan Included Credits$18.45Credits used$1.55 / $20.00')
    expect(host.textContent).toContain('Granted Credits$60.00Credits used$20.00 / $80.00')
    expect(host.textContent).toContain('Purchased Credits$50.00Credits used$0.00 / $50.00')
    expect(host.textContent).not.toContain('FREE TRIAL')
  })
  it('keeps cents in the subscribed monthly price', () => {
    const catalogPlan = { ...catalog[1], priceMonthlyCents: 1099 }
    const host = render(<CycleOverview wallet={wallet} organizationPlan={plan} catalogPlan={catalogPlan} />)
    expect(host.textContent).toContain('$10.99/mo')
  })

  it('shows the remaining trial time in the active subscription summary', () => {
    vi.useFakeTimers()
    vi.setSystemTime(new Date(2026, 7, 4))
    const host = render(
      <CycleOverview
        wallet={wallet}
        organizationPlan={{
          ...plan,
          trial: {
            startedAt: new Date('2026-08-01T00:00:00.000Z'),
            endsAt: new Date(2026, 7, 7),
            conversionAmountCents: 14900,
            currency: 'USD',
            conversionState: 'not_attempted',
          },
        }}
        catalogPlan={catalog[1]}
      />,
    )
    expect(host.textContent).toContain('Pro$149/mo')
    expect(host.textContent).toContain('FREE TRIAL')
    expect(host.textContent).toMatch(/3\s*days\s*left/)
    expect(host.textContent).toContain('Trial ends Aug 7, 2026')
  })
  it('keeps all three empty categories visible and preserves debt without a subscription', () => {
    const host = render(<CycleOverview wallet={{ ...wallet, balanceCents: -125, ongoingBalanceCents: -225 }} />)
    expect(host.textContent).toContain('Pay as you go')
    expect(host.textContent).toContain('Settled credit balance-$1.25')
    expect(host.textContent).toContain('No active credits.')
    for (const label of ['Plan Included Credits', 'Granted Credits', 'Purchased Credits']) {
      expect(host.textContent).toContain(label + '$0.00')
    }
  })
  it('distinguishes an unlimited plan from an empty category', () => {
    const unlimited = { ...plan, includedQuotaCents: null, quotaRemainingCents: null }
    const host = render(<CycleOverview wallet={wallet} organizationPlan={unlimited} />)
    expect(host.textContent).toContain('Plan Included CreditsUnlimited')
    expect(host.textContent).toContain('Granted Credits$0.00')
  })
  it('does not report zero balances when the wallet omits its breakdown', () => {
    const host = render(<CycleOverview wallet={{ ...wallet, creditDetails: undefined }} organizationPlan={plan} />)
    expect(host.textContent).toContain('Settled credit balance$20.00')
    expect(host.textContent).toContain('Granted Credits—')
    expect(host.textContent).toContain('Credit details unavailable.')
    expect(host.textContent).not.toContain('Credits used')
  })
  it('keeps current plan disabled and routes upgrade and downgrade to confirmation', () => {
    const host = render(
      <MemoryRouter>
        <PlanComparison
          plans={catalog.map((entry, index) => ({ ...entry, priceMonthlyCents: [0, 1000, 10000][index] }))}
          organizationPlan={plan}
        />
        <RouteProbe />
      </MemoryRouter>,
    )
    const buttons = [...host.querySelectorAll('button')]
    expect(buttons.find((button) => button.textContent === 'Current plan')?.disabled).toBe(true)
    act(() => buttons.find((button) => button.textContent?.includes('Upgrade'))!.click())
    expect(host.querySelector('output')?.textContent).toBe('/dashboard/billing/plan/max')
    act(() => buttons.find((button) => button.textContent?.includes('Downgrade'))!.click())
    expect(host.querySelector('output')?.textContent).toBe('/dashboard/billing/plan/starter')
    expect(host.textContent).not.toContain('support@boxlite.ai')
    expect(host.querySelector('a[href="https://boxlite.ai/contact"]')?.textContent).toContain('Book a call')
    expect(host.querySelector('a[href="https://boxlite.ai/contact"]')?.getAttribute('target')).toBe('_blank')
  })
})
