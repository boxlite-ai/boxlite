// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { getByRole } from '@testing-library/dom'
import { StrictMode, act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter, Route, Routes } from 'react-router-dom'
import { toast } from 'sonner'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { BoxliteError } from '@/api/errors'
import { ConsoleTrackerFixture } from '@/components/tests/ConsoleTrackerFixture'
import { RoutePath } from '@/enums/RoutePath'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { DEFAULT_PAGE_SIZE } from '@/constants/Pagination'
import Billing from '../Billing'
import BillingPlanChange from '../BillingPlanChange'

const api = vi.hoisted(() => ({
  downgradePlan: vi.fn(),
  getOrganizationCheckoutUrl: vi.fn(),
  getOrganizationOnboarding: vi.fn(),
  getOrganizationPlan: vi.fn(),
  getOrganizationWallet: vi.fn(),
  getPlanTrialEligibility: vi.fn(),
  getUsagePrices: vi.fn(),
  listAllPaymentMethods: vi.fn(),
  getOrganizationBillingPortalUrl: vi.fn(),
  listInvoices: vi.fn(),
  listWalletTransactions: vi.fn(),
  listPlans: vi.fn(),
  post: vi.fn(),
  upgradePlan: vi.fn(),
}))
const viewer = vi.hoisted(() => ({
  organizationId: 'org-1',
  userId: 'user-1',
  role: 'owner',
  status: 'ready',
  refresh: vi.fn(),
}))
vi.mock('sonner', () => ({ toast: { error: vi.fn(), success: vi.fn(), info: vi.fn() } }))
vi.mock('@/hooks/useApi', () => ({
  useApi: () => ({
    billingApi: api,
    axiosInstance: { post: api.post },
    getOrganizationOnboarding: api.getOrganizationOnboarding,
  }),
}))
vi.mock('@/hooks/useOrganizations', () => ({
  useOrganizations: () => ({
    organizations: [{ id: viewer.organizationId, name: 'Acme' }],
    refreshOrganizations: vi.fn(),
  }),
}))
vi.mock('@/hooks/useConfig', () => ({ useConfig: () => ({ billingApiUrl: 'https://billing.example.test' }) }))
vi.mock('react-oidc-context', () => ({
  useAuth: () => ({ user: { profile: { sub: viewer.userId, email_verified: true } } }),
}))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => {
    const member = { organizationId: viewer.organizationId, userId: viewer.userId, role: viewer.role }
    return {
      selectedOrganization: { id: viewer.organizationId, name: 'Acme' },
      authenticatedUserOrganizationMember: viewer.role && viewer.status === 'ready' ? member : null,
      organizationMembers: viewer.role && viewer.status === 'ready' ? [member] : [],
      organizationMembersStatus: viewer.status,
      refreshOrganizationMembers: viewer.refresh,
    }
  },
}))

const pro = {
  id: 'pro',
  name: 'Pro',
  priceMonthlyCents: 14_900,
  includedQuotaCents: 25_000,
  concurrencyLimit: 100,
  selfServe: true,
}
const wallet = { name: 'Acme', balanceCents: 0, ongoingBalanceCents: 0, creditCardConnected: false }
const setupUrl = 'https://checkout.stripe.com/c/pay/cs_test_setup'
const authenticationUrl = 'https://invoice.stripe.com/i/test_authentication'
let location: URL, host: HTMLDivElement, root: Root | undefined, client: QueryClient

beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  vi.resetAllMocks()
  Object.assign(viewer, { organizationId: 'org-1', userId: 'user-1', role: 'owner', status: 'ready' })
  viewer.refresh.mockResolvedValue([])
  sessionStorage.clear()
  localStorage.clear()
  api.getOrganizationCheckoutUrl.mockResolvedValue(setupUrl)
  api.getOrganizationOnboarding.mockResolvedValue({ useCase: 'exploring', note: '' })
  api.getOrganizationPlan.mockResolvedValue(null)
  api.getOrganizationWallet.mockResolvedValue(wallet)
  api.getPlanTrialEligibility.mockResolvedValue([{ name: pro.name, eligible: true, durationSeconds: 259_200 }])
  api.listAllPaymentMethods.mockResolvedValue([])
  api.getOrganizationBillingPortalUrl.mockResolvedValue('')
  api.listInvoices.mockResolvedValue({ items: [], totalItems: 0, totalPages: 0 })
  api.listWalletTransactions.mockResolvedValue({ items: [], totalItems: 0, totalPages: 0 })
  api.listPlans.mockResolvedValue([pro])
  api.post.mockResolvedValue({})
  api.getUsagePrices.mockResolvedValue({ schemaVersion: 1, currency: 'USD', prices: [] })
  api.upgradePlan.mockResolvedValueOnce(setupUrl).mockResolvedValue(undefined)
  location = new URL(window.location.href)
  vi.stubGlobal(
    'window',
    new Proxy(window, {
      get: (target, key) => (key === 'location' ? location : Reflect.get(target, key, target)),
    }),
  )
  host = document.createElement('div')
  document.body.append(host)
})

async function unmount() {
  if (!root) return
  await act(async () => root!.unmount())
  root = undefined
  client.clear()
}

afterEach(async () => {
  await unmount()
  host.remove()
  sessionStorage.clear()
  localStorage.clear()
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

// A document navigation drops the React tree and its queries but keeps the tab's session storage.
async function visit(path: string, retainedClient?: QueryClient) {
  if (retainedClient) await act(async () => root?.unmount())
  else await unmount()
  location = new URL(path, 'https://console.example.test')
  root = createRoot(host)
  client =
    retainedClient ?? new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } })
  await act(async () =>
    root!.render(
      <StrictMode>
        <QueryClientProvider client={client}>
          <MemoryRouter initialEntries={[path]}>
            <ConsoleTrackerFixture organizationId={viewer.organizationId}>
              <Routes>
                <Route path={RoutePath.BILLING_PLAN_CHANGE} element={<BillingPlanChange />} />
                <Route path={RoutePath.BILLING} element={<Billing />} />
              </Routes>
            </ConsoleTrackerFixture>
          </MemoryRouter>
        </QueryClientProvider>
      </StrictMode>,
    ),
  )
}

async function eventually(assert: () => void, timeout = 1000) {
  await vi.waitFor(
    async () => {
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 0))
      })
      assert()
    },
    { timeout },
  )
}

async function confirmPlan(expectedUrl = setupUrl) {
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  const subscribe = () => [...host.querySelectorAll('button')].find((button) => button.textContent === 'Subscribe')
  await eventually(() => expect(subscribe()?.disabled).toBe(false))
  await act(async () => subscribe()!.click())
  await eventually(() => expect(location.href).toBe(expectedUrl))
  expect(api.upgradePlan).toHaveBeenCalledExactlyOnceWith('org-1', 'pro')
}

async function returnToBilling() {
  await visit(RoutePath.BILLING)
  await eventually(() => {
    expect(host.querySelector('h1')?.textContent).toBe('Billing')
    expect(client.isFetching()).toBe(0)
    expect(client.isMutating()).toBe(0)
  }, 5000)
}

function connectCard() {
  api.getOrganizationWallet.mockResolvedValue({ ...wallet, creditCardConnected: true })
}

it('submits the confirmed plan once after card setup, including across a Billing reload', async () => {
  await confirmPlan()
  connectCard()
  await returnToBilling()
  await eventually(() =>
    expect(api.upgradePlan.mock.calls).toEqual([
      ['org-1', 'pro'],
      ['org-1', 'pro'],
    ]),
  )
  await returnToBilling()
  expect(api.upgradePlan).toHaveBeenCalledTimes(2)
})

it('leaves a canceled card setup closed when a card is later added independently', async () => {
  await confirmPlan()
  await returnToBilling()
  connectCard()
  await returnToBilling()
  expect(api.upgradePlan).toHaveBeenCalledTimes(1)
}, 10_000)

