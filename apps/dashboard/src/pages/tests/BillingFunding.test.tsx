// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { keepPreviousData, QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { fireEvent, getAllByRole, getByLabelText, getByRole } from '@testing-library/dom'
import { act, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter } from 'react-router-dom'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { CostOverTime } from '@/components/billing/CostOverTime'
import { PlansSection } from '@/components/billing/PlansSection'
import { ThisCycleCard } from '@/components/billing/ThisCycleCard'
import { UsageSection } from '@/components/billing/UsageSection'
import { UsageCostCard } from '@/components/billing/UsageCostCard'
import { WalletSection } from '@/components/billing/WalletSection'
import { WelcomeDialog } from '@/components/first-run/WelcomeDialog'
import { DateRangePicker } from '@/components/ui/date-range-picker'
import { queryKeys } from '@/hooks/queries/queryKeys'
import Billing from '../Billing'

const api = vi.hoisted(() => ({
  redeemCoupon: vi.fn(),
  getPlanTrialEligibility: vi.fn(),
  getOrganization: vi.fn(),
  getOrganizationPlan: vi.fn(),
  getOrganizationWallet: vi.fn(),
  getOrganizationBillingPortalUrl: vi.fn(),
  listInvoices: vi.fn(),
  listWalletTransactions: vi.fn(),
  listAllPaymentMethods: vi.fn(),
  setDefaultPaymentMethod: vi.fn(),
  getUsageFundingSeries: vi.fn(),
  getUsagePrices: vi.fn(),
  getOrganizationBoxUsage: vi.fn(),
  listPlans: vi.fn(),
}))
const viewer = vi.hoisted(() => ({ id: 'alpha', role: 'owner', status: 'ready' }))
vi.mock('@/hooks/useApi', () => {
  const pending = () => new Promise(() => {})
  const usageApi = { getOrganizationBoxUsage: api.getOrganizationBoxUsage, getOrganizationUsageConcurrency: pending }
  return { useApi: () => ({ billingApi: api, organizationsApi: api, usageApi }) }
})
vi.mock('@/hooks/use-mobile', () => ({ useIsMobile: () => true }))
vi.mock('@/hooks/useConfig', () => ({ useConfig: () => ({ billingApiUrl: '/billing' }) }))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: { id: viewer.id },
    authenticatedUserOrganizationMember: { role: viewer.role, userId: 'user' },
    organizationMembersStatus: viewer.status,
  }),
}))
vi.mock('@/hooks/useOrganizations', () => ({ useOrganizations: () => ({ organizations: [] }) }))
vi.mock('react-oidc-context', () => ({ useAuth: () => ({ user: { profile: { sub: 'user', email_verified: true } } }) }))
vi.mock('@/components/ui/chart', () => ({
  ChartContainer: () => null,
  ChartTooltip: () => null,
  ChartTooltipContent: () => null,
}))