it('abandons the upgrade when Back restores its confirmation page', async () => {
  await confirmPlan()
  await act(async () => {
    window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true }))
  })
  const cancel = [...host.querySelectorAll('button')].find((button) => button.textContent === 'Cancel')!
  expect(cancel.disabled).toBe(false)
  connectCard()
  await act(async () => cancel.click())
  await eventually(() => expect(host.querySelector('h1')?.textContent).toBe('Billing'))
  expect(api.upgradePlan).toHaveBeenCalledTimes(1)
})

it('does not submit an expired checkout on a later Billing visit', async () => {
  await confirmPlan()
  connectCard()
  vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 24 * 60 * 60 * 1000)
  await returnToBilling()
  expect(api.upgradePlan).toHaveBeenCalledTimes(1)
})

it('waits for the saved card to become visible before submitting the plan', async () => {
  await confirmPlan()
  let cardConnected = false
  const walletRead = vi.fn(() => Promise.resolve({ ...wallet, creditCardConnected: cardConnected }))
  api.getOrganizationWallet.mockImplementation(walletRead)
  await visit(RoutePath.BILLING)
  await eventually(() => expect(walletRead).toHaveBeenCalled())
  expect(api.upgradePlan).toHaveBeenCalledTimes(1)
  expect(host.querySelector('[role="status"]')?.textContent).toMatch(/checking/i)
  cardConnected = true
  await eventually(() => expect(api.upgradePlan).toHaveBeenCalledTimes(2), 5000)
  expect(api.upgradePlan).toHaveBeenLastCalledWith('org-1', 'pro')
}, 10_000)

it('skips an upgrade when the confirmed plan is already active on return', async () => {
  await confirmPlan()
  connectCard()
  api.getOrganizationPlan.mockResolvedValue({
    planId: pro.id,
    planName: pro.name,
    status: 'active',
    cycleFrom: new Date('2026-11-01'),
    cycleTo: new Date('2026-12-01'),
    includedQuotaCents: 25_000,
    quotaConsumedCents: 0,
    quotaRemainingCents: 25_000,
  })
  await returnToBilling()
  expect(api.upgradePlan).toHaveBeenCalledTimes(1)
})

it('follows the resumed payment authentication URL without submitting again on its return', async () => {
  api.upgradePlan.mockResolvedValueOnce(authenticationUrl)
  await confirmPlan()
  connectCard()
  await visit(RoutePath.BILLING)
  await eventually(() => expect(location.href).toBe(authenticationUrl))
  await returnToBilling()
  expect(api.upgradePlan).toHaveBeenCalledTimes(2)
})

it('keeps an existing-card payment authentication separate from card setup', async () => {
  connectCard()
  api.upgradePlan.mockReset().mockResolvedValueOnce(authenticationUrl)
  await confirmPlan(authenticationUrl)
  await returnToBilling()
  expect(api.upgradePlan).toHaveBeenCalledTimes(1)
})

it.each([
  ['getOrganizationPlan', 1],
  ['upgradePlan', 2],
] as const)('shows a %s failure and leaves any further submission to the owner', async (operation, expectedCalls) => {
  await confirmPlan()
  connectCard()
  api[operation].mockRejectedValueOnce(new BoxliteError('Billing request failed'))
  await returnToBilling()
  await eventually(() => expect(toast.error).toHaveBeenCalled())
  await returnToBilling()
  expect(api.upgradePlan).toHaveBeenCalledTimes(expectedCalls)
})

it.each([
  ['organizationId', 'org-2'],
  ['userId', 'user-2'],
  ['role', 'member'],
] as const)('does not submit across a change in %s', async (field, value) => {
  await confirmPlan()
  connectCard()
  viewer[field] = value
  await returnToBilling()
  expect(api.upgradePlan).toHaveBeenCalledTimes(1)
})

it('opens ordinary Billing with a connected card without submitting an upgrade', async () => {
  connectCard()
  await returnToBilling()
  expect(api.upgradePlan).not.toHaveBeenCalled()
})

it('states the trial terms when the owner is eligible for the plan', async () => {
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(host.textContent).toContain('you pay $0 in subscription fees for 3 days'))
  expect(host.textContent).toContain('renews monthly at $149.00')
})

it('states only the plan effect when no trial applies', async () => {
  api.getPlanTrialEligibility.mockResolvedValue([{ name: pro.name, eligible: false, durationSeconds: 0 }])
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(host.textContent).toContain('Subscribe'))
  await eventually(() => expect(client.isFetching()).toBe(0))
  expect(host.textContent).not.toContain('subscription fees')
})

const team = { ...pro, id: 'team', name: 'Team', priceMonthlyCents: 49_900 }
function clickButton(label: string) {
  const target = button(label)
  if (!target) throw new Error('Missing button ' + label)
  target.click()
}

const button = (label: string) => [...host.querySelectorAll('button')].find((b) => b.textContent?.trim() === label)

function trialPlan() {
  const startedAt = new Date(Date.now() - 86_400_000)
  const endsAt = new Date(Date.now() + 172_800_000)
  return {
    planId: team.id,
    planName: team.name,
    status: 'active',
    cycleFrom: startedAt,
    cycleTo: endsAt,
    includedQuotaCents: 90_000,
    quotaConsumedCents: 20_000,
    quotaRemainingCents: 70_000,
    trial: { startedAt, endsAt, conversionAmountCents: 49_900, currency: 'USD', conversionState: 'not_attempted' },
  }
}

async function changeTrial(url: string, plan = trialPlan()) {
  api.listPlans.mockResolvedValue([pro, team])
  api.getOrganizationPlan.mockResolvedValue(plan)
  api.downgradePlan.mockResolvedValueOnce(url)
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(button('Confirm downgrade')?.disabled).toBe(false))
  await act(async () => clickButton('Confirm downgrade'))
  await eventually(() => expect(location.href).toBe(url))
  expect(api.downgradePlan).toHaveBeenCalledExactlyOnceWith('org-1', 'pro')
}

it('shows only the target values on a first subscription', async () => {
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(button('Subscribe')?.disabled).toBe(false))
  expect(host.textContent).not.toContain('No subscription')
  expect(host.textContent).toContain('$149/mo')
  expect(host.textContent).toContain('1.67×')
  expect(host.textContent).toContain('full allowance')
})

it('labels the organization and both plans before confirming an upgrade', async () => {
  api.listPlans.mockResolvedValue([pro, { ...team, priceMonthlyCents: 10_050_025, includedQuotaCents: null }])
  api.getOrganizationPlan.mockResolvedValue({ ...trialPlan(), planId: pro.id, planName: pro.name, trial: undefined })
  await visit(`${RoutePath.BILLING_PLAN}/team`)
  await eventually(() => expect(button('Confirm upgrade')?.disabled).toBe(false))
  expect(host.textContent).toContain('Acme')
  const comparison = getByRole(host, 'table', { name: 'Plan details' })
  expect(getByRole(comparison, 'columnheader', { name: 'Pro' })).toBeDefined()
  expect(getByRole(comparison, 'columnheader', { name: 'Team' })).toBeDefined()
  expect(comparison.textContent).toContain('Unlimited')
  expect(host.textContent).not.toContain('×')
  expect(host.textContent).toContain('final charge')
  await act(async () => clickButton('Compare plans'))
  await eventually(() => expect(getByRole(host, 'tab', { name: 'Plans' }).getAttribute('aria-selected')).toBe('true'))
  expect(api.upgradePlan).not.toHaveBeenCalled()
})

it('preserves cents for the monthly charge and allowance', async () => {
  api.listPlans.mockResolvedValue([{ ...pro, priceMonthlyCents: 1099, includedQuotaCents: 5025 }])
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(button('Subscribe')?.disabled).toBe(false))
  expect(host.textContent).toContain('$10.99/mo')
  expect(host.textContent).toContain('$50.25')
  expect(host.textContent).toContain('renews monthly at $10.99')
})

it('waits for eligibility before making the first purchase available', async () => {
  const response = Promise.withResolvers<unknown[]>()
  api.getPlanTrialEligibility.mockReturnValue(response.promise)
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(api.getPlanTrialEligibility).toHaveBeenCalled())
  expect(button('Subscribe')?.disabled).not.toBe(false)
  await act(async () => response.resolve([]))
  await eventually(() => expect(button('Subscribe')?.disabled).toBe(false))
})