describe('Billing funding', () => {
  let client: QueryClient
  let root: Root
  const buckets = [
    { from: new Date(), to: new Date(), creditFromSubscription: 428, creditFromGrant: 100, creditFromPurchase: 172 },
  ]
  const render = (page: ReactNode) =>
    act(async () =>
      root.render(
        <QueryClientProvider client={client}>
          <MemoryRouter>{page}</MemoryRouter>
        </QueryClientProvider>,
      ),
    )
  const control = (element: HTMLElement | null | undefined) => {
    if (!element) throw new Error('Missing billing control')
    return element
  }
  const button = (label: string) =>
    [...document.querySelectorAll('button')].find((node) => node.textContent?.startsWith(label))
  const waitForText = async (text: string) =>
    vi.waitFor(async () => {
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 0))
      })
      expect(document.body.textContent).toContain(text)
    })

  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    client = new QueryClient({ defaultOptions: { queries: { retry: false, placeholderData: keepPreviousData } } })
    root = createRoot(document.body.appendChild(document.createElement('div')))
    viewer.id = 'alpha'
    viewer.role = 'owner'
    viewer.status = 'ready'
    vi.resetAllMocks()
    api.getOrganizationWallet.mockResolvedValue({ ongoingBalanceCents: 1000, balanceCents: 1000, creditDetails: [] })
    api.getOrganizationBillingPortalUrl.mockResolvedValue(null)
    api.listInvoices.mockResolvedValue({ items: [] })
    api.listWalletTransactions.mockResolvedValue({ items: [] })
    api.listAllPaymentMethods.mockResolvedValue([])
    api.getOrganizationPlan.mockResolvedValue(null)
    api.listPlans.mockResolvedValue([])
    api.getUsagePrices.mockResolvedValue({ prices: [] })
    api.getOrganizationBoxUsage.mockReturnValue(new Promise(() => {}))
    api.getUsageFundingSeries.mockResolvedValue(buckets)
  })
  afterEach(() => {
    act(() => root.unmount())
    client.clear()
    document.body.innerHTML = ''
  })

  it('withholds the funding mode while the subscription is unresolved', async () => {
    client.setQueryData(queryKeys.organization.wallet('alpha'), { ongoingBalanceCents: 0, balanceCents: 0 })
    api.getOrganizationWallet.mockReturnValue(new Promise(() => {}))
    api.getOrganizationPlan.mockReturnValue(new Promise(() => {}))
    await render(<Billing />)
    expect(document.body.textContent).not.toContain('Wallet empty')
    expect(document.body.textContent).not.toContain('Pay as you go')
    expect(document.body.textContent).toContain('Loading billing')
    expect(api.getUsageFundingSeries).not.toHaveBeenCalled()
  })

  it.each(['loading', 'error', 'member'])('hides cached owner warnings and actions for %s', async (state) => {
    client.setQueryData(queryKeys.organization.wallet('alpha'), { ongoingBalanceCents: -12345, balanceCents: -12345 })
    if (state === 'member') viewer.role = 'member'
    else viewer.status = state
    await render(<Billing />)
    expect(document.body.textContent).not.toContain('$123.45')
    expect(button('Top up')).toBeUndefined()
    if (state === 'error') expect(button('Retry')).toBeDefined()
    if (state === 'loading') expect(document.body.textContent).toContain('Loading billing')
  })

  it('opens Wallet from Overview without displaying or requesting credit costs', async () => {
    await render(<Billing />)
    await waitForText('Pay as you go')
    expect(document.body.textContent).not.toContain('Credit cost')
    expect(api.getUsageFundingSeries).not.toHaveBeenCalled()
    await act(async () => control(button('View wallet')).click())
    await waitForText('Add funds')
  })

  it('keeps public plan comparison available to members without wallet or funding reads', async () => {
    viewer.role = 'member'
    await render(<Billing />)
    expect(button('View plans')).toBeDefined()
    expect(api.getOrganizationWallet).not.toHaveBeenCalled()
    expect(api.getUsageFundingSeries).not.toHaveBeenCalled()
  })

  it('does not highlight a cached subscription in a member’s public comparison', async () => {
    viewer.role = 'member'
    api.listPlans.mockResolvedValue([{ id: 'starter', name: 'Starter', selfServe: true, priceMonthlyCents: 1000 }])
    client.setQueryData(queryKeys.organization.plan('alpha'), { planId: 'starter', status: 'active' })
    await render(<PlansSection />)
    await waitForText('Starter')
    expect(document.querySelector('colgroup col:nth-child(2)')?.className).toBe('')
  })

  it('distinguishes uncapped resources from missing organization limits', async () => {
    viewer.role = 'member'
    api.listPlans.mockResolvedValue([{ id: 'free', name: 'Free', selfServe: true, priceMonthlyCents: 0 }])
    api.getOrganization.mockResolvedValue({ data: { maxCpuPerBox: 0, maxMemoryPerBox: -1 } })
    await render(<PlansSection />)
    await waitForText('No CPU cap · No memory cap · disk unknown')
    expect(document.body.textContent).toContain('1C · 2G · 10G')
  })

  it('keeps effective Box limits scoped to the organization through refresh failure and switching', async () => {
    viewer.role = 'member'
    api.listPlans.mockResolvedValue([{ id: 'free', name: 'Free', selfServe: true, priceMonthlyCents: 0 }])
    api.getOrganization.mockResolvedValueOnce({ data: { maxCpuPerBox: 32, maxMemoryPerBox: 64, maxDiskPerBox: 120 } })
    api.getOrganization.mockRejectedValue(new Error('offline'))
    await render(<PlansSection />)
    await waitForText('32 vCPU · 64 GiB memory · 120 GiB disk')
    expect(document.body.textContent).toContain('1C · 2G · 10G')
    await act(async () => {
      await client.invalidateQueries({ queryKey: queryKeys.organization.detail('alpha') })
    })
    await waitForText('Last known')
    expect(document.body.textContent).toContain('32 vCPU')
    viewer.id = 'beta'
    await render(<PlansSection />)
    await waitForText('Organization limits unavailable')
    expect(document.body.textContent).not.toContain('32 vCPU')
    expect(api.getOrganizationPlan).not.toHaveBeenCalled()
  })

  it('shows Credit cost between Subscription and Usage & Cost while the plan loads', async () => {
    api.getOrganizationPlan.mockReturnValue(new Promise(() => {}))
    await render(<UsageSection isOwner />)
    const headings = getAllByRole(document.body, 'heading', { level: 2 })
    expect(headings.slice(0, 3).map((heading) => heading.textContent)).toEqual([
      'Subscription',
      'Credit cost',
      'Usage & Cost',
    ])
  })

  it('distinguishes unlimited credit from an exhausted allowance on Usage', async () => {
    const plan = {
      planId: 'custom',
      planName: 'Custom',
      status: 'active',
      cycleFrom: new Date('2026-08-01'),
      cycleTo: new Date('2026-09-01'),
      includedQuotaCents: null,
      quotaRemainingCents: null,
      quotaConsumedCents: 1000,
    }
    api.getOrganizationPlan.mockResolvedValue(plan)
    await render(<ThisCycleCard />)
    await waitForText('Credit Remaining')
    expect(getByRole(document.body, 'heading', { name: 'Subscription' })).toBeDefined()
    expect(document.body.textContent).toContain('Unlimited')
    expect(document.body.textContent).not.toContain('$0.00')
    expect(document.body.textContent).not.toContain('Credit used')
    await act(async () => {
      client.setQueryData(queryKeys.organization.plan(viewer.id), {
        ...plan,
        includedQuotaCents: 1000,
        quotaRemainingCents: 0,
      })
    })
    await waitForText('$0.00')
    expect(document.body.textContent).toContain('Credit used')
  })

  it('keeps a pending redemption exclusive across Wallet and Welcome for the same organization', async () => {
    const pending = Promise.withResolvers<string>()
    api.redeemCoupon.mockReturnValue(pending.promise)
    api.getPlanTrialEligibility.mockResolvedValue([])
    api.getOrganizationWallet.mockResolvedValue({
      creditCardConnected: false,
      ongoingBalanceCents: 0,
      balanceCents: 0,
      creditDetails: [],
    })
    const openCoupon = async () => {
      await render(<WalletSection />)
      await waitForText('Have a coupon code?')
      act(() => control(button('Have a coupon code?')).click())
      act(() => {
        fireEvent.change(getByLabelText(document.body, 'Coupon code'), { target: { value: 'TEAM20' } })
      })
      return getByRole<HTMLButtonElement>(document.body, 'button', { name: 'Redeem' })
    }
    const submit = await openCoupon()
    await act(async () => submit.click())
    expect(api.redeemCoupon).toHaveBeenCalledExactlyOnceWith('alpha', 'TEAM20')

    await render(<WelcomeDialog />)
    await waitForText('Add payment method')
    expect.soft(button('Add payment method')?.disabled).toBe(true)
    expect.soft(button('Redeem code')?.disabled).toBe(true)
    const retry = await openCoupon()
    await act(async () => retry.click())
    expect(api.redeemCoupon).toHaveBeenCalledTimes(1)

    await render(null)
    viewer.id = 'beta'
    expect((await openCoupon()).disabled).toBe(false)
    await act(async () => pending.resolve('Redeemed'))
    viewer.id = 'alpha'
    await render(null)
    expect((await openCoupon()).disabled).toBe(false)
  })

  it('names the funding fields and announces changes in selected amount', async () => {
    await render(<WalletSection />)
    await waitForText('Add funds')
    act(() => control(document.querySelector<HTMLButtonElement>('[aria-controls="auto-reload-settings"]')).click())
    act(() => control(button('Have a coupon code?')).click())
    const labels = [...document.querySelectorAll('input')].map((input) => input.labels?.[0]?.textContent)
    expect(labels).toEqual(['Custom amount', 'When balance falls below', 'Reload to', 'Coupon code'])
    expect(button('$100')?.getAttribute('aria-pressed')).toBe('true')
    act(() => control(button('$25')).click())
    expect(button('$25')?.getAttribute('aria-pressed')).toBe('true')
    expect(button('$100')?.getAttribute('aria-pressed')).toBe('false')
  })

  it('keeps a selected preset usable when tabbing through the custom amount', async () => {
    await render(<WalletSection />)
    await waitForText('Add funds')
    act(() => control(button('$25')).click())
    await act(async () => {
      control(document.getElementById('customTopUpAmount')).focus()
      await new Promise((resolve) => setTimeout(resolve, 0))
    })
    expect(button('Top up')?.disabled).toBe(false)
    expect(button('$25')?.getAttribute('aria-pressed')).toBe('true')
  })

  it('keeps subscription dates and actions with the plan as renewal changes', async () => {
    const plan = {
      planId: 'pro',
      planName: 'Pro',
      status: 'active',
      cycleTo: new Date(2027, 0, 12),
      quotaRemainingCents: 0,
    }
    api.getOrganizationPlan.mockResolvedValue(plan)
    await render(<Billing />)
    await waitForText('Renews Jan 12, 2027')
    const actions = () => control(button('View plans')?.parentElement)
    expect(actions().contains(control(button('Cancel subscription')))).toBe(true)
    await act(async () => {
      client.setQueryData(queryKeys.organization.plan(viewer.id), { ...plan, cancelAtPeriodEnd: true })
    })
    await waitForText('Your subscription ends Jan 12, 2027')
    expect(actions().contains(control(button('Keep Pro')))).toBe(true)
    expect(button('Cancel subscription')).toBeUndefined()
    expect(document.body.textContent).not.toContain('Renews')
    await act(async () => control(button('View plans')).click())
    await waitForText('No plans are available right now.')
  })

  it('shows compact grant details on mobile without requiring a subscription', async () => {
    api.getOrganizationWallet.mockResolvedValue({
      ongoingBalanceCents: 5900,
      balanceCents: 6000,
      creditDetails: [
        {
          type: 'granted',
          includeCreditCents: 10000,
          remainingCreditCents: 6000,
          consumedCreditCents: 4000,
          grantedAt: new Date(2026, 11, 1).getTime() / 1000,
          expiresAt: new Date(2026, 11, 31).getTime() / 1000,
        },
      ],
    })
    await render(<Billing />)
    await waitForText('Granted Credits$60.00')
    const table = getByRole<HTMLTableElement>(document.body, 'table', { name: 'Credit detail' })
    expect(table.rows[0].cells[1].textContent).toBe('Credits')
    expect([...table.rows[1].cells].map((cell) => cell.textContent)).toEqual([
      '1',
      '$100.00',
      'Granted',
      '40%',
      '2026-12-01',
      '2026-12-31',
    ])
    expect(document.body.textContent).not.toContain('Wallet empty')
    expect(document.body.textContent).toContain('Credits used$40.00 / $100.00')
  })

  it('keeps used and remaining promotional credits distinct in Wallet', async () => {
    api.getOrganizationWallet.mockResolvedValue({
      ongoingBalanceCents: 0,
      balanceCents: 0,
      creditGrantedCents: 10000,
      creditRemainingCents: 6000,
    })
    await render(<Billing />)
    await waitForText('View wallet')
    expect(document.body.textContent).not.toContain('Wallet empty')
    await act(async () =>
      control(document.querySelector<HTMLButtonElement>('[data-console-action="view_billing_wallet"]')).focus(),
    )
    await waitForText('Add funds')
    expect(document.body.textContent).toContain('Credits used$40.00 / $100.00')
    expect(document.body.textContent).toContain('$60.00 remaining')
  })

  it('billing recovery blocks a conflicting card action until the new default is visible', async () => {
    const card = { id: 'visa', isDefault: false, details: { brand: 'visa', last4: '4242' } }
    api.listAllPaymentMethods.mockResolvedValueOnce([card]).mockReturnValue(new Promise(() => {}))
    api.setDefaultPaymentMethod.mockResolvedValue(undefined)
    await render(<WalletSection />)
    await waitForText('4242')
    const actions = () => getByRole<HTMLButtonElement>(document.body, 'button', { name: /Actions for VISA/ })
    await act(async () => {
      actions().dispatchEvent(new MouseEvent('pointerdown', { bubbles: true, button: 0 }))
    })
    await act(async () => getByRole(document.body, 'menuitem', { name: 'Set as default' }).click())
    await vi.waitFor(() => expect(api.listAllPaymentMethods).toHaveBeenCalledTimes(2))
    expect(actions().disabled).toBe(true)
  })

  it.each(['getOrganizationBillingPortalUrl', 'listAllPaymentMethods'] as const)(
    'billing recovery offers scoped retry after %s fails',
    async (method) => {
      api[method].mockRejectedValueOnce(new Error('Unavailable'))
      await render(<WalletSection />)
      await waitForText('Add funds')
      expect(button('Retry')).toBeDefined()
      await act(async () => control(button('Retry')).click())
      await vi.waitFor(() => expect(api[method]).toHaveBeenCalledTimes(2))
      expect(api.getOrganizationWallet).toHaveBeenCalledOnce()
    },
  )

  it('billing recovery withholds the last invoice page during the next read', async () => {
    const invoice = { id: 'old', number: 'old', chargedAt: '2026-09-04T00:00:00Z', totalAmountCents: 100 }
    api.listInvoices.mockResolvedValueOnce({ items: [invoice], totalPages: 2 }).mockReturnValue(new Promise(() => {}))
    await render(<WalletSection />)
    await waitForText('2026-09-04')
    await act(async () => control(button('Next →')).click())
    expect(api.listInvoices).toHaveBeenCalledTimes(2)
    expect(document.body.textContent).not.toContain('2026-09-04')
  })

  it('billing recovery blocks a reversed time range until corrected', async () => {
    const onChange = vi.fn()
    const from = new Date(2026, 1, 1, 22)
    await render(<DateRangePicker value={{ from, to: new Date(2026, 1, 1, 9) }} onChange={onChange} timeSelection />)
    await act(async () => getByRole(document.body, 'button').click())
    const apply = () => getByRole<HTMLButtonElement>(document.body, 'button', { name: 'Apply time range' })
    await act(async () => apply().click())
    expect(onChange).not.toHaveBeenCalled()
    expect(apply().disabled).toBe(true)
    await act(async () => {
      fireEvent.change(getByLabelText(document.body, 'To'), { target: { value: '23:30' } })
    })
    await act(async () => apply().click())
    expect(onChange).toHaveBeenCalledWith({ from, to: new Date(2026, 1, 1, 23, 30) })
  })

  it('billing recovery withholds prior usage totals during a period change', async () => {
    const total = { boxCount: 123, cpuHours: 100, memoryGibHours: 50, diskGibHours: 0 }
    api.getOrganizationBoxUsage.mockResolvedValueOnce({ data: { total, items: [] } })
    await render(<UsageCostCard />)
    await waitForText('123')
    await act(async () => control(button('Last 30 days')).click())
    await act(async () => control(button('Last 7 days')).click())
    expect(api.getOrganizationBoxUsage).toHaveBeenCalledTimes(2)
    expect(document.body.textContent).not.toContain('123')
  })

  it('retries a wallet read without starting checkout', async () => {
    api.getOrganizationWallet.mockRejectedValueOnce(new Error('Unavailable'))
    await render(<WalletSection />)
    await vi.waitFor(() => expect(client.isFetching()).toBe(0))
    await render(<WalletSection />)
    expect(document.querySelector('[role="alert"]')?.textContent ?? '').toContain('Could not load wallet')
    await act(async () => control(button('Retry')).click())
    await waitForText('Add funds')
    expect(api.getOrganizationWallet).toHaveBeenCalledTimes(2)
    expect(client.isMutating()).toBe(0)
  })

  it.each(['member', 'placeholder'])('withholds wallet details and funding actions for %s data', async (state) => {
    api.getOrganizationWallet.mockResolvedValueOnce({ ongoingBalanceCents: 12345, balanceCents: 12345 })
    await render(<WalletSection />)
    await waitForText('$123.45')
    if (state === 'member') viewer.role = 'member'
    else viewer.id = 'beta'
    api.getOrganizationWallet.mockReturnValue(new Promise(() => {}))
    await render(<WalletSection />)
    expect(document.body.textContent).not.toContain('$123.45')
    expect(document.body.textContent).toContain(state === 'member' ? 'organization owner' : 'Loading wallet')
    expect(button('Top up')).toBeUndefined()
  })

  it.each(['day', 'hour'])('isolates %s totals during a switch and late resolution', async (period) => {
    await render(<CostOverTime />)
    await waitForText('$7.00')
    expect(document.body.textContent).toContain('Last 30 days')
    expect(api.getUsageFundingSeries).toHaveBeenCalledExactlyOnceWith(
      'alpha',
      'day',
      expect.any(Date),
      expect.any(Date),
    )
    if (period === 'hour') {
      await act(async () => control(button('List')).click())
      await waitForText('$1.720')
    }
    let finish!: (value: typeof buckets) => void
    const refreshing = new Promise<typeof buckets>((resolve) => {
      finish = resolve
    })
    api.getUsageFundingSeries.mockImplementation((org) => (org === 'alpha' ? refreshing : new Promise(() => {})))
    const pending = client.invalidateQueries()
    viewer.id = 'beta'
    await render(<CostOverTime />)
    expect(document.body.textContent).not.toContain('$7.00')
    await act(async () => {
      finish([{ ...buckets[0], creditFromPurchase: 272 }])
      await pending
    })
    expect(document.body.textContent).not.toContain('$8.00')
    expect(document.body.textContent).toContain('Loading cost history')
  })
})