it('billing recovery retries eligibility before allowing a first purchase', async () => {
  api.getPlanTrialEligibility.mockRejectedValueOnce(new Error('Offline'))
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(host.textContent).toContain('Could not check trial eligibility'))
  expect(button('Subscribe')).toBeUndefined()
  await act(async () => clickButton('Retry'))
  await eventually(() => expect(button('Subscribe')?.disabled).toBe(false))
  expect(api.upgradePlan).not.toHaveBeenCalled()
})

it('billing recovery waits for membership before showing purchase controls', async () => {
  viewer.status = 'loading'
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  expect(host.textContent).toContain('Loading plan details')
  expect(button('Subscribe')).toBeUndefined()
})

it('billing recovery blocks a downgrade while a trial payment is pending', async () => {
  const plan = trialPlan()
  api.listPlans.mockResolvedValue([pro, team])
  api.getOrganizationPlan.mockResolvedValue({ ...plan, trial: { ...plan.trial, conversionState: 'pending' } })
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(host.textContent).toContain('Check the trial payment in Billing'))
  expect(button('Confirm downgrade')).toBeUndefined()
})

it('offers role retry instead of leaving a plan change loading forever', async () => {
  viewer.status = 'error'
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(button('Retry')).toBeDefined())
  await act(async () => clickButton('Retry'))
  expect(viewer.refresh).toHaveBeenCalledOnce()
  expect(api.upgradePlan).not.toHaveBeenCalled()
})

it('treats a completed empty membership read as a resolved non-owner', async () => {
  viewer.role = ''
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(host.textContent).toContain('Plan changes are owner-only'))
})

it('preserves a confirmed setup across a role lookup failure on return', async () => {
  await confirmPlan()
  connectCard()
  viewer.status = 'error'
  await visit(RoutePath.BILLING)
  await eventually(() => expect(button('Retry')).toBeDefined())
  expect(api.upgradePlan).toHaveBeenCalledTimes(1)
  viewer.status = 'ready'
  await returnToBilling()
  expect(api.upgradePlan).toHaveBeenCalledTimes(2)
})

it('resumes a verified trial downgrade once and follows issuer authentication without replay', async () => {
  await changeTrial(setupUrl)
  connectCard()
  api.downgradePlan.mockResolvedValueOnce(authenticationUrl)
  await visit(RoutePath.BILLING)
  await eventually(() => expect(location.href).toBe(authenticationUrl))
  await returnToBilling()
  expect(api.downgradePlan).toHaveBeenCalledTimes(2)
  expect(api.upgradePlan).not.toHaveBeenCalled()
  expect(host.textContent).toContain('Payment unconfirmed')
})

it('rejects a setup return when the source trial has converted', async () => {
  const plan = trialPlan()
  await changeTrial(setupUrl, plan)
  connectCard()
  api.getOrganizationPlan.mockResolvedValue({ ...plan, trial: undefined })
  await returnToBilling()
  expect(api.downgradePlan).toHaveBeenCalledOnce()
  expect(api.upgradePlan).not.toHaveBeenCalled()
})

it('billing recovery skips a first subscription when another plan starts during setup', async () => {
  await confirmPlan()
  connectCard()
  api.getOrganizationPlan.mockResolvedValue(trialPlan())
  await returnToBilling()
  expect(api.upgradePlan).toHaveBeenCalledOnce()
})

it.each([true, false])(
  'billing recovery checks whether a trial started during a paid upgrade (%s)',
  async (started) => {
    const plan = { ...trialPlan(), planId: pro.id, planName: pro.name }
    api.listPlans.mockResolvedValue([pro, team])
    api.getOrganizationPlan.mockResolvedValue({ ...plan, trial: undefined })
    await visit(`${RoutePath.BILLING_PLAN}/team`)
    await eventually(() => expect(button('Confirm upgrade')?.disabled).toBe(false))
    await act(async () => clickButton('Confirm upgrade'))
    await eventually(() => expect(location.href).toBe(setupUrl))
    connectCard()
    if (started) api.getOrganizationPlan.mockResolvedValue(plan)
    await returnToBilling()
    expect(api.upgradePlan).toHaveBeenCalledTimes(started ? 1 : 2)
    expect(api.upgradePlan).toHaveBeenLastCalledWith('org-1', 'team')
  },
)

it('keeps an issuer challenge unconfirmed until the matching paid plan is active', async () => {
  connectCard()
  await changeTrial(authenticationUrl)
  const matched = { ...trialPlan(), planId: pro.id, planName: pro.name }
  api.getOrganizationPlan.mockResolvedValue(matched)
  await returnToBilling()
  expect(host.textContent).toContain('Payment unconfirmed')
  api.getOrganizationPlan.mockResolvedValue({ ...matched, trial: undefined })
  await returnToBilling()
  await eventually(() => expect(host.textContent).not.toContain('Payment unconfirmed'))
  api.getOrganizationPlan.mockResolvedValue(null)
  await returnToBilling()
  expect(host.textContent).not.toContain('Payment unconfirmed')
  expect(api.downgradePlan).toHaveBeenCalledOnce()
})

it('blocks the purchase if this tab cannot persist a warning', async () => {
  vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
    throw new Error('Unavailable')
  })
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(button('Subscribe')?.disabled).toBe(false))
  await act(async () => clickButton('Subscribe'))
  expect(api.upgradePlan).not.toHaveBeenCalled()
  expect(toast.error).toHaveBeenCalled()
})

it('keeps a lost purchase visible across reload and other targets until explicit history review', async () => {
  connectCard()
  api.listPlans.mockResolvedValue([pro, team])
  api.upgradePlan.mockReset().mockRejectedValue(new BoxliteError('Connection interrupted'))
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(button('Subscribe')?.disabled).toBe(false))
  await act(async () => clickButton('Subscribe'))
  await returnToBilling()
  expect(host.textContent).toContain('Payment unconfirmed')
  viewer.organizationId = 'org-2'
  await returnToBilling()
  expect(host.textContent).not.toContain('Payment unconfirmed')
  viewer.organizationId = 'org-1'
  await visit(`${RoutePath.BILLING_PLAN}/team`)
  await eventually(() => expect(host.textContent).toContain('Payment unconfirmed'))
  expect(button('Subscribe')?.disabled).not.toBe(false)
  await visit(`${RoutePath.BILLING}?tab=wallet`)
  await eventually(() => expect(button('I reviewed billing history')?.disabled).toBe(false))
  await act(async () => clickButton('I reviewed billing history'))
  await returnToBilling()
  expect(host.textContent).not.toContain('Payment unconfirmed')
  expect(api.upgradePlan).toHaveBeenCalledTimes(1)
})

it('persists uncertainty when the resumed write loses its response', async () => {
  await confirmPlan()
  connectCard()
  api.upgradePlan.mockRejectedValueOnce(new BoxliteError('Connection interrupted'))
  await returnToBilling()
  expect(host.textContent).toContain('Payment unconfirmed')
  await returnToBilling()
  expect(host.textContent).toContain('Payment unconfirmed')
  expect(api.upgradePlan).toHaveBeenCalledTimes(2)
})

it('billing recovery confirms an immediate payment and returns to Billing', async () => {
  connectCard()
  api.upgradePlan.mockReset().mockResolvedValue(undefined)
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(button('Subscribe')?.disabled).toBe(false))
  await act(async () => clickButton('Subscribe'))
  await eventually(() => expect(host.querySelector('h1')?.textContent).toBe('Billing'))
  expect(api.upgradePlan).toHaveBeenCalledExactlyOnceWith('org-1', 'pro')
  expect(toast.success).toHaveBeenCalledWith('Plan changed successfully')
})

it('billing recovery reports the effective date of a scheduled downgrade', async () => {
  api.listPlans.mockResolvedValue([team, pro])
  api.getOrganizationPlan.mockResolvedValue({ ...trialPlan(), cycleTo: new Date(2030, 5, 1), trial: undefined })
  api.downgradePlan.mockResolvedValue(undefined)
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(button('Confirm downgrade')?.disabled).toBe(false))
  await act(async () => clickButton('Confirm downgrade'))
  await eventually(() => expect(host.querySelector('h1')?.textContent).toBe('Billing'))
  expect(api.downgradePlan).toHaveBeenCalledExactlyOnceWith('org-1', 'pro')
  expect(toast.success).toHaveBeenCalledWith('Pro starts Jun 1, 2030')
})

it('billing recovery cancels confirmation when the owner leaves during the final plan check', async () => {
  const check = Promise.withResolvers<null>()
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(button('Subscribe')?.disabled).toBe(false))
  api.getOrganizationPlan.mockClear().mockReturnValueOnce(check.promise)
  await act(async () => clickButton('Subscribe'))
  expect(api.getOrganizationPlan).toHaveBeenCalledOnce()
  await act(async () => getByRole(host, 'button', { name: 'Back to Billing' }).click())
  await act(async () => check.resolve(null))
  await eventually(() => expect(client.isFetching()).toBe(0))
  expect(host.querySelector('h1')?.textContent).toBe('Billing')
  expect(api.upgradePlan).not.toHaveBeenCalled()
})

it('billing recovery ignores a late checkout redirect after Back to Billing', async () => {
  const checkout = Promise.withResolvers<string>()
  api.upgradePlan.mockReset().mockReturnValue(checkout.promise)
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(button('Subscribe')?.disabled).toBe(false))
  await act(async () => clickButton('Subscribe'))
  await eventually(() => expect(api.upgradePlan).toHaveBeenCalledOnce())
  await act(async () => getByRole(host, 'button', { name: 'Back to Billing' }).click())
  await act(async () => checkout.resolve(setupUrl))
  await eventually(() => expect(client.isMutating()).toBe(0))
  expect(location.origin).toBe('https://console.example.test')
  connectCard()
  await returnToBilling()
  expect(api.upgradePlan).toHaveBeenCalledOnce()
})

it('plan write recovery keeps a pending deferred downgrade locked across route remounts', async () => {
  const path = `${RoutePath.BILLING_PLAN}/pro`
  api.listPlans.mockResolvedValue([team, pro])
  api.getOrganizationPlan.mockResolvedValue({ ...trialPlan(), trial: undefined })
  api.downgradePlan.mockReturnValue(new Promise(() => {}))
  await visit(path)
  await eventually(() => expect(button('Confirm downgrade')?.disabled).toBe(false))
  await act(async () => clickButton('Confirm downgrade'))
  await eventually(() => expect(api.downgradePlan).toHaveBeenCalledOnce())
  await visit(path, client)
  await eventually(() => expect(button('Confirm downgrade')).toBeDefined())
  await act(async () => clickButton('Confirm downgrade'))
  expect(api.downgradePlan).toHaveBeenCalledOnce()
  expect(button('Confirm downgrade')?.disabled).toBe(true)
})

it('billing recovery waits for an invoice read started after the outstanding purchase settles', async () => {
  connectCard()
  const initial = Promise.withResolvers<{ items: never[] }>()
  const current = Promise.withResolvers<{ items: never[] }>()
  api.listInvoices.mockReturnValueOnce(initial.promise).mockReturnValue(current.promise)
  let reject!: (error: Error) => void
  api.upgradePlan.mockReset().mockReturnValue(new Promise((_, fail) => (reject = fail)))
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(button('Subscribe')?.disabled).toBe(false))
  await act(async () => clickButton('Subscribe'))
  await eventually(() => expect(api.upgradePlan).toHaveBeenCalledOnce())
  await act(async () => getByRole(host, 'button', { name: 'Back to Billing' }).click())
  await eventually(() => expect(host.textContent).toContain('Payment'))
  await act(async () => clickButton('Review billing history'))
  await eventually(() => expect(host.textContent).toContain('Add funds'))
  expect(api.listInvoices).toHaveBeenCalledOnce()
  expect(button('I reviewed billing history')?.disabled).not.toBe(false)
  await act(async () => reject(new BoxliteError('Connection interrupted')))
  await eventually(() => expect(button('I reviewed billing history')?.disabled).toBe(true))
  await act(async () => initial.resolve({ items: [] }))
  await eventually(() => expect(api.listInvoices.mock.calls.length).toBeGreaterThan(1))
  expect(button('I reviewed billing history')?.disabled).toBe(true)
  await act(async () => current.resolve({ items: [] }))
  await eventually(() => expect(button('I reviewed billing history')?.disabled).toBe(false))
})

it('billing recovery requires fresh history after a failed purchase even with cached invoices', async () => {
  connectCard()
  api.upgradePlan.mockReset().mockRejectedValue(new BoxliteError('Connection interrupted'))
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(button('Subscribe')?.disabled).toBe(false))
  await act(async () => clickButton('Subscribe'))
  await eventually(() => expect(host.textContent).toContain('Payment unconfirmed'))
  client.setQueryDefaults(queryKeys.billing.invoices('org-1'), { staleTime: Infinity })
  client.setQueryData(queryKeys.billing.invoices('org-1', 'all', 1, DEFAULT_PAGE_SIZE), { items: [] })
  api.listInvoices.mockRejectedValue(new Error('History unavailable'))
  await act(async () => clickButton('Review billing history'))
  await eventually(() => expect(host.textContent).toContain('Add funds'))
  expect(button('I reviewed billing history')?.disabled).toBe(true)
  expect(api.listInvoices).toHaveBeenCalled()
})

it.each([{ pendingPlanId: 'pro' }, { cancelAtPeriodEnd: true }])(
  'billing recovery renews consent when the scheduled action changes to %o',
  async (change) => {
    const plan = { ...trialPlan(), trial: undefined }
    api.getOrganizationPlan.mockResolvedValue(plan)
    api.listPlans.mockResolvedValue([pro, team])
    await visit(`${RoutePath.BILLING_PLAN}/pro`)
    await eventually(() => expect(button('Confirm downgrade')?.disabled).toBe(false))
    api.getOrganizationPlan.mockResolvedValue({ ...plan, ...change })
    await act(async () => clickButton('Confirm downgrade'))
    expect(api.downgradePlan).not.toHaveBeenCalled()
    expect(toast.info).toHaveBeenCalled()
  },
)

it('billing recovery rejects conflicting renewal terms on return from card setup', async () => {
  await changeTrial(setupUrl)
  connectCard()
  const plan = await api.getOrganizationPlan()
  api.getOrganizationPlan.mockResolvedValue({ ...plan, cancelAtPeriodEnd: true })
  await returnToBilling()
  expect(api.downgradePlan).toHaveBeenCalledOnce()
})

it('billing recovery uses the public name for the zero-price downgrade', async () => {
  api.getOrganizationPlan.mockResolvedValue({ ...trialPlan(), trial: undefined })
  api.listPlans.mockResolvedValue([team, { ...pro, id: 'payg', name: 'NoSubscription', priceMonthlyCents: 0 }])
  await visit(`${RoutePath.BILLING_PLAN}/payg`)
  await eventually(() => expect(button('Confirm downgrade')).toBeDefined())
  expect(host.textContent).toContain('Pay as you go')
  expect(host.textContent).not.toContain('NoSubscription')
})

it.each([
  [409, 'existing invoice'],
  [503, 'payment status'],
] as const)('gives recovery guidance after a %s instead of repeating the purchase', async (status, guidance) => {
  connectCard()
  api.upgradePlan.mockReset().mockRejectedValue(
    new BoxliteError('Unconfirmed', {
      cause: { isAxiosError: true, response: { status } },
    }),
  )
  await visit(`${RoutePath.BILLING_PLAN}/pro`)
  await eventually(() => expect(button('Subscribe')?.disabled).toBe(false))
  await act(async () => clickButton('Subscribe'))
  await eventually(() => expect(host.textContent?.toLowerCase()).toContain(guidance))
  expect(api.upgradePlan).toHaveBeenCalledOnce()
})
