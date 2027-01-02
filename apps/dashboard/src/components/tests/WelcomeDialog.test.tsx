// @vitest-environment jsdom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { screen, within } from '@testing-library/dom'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { WelcomeDialog } from '../first-run/WelcomeDialog'

const state = vi.hoisted(() => ({
  role: 'owner' as string,
  verified: true,
  orgId: 'org',
  orgName: 'Default org',
  redeemCoupon: vi.fn(),
  save: vi.fn(),
  saved: vi.fn(),
  connectCard: vi.fn(),
  navigate: vi.fn(),
  billingApiUrl: undefined as string | undefined,
  wallet: undefined as { creditCardConnected: boolean; ongoingBalanceCents?: number } | undefined,
  walletStatus: 'success' as 'success' | 'error' | 'pending' | 'placeholder' | 'refreshing',
  refetch: vi.fn(),
  offers: [] as { name: string; eligible: boolean; durationSeconds: number }[],
  upgrade: vi.fn(),
  remember: vi.fn(),
  forget: vi.fn(),
  toast: vi.fn(),
  location: { href: 'https://console.example.test/dashboard/quickstart' },
}))
const starter = { id: 'starter', name: 'Starter', priceMonthlyCents: 2_000, selfServe: true }
const team = { id: 'team', name: 'Team', priceMonthlyCents: 9_900, selfServe: true }
vi.mock('@/hooks/useApi', () => ({
  useApi: () => ({
    saveOrganizationOnboarding: state.save,
    getOrganizationOnboarding: state.saved,
    billingApi: { redeemCoupon: state.redeemCoupon },
  }),
}))
vi.mock('react-oidc-context', () => ({
  useAuth: () => ({ user: { profile: { sub: 'user', email_verified: state.verified } } }),
}))
vi.mock('react-router-dom', () => ({ useNavigate: () => state.navigate }))
vi.mock('@/hooks/useConfig', () => ({ useConfig: () => ({ billingApiUrl: state.billingApiUrl }) }))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: state.orgId ? { id: state.orgId, name: state.orgName } : undefined,
    organizationMembersStatus: 'ready',
    authenticatedUserOrganizationMember: { userId: 'user', role: state.role },
  }),
}))
vi.mock('@/hooks/useConnectCard', () => ({ useConnectCard: () => ({ connectCard: state.connectCard }) }))
vi.mock('@/hooks/queries/billingQueries', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/hooks/queries/billingQueries')>()),
  useOwnerWalletQuery: () => ({
    data: state.wallet,
    refetch: state.refetch,
    isSuccess: ['success', 'placeholder', 'refreshing'].includes(state.walletStatus),
    isFetching: state.walletStatus === 'refreshing',
    isPlaceholderData: state.walletStatus === 'placeholder',
    isError: state.walletStatus === 'error',
    isLoading: state.walletStatus === 'pending',
  }),
  useOwnerTrialEligibilityQuery: () => ({ data: state.offers, isSuccess: true, isFetching: false }),
}))
vi.mock('@/hooks/mutations/useUpgradePlanMutation', () => ({
  useUpgradePlanMutation: () => ({ mutateAsync: state.upgrade }),
}))
vi.mock('@/lib/pending-plan-upgrade', () => ({
  rememberPlanUpgrade: state.remember,
  clearPendingPlanUpgrade: state.forget,
}))
vi.mock('sonner', () => ({ toast: { success: state.toast, info: state.toast, error: state.toast } }))
vi.mock('@/hooks/queries/usePlansQuery', () => ({ usePlansQuery: () => ({ data: [team, starter] }) }))

let root: Root
let host: HTMLDivElement
let client: QueryClient
beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  localStorage.clear()
  sessionStorage.clear()
  state.refetch.mockReset().mockImplementation(async () => ({ data: state.wallet }))
  Object.assign(state, { role: 'owner', billingApiUrl: undefined, wallet: undefined, offers: [] })
  state.verified = true
  state.orgId = 'org'
  state.orgName = 'Default org'
  state.walletStatus = 'success'
  state.redeemCoupon.mockReset().mockResolvedValue('Coupon redeemed')
  state.save.mockReset().mockResolvedValue(undefined)
  state.saved.mockReset().mockResolvedValue(null)
  state.connectCard.mockReset()
  state.navigate.mockReset()
  state.upgrade.mockReset().mockResolvedValue('https://checkout.stripe.com/c/pay/cs_test_setup')
  state.remember.mockReset().mockReturnValue(true)
  state.forget.mockReset().mockReturnValue(true)
  state.toast.mockReset()
  state.location.href = 'https://console.example.test/dashboard/quickstart'
  vi.stubGlobal(
    'window',
    new Proxy(window, {
      get: (target, key) => (key === 'location' ? state.location : Reflect.get(target, key, target)),
    }),
  )
  host = document.createElement('div')
  document.body.append(host)
  root = createRoot(host)
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
})
afterEach(async () => {
  vi.unstubAllGlobals()
  await act(async () => root.unmount())
  client.clear()
  document.body.innerHTML = ''
})
async function mount() {
  await act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        <WelcomeDialog />
      </QueryClientProvider>,
    ),
  )
}
async function remount() {
  await act(async () => root.unmount())
  root = createRoot(host)
  await mount()
}
function billingWithoutCard(ongoingBalanceCents = 0) {
  state.billingApiUrl = 'https://billing.example'
  state.wallet = { creditCardConnected: false, ongoingBalanceCents }
}
const dialog = () => document.querySelector('[role="dialog"]')
/** Dismisses the dialog the way Radix does for a click outside the card. */
async function clickOutside() {
  // Radix starts listening for outside clicks one tick after the dialog opens.
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0))
  })
  await act(async () => {
    document.body.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true }))
    document.body.dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0))
  })
}
async function click(label: string) {
  const target = Array.from(document.querySelectorAll<HTMLElement>('button')).find(
    (element) => element.getAttribute('aria-label') === label || element.textContent?.trim() === label,
  )
  expect(target, `control "${label}"`).toBeDefined()
  await act(async () => target!.click())
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0))
  })
}

it('welcomes an owner once, and a click outside closes it without saving a use case', async () => {
  await mount()
  expect(dialog()?.textContent).toContain('Welcome to BoxLite')
  expect(dialog()!.querySelector('[data-slot="dialog-close"]')).toBeNull()
  expect(dialog()!.textContent).not.toContain('Not now')
  await clickOutside()
  expect(dialog()).toBeNull()
  expect(state.save).not.toHaveBeenCalled()
  expect(JSON.parse(localStorage.getItem('boxlite:welcome:user:org')!).completedAt).toBeGreaterThan(0)
  await remount()
  expect(dialog()).toBeNull()
})

it.each([
  ['Coding agent', 'coding-agent'],
  ['Just exploring', 'exploring'],
])('saves the chosen use case %s through the onboarding API when the owner gets started', async (label, useCase) => {
  await mount()
  await click(label)
  expect(screen.getByRole('radio', { name: label, checked: true })).toBeTruthy()
  await click('Get started')
  expect(state.save).toHaveBeenCalledExactlyOnceWith('org', { useCase, note: '' })
  expect(dialog()).toBeNull()
})

it('keeps a picked use case when the owner clicks outside instead of getting started', async () => {
  await mount()
  await click('Run tests or CI')
  await clickOutside()
  expect(dialog()).toBeNull()
  expect(state.save).toHaveBeenCalledExactlyOnceWith('org', { useCase: 'code-execution', note: '' })
})

it('gets started without a use case and saves nothing', async () => {
  await mount()
  await click('Get started')
  expect(state.save).not.toHaveBeenCalled()
  expect(dialog()).toBeNull()
})

it('links the Terms of Service and Privacy Policy on the first visit', async () => {
  await mount()
  const hrefs = Array.from(dialog()!.querySelectorAll('a')).map((link) => link.getAttribute('href'))
  expect(hrefs).toEqual(expect.arrayContaining(['https://boxlite.ai/legal/terms', 'https://boxlite.ai/legal/privacy']))
})

it('keeps the dialog open with an error when saving the use case fails', async () => {
  state.save.mockRejectedValue(new Error('offline'))
  await mount()
  await click('Coding agent')
  await click('Get started')
  expect(dialog()?.querySelector('[role="alert"]')?.textContent).toContain('Could not save your answer')
  expect(localStorage.getItem('boxlite:welcome:user:org')).toBeNull()
})

it('keeps the note an earlier Welcome saved when the owner picks a use case', async () => {
  state.saved.mockResolvedValue({ useCase: 'browser-agent', note: 'Internal eval harness' })
  await mount()
  await click('Coding agent')
  await click('Get started')
  expect(state.save).toHaveBeenCalledExactlyOnceWith('org', { useCase: 'coding-agent', note: 'Internal eval harness' })
})

it('brings the welcome back when a use case saved on an outside click fails', async () => {
  state.save.mockRejectedValue(new Error('offline'))
  await mount()
  await click('Coding agent')
  await clickOutside()
  expect(dialog()).toBeNull()
  expect(localStorage.getItem('boxlite:welcome:user:org')).toBeNull()
  await remount()
  expect(dialog()?.textContent).toContain('Welcome to BoxLite')
})

it('stays hidden for members who are not owners, even without a card', async () => {
  state.role = 'member'
  billingWithoutCard()
  await mount()
  expect(dialog()).toBeNull()
})

it('moves between optional use cases by arrow key and lets the owner clear the choice', async () => {
  const user = userEvent.setup()
  await mount()
  const group = screen.getByRole('radiogroup', { name: 'Use case' })
  const [first, second] = within(group).getAllByRole('radio')
  await act(async () => {
    first.focus()
    await user.keyboard('{ArrowDown}')
  })
  expect(document.activeElement).toBe(second)
  expect(second.getAttribute('aria-checked')).toBe('true')
  await click('Clear answer')
  expect(within(group).queryByRole('radio', { checked: true })).toBeNull()
  await click('Get started')
  expect(state.save).not.toHaveBeenCalled()
})

it('keeps the chosen plan and renewal terms attached to the trial action', async () => {
  billingWithoutCard()
  state.offers = [starter, team].map(({ name }) => ({ name, eligible: true, durationSeconds: 259_200 }))
  await mount()
  await click('Team')
  const action = screen.getByRole('button', { name: 'Start free trial' })
  const terms = document.getElementById(action.getAttribute('aria-describedby') ?? '')
  expect(terms?.textContent).toContain('Team')
  expect(terms?.textContent).toContain('$99.00/mo. Renews monthly')
  expect(terms?.closest('[data-slot="dialog-footer"]')).toBe(action.closest('[data-slot="dialog-footer"]'))
})

it('chooses a trial plan with arrows and moves out of the group with Tab', async () => {
  const user = userEvent.setup()
  billingWithoutCard()
  state.offers = [starter, team].map(({ name }) => ({ name, eligible: true, durationSeconds: 259_200 }))
  await mount()
  const group = screen.getByRole('radiogroup', { name: 'Trial plan' })
  await act(async () => {
    within(group).getByRole('radio', { checked: true }).focus()
    await user.keyboard('{ArrowDown}')
  })
  expect(within(group).getByRole('radio', { checked: true }).textContent).toBe('Team')
  await act(async () => user.tab())
  expect(group.contains(document.activeElement)).toBe(false)
})

it('offers every eligible trial plan and goes straight to Stripe without a second prompt', async () => {
  billingWithoutCard()
  state.offers = [
    { name: 'Team', eligible: true, durationSeconds: 259_200 },
    { name: 'Starter', eligible: true, durationSeconds: 259_200 },
  ]
  await mount()
  expect(dialog()!.textContent).toContain('Add a payment method to try Starter or Team free for 3 days.')
  expect(dialog()!.textContent).toContain('$0.50 hold')
  const plans = () =>
    Array.from(dialog()!.querySelectorAll('[aria-label="Trial plan"] [role="radio"]')).map((plan) => [
      plan.textContent,
      plan.getAttribute('aria-checked'),
    ])
  expect(plans()).toEqual([
    ['Starter', 'true'],
    ['Team', 'false'],
  ])
  expect(dialog()!.textContent).toContain(
    'Free for 3 days, then $20.00/mo. Renews monthly until you cancel in Billing.',
  )
  await click('Team')
  expect(dialog()!.textContent).toContain('Free for 3 days, then $99.00/mo.')
  await click('Start free trial')
  expect(state.upgrade).toHaveBeenCalledExactlyOnceWith({ organizationId: 'org', planId: 'team' })
  expect(state.remember).toHaveBeenCalledExactlyOnceWith({ userId: 'user', organizationId: 'org', planId: 'team' })
  expect(state.location.href).toBe('https://checkout.stripe.com/c/pay/cs_test_setup')
  expect(state.connectCard).not.toHaveBeenCalled()
  expect(state.navigate).not.toHaveBeenCalled()

  // Stripe can still be loading when the dashboard renders again with a cardless wallet.
  await mount()
  expect(dialog()).toBeNull()
  await remount()
  expect(dialog()?.querySelector('h2')?.textContent).toBe('Try Starter or Team free for 3 days')
  expect(state.upgrade).toHaveBeenCalledTimes(1)
})

it('names the single eligible plan in the title on later visits', async () => {
  billingWithoutCard()
  state.offers = [{ name: 'Starter', eligible: true, durationSeconds: 259_200 }]
  localStorage.setItem('boxlite:welcome:user:org', JSON.stringify({ completedAt: 1 }))
  await mount()
  expect(dialog()!.querySelector('h2')?.textContent).toBe('Try Starter free for 3 days')
  state.upgrade.mockResolvedValue(undefined) // A card already on file applies the plan at once.
  await click('Start free trial')
  expect(state.upgrade).toHaveBeenCalledExactlyOnceWith({ organizationId: 'org', planId: 'starter' })
  expect(state.toast).toHaveBeenCalledWith('Trial started')
  expect(state.navigate).toHaveBeenCalledExactlyOnceWith('/dashboard/billing')
  expect(dialog()).toBeNull()
  // An earlier plan choice left for Billing must not resume after this trial.
  expect(state.forget).toHaveBeenCalledExactlyOnceWith()
  expect(state.forget.mock.invocationCallOrder[0]).toBeLessThan(state.upgrade.mock.invocationCallOrder[0])
})

it('asks an unfunded owner for a card on each load without repeating the welcome', async () => {
  billingWithoutCard()
  localStorage.setItem('boxlite:welcome:user:org', JSON.stringify({ completedAt: 1 }))
  await mount()
  expect(dialog()!.textContent).toContain('Add a payment method')
  expect(dialog()!.textContent).not.toContain('What are you building?')
  await clickOutside()
  expect(dialog()).toBeNull()
  await remount() // A refresh mounts Console again.
  expect(dialog()).not.toBeNull()
  state.wallet = { creditCardConnected: true }
  await remount()
  expect(dialog()).toBeNull()
})

it('keeps the first question without a trial offer when funded, then stays closed on reload', async () => {
  billingWithoutCard(1)
  state.offers = [{ name: 'Starter', eligible: true, durationSeconds: 259_200 }]
  await mount()
  expect(screen.getByRole('radiogroup', { name: 'Use case' })).toBeTruthy()
  expect(dialog()?.textContent).not.toMatch(/trial|payment method/i)
  await click('Get started')
  await remount()
  expect(dialog()).toBeNull()
})

it.each(['pending', 'error', 'placeholder', 'refreshing', 'missing'] as const)(
  'withholds the card offer when the wallet state is %s',
  async (status) => {
    billingWithoutCard()
    if (status === 'missing') state.wallet = { creditCardConnected: false }
    else state.walletStatus = status
    await mount()
    expect(dialog()?.textContent).toContain('What are you building?')
    expect(dialog()?.textContent).not.toContain('Add a payment method')
    await click('Get started')
    await remount()
    expect(dialog()).toBeNull()
  },
)

it('lets an unverified owner skip the card prompt without exposing redemption', async () => {
  billingWithoutCard(-1)
  state.verified = false
  await mount()
  expect(screen.queryByRole('button', { name: 'Redeem code' })).toBeNull()
  await click('Skip')
  expect(dialog()).toBeNull()
  expect(state.connectCard).not.toHaveBeenCalled()
  await remount()
  expect(screen.getByRole('button', { name: 'Add payment method' })).toBeTruthy()
})

it('waits for an organization before offering a card or coupon', async () => {
  billingWithoutCard()
  state.orgId = ''
  await mount()
  expect(dialog()).toBeNull()
  state.orgId = 'org'
  await remount()
  expect(screen.getByRole('button', { name: 'Redeem code' })).toBeTruthy()
})

it('returns from coupon entry to the selected use case without submitting', async () => {
  billingWithoutCard()
  state.orgName = ''
  await mount()
  await click('Coding agent')
  await click('Redeem code')
  expect(dialog()?.textContent).toContain('Apply wallet credit to this organization')
  await click('Back')
  expect(screen.getByRole('radio', { name: 'Coding agent', checked: true })).toBeTruthy()
  expect(state.redeemCoupon).not.toHaveBeenCalled()
  expect(state.save).not.toHaveBeenCalled()
  expect(state.connectCard).not.toHaveBeenCalled()
})

async function enterCoupon() {
  billingWithoutCard()
  state.offers = [{ name: 'Starter', eligible: true, durationSeconds: 259_200 }]
  await mount()
  await click('Redeem code')
  const field = screen.getByRole<HTMLInputElement>('textbox', { name: 'Coupon code' })
  expect(document.activeElement).toBe(field)
  expect(dialog()?.textContent).toContain('Apply wallet credit to Default org without changing your plan.')
  await act(async () => userEvent.type(field, 'Team#20'))
  expect(state.redeemCoupon).not.toHaveBeenCalled()
  return field
}

it('retains a rejected code and redeems on explicit retry without starting a trial', async () => {
  state.redeemCoupon.mockRejectedValueOnce(new Error('Try again'))
  const field = await enterCoupon()
  await click('Redeem')
  expect(screen.getByRole('alert').textContent).toContain('Try again')
  expect(field.value).toBe('Team#20')
  await click('Redeem')
  expect(state.redeemCoupon.mock.calls).toEqual([
    ['org', 'Team#20'],
    ['org', 'Team#20'],
  ])
  expect(dialog()).toBeNull()
  expect(state.toast).toHaveBeenCalledWith('Coupon redeemed')
  expect(state.connectCard).not.toHaveBeenCalled()
  expect(state.upgrade).not.toHaveBeenCalled()
  expect(state.navigate).not.toHaveBeenCalled()
  expect(state.forget).not.toHaveBeenCalled()
  expect(state.remember).not.toHaveBeenCalled()
  billingWithoutCard(2_000)
  await remount()
  expect(dialog()).toBeNull()
})

it('clears a coupon rejection on edit and submits the corrected code only once', async () => {
  state.redeemCoupon.mockRejectedValueOnce('Invalid code')
  const field = await enterCoupon()
  await click('Redeem')
  expect(screen.getByRole('alert').textContent).toBe('Invalid code')
  expect(field.getAttribute('aria-invalid')).toBe('true')
  await act(async () => userEvent.type(field, 'A'))
  expect(screen.queryByRole('alert')).toBeNull()
  expect(field.getAttribute('aria-invalid')).toBe('false')
  expect(state.redeemCoupon).toHaveBeenCalledTimes(1)

  await act(async () => {
    field.form?.requestSubmit()
    field.form?.requestSubmit()
  })
  expect(state.redeemCoupon.mock.calls).toEqual([
    ['org', 'Team#20'],
    ['org', 'Team#20A'],
  ])
  expect(dialog()).toBeNull()
})

it.each(['dismissal', 'verification loss', 'organization switch'])(
  'keeps redemption exclusive and ignores a late confirmation after %s',
  async (reason) => {
    const redemption = Promise.withResolvers<string>()
    state.redeemCoupon.mockReturnValueOnce(redemption.promise)
    const original = queryKeys.organization.wallet('org')
    const other = queryKeys.organization.wallet('other')
    client.setQueryData(original, { ongoingBalanceCents: 0 })
    client.setQueryData(other, { ongoingBalanceCents: 100 })
    await enterCoupon()
    await click('Redeem')
    await click('Redeem')
    expect(state.redeemCoupon).toHaveBeenCalledTimes(1)
    expect(screen.queryByRole('button', { name: 'Start free trial' })).toBeNull()
    if (reason === 'dismissal') await clickOutside()
    else if (reason === 'organization switch') {
      state.orgId = 'other'
      await remount()
      expect(state.redeemCoupon).toHaveBeenCalledWith('org', 'Team#20')
      expect(screen.queryByRole('textbox', { name: 'Coupon code' })).toBeNull()
    } else {
      state.verified = false
      await mount()
      expect(screen.queryByRole('textbox', { name: 'Coupon code' })).toBeNull()
    }
    await act(async () => redemption.resolve('Coupon redeemed'))
    expect(client.getQueryState(original)?.isInvalidated).toBe(true)
    expect(client.getQueryState(other)?.isInvalidated).toBe(false)
    if (reason === 'dismissal') expect(dialog()).toBeNull()
    else expect(dialog()?.textContent).toContain('What are you building?')
    expect(state.toast).not.toHaveBeenCalled()
    expect(state.upgrade).not.toHaveBeenCalled()
  },
)

it('makes no trial claim and opens card setup when no trial applies', async () => {
  billingWithoutCard()
  state.offers = [{ name: 'Starter', eligible: false, durationSeconds: 259_200 }]
  localStorage.setItem('boxlite:welcome:user:org', JSON.stringify({ completedAt: 1 }))
  await mount()
  expect(dialog()!.textContent).not.toMatch(/trial/i)
  await click('Add payment method')
  expect(state.connectCard).toHaveBeenCalledTimes(1)
  expect(state.navigate).not.toHaveBeenCalled()
})

it('keeps the catalog name for an unrecognized trial plan', async () => {
  billingWithoutCard()
  starter.name = 'Go'
  try {
    state.offers = [{ name: 'Go', eligible: true, durationSeconds: 259_200 }]
    localStorage.setItem('boxlite:welcome:user:org', JSON.stringify({ completedAt: 1 }))
    await mount()
    expect(dialog()!.querySelector('h2')?.textContent).toBe('Try Go free for 3 days')
  } finally {
    starter.name = 'Starter'
  }
})

it('does not submit a trial if tab storage cannot protect the purchase', async () => {
  billingWithoutCard()
  state.offers = [{ name: 'Starter', eligible: true, durationSeconds: 259_200 }]
  await mount()
  const unavailable = vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
    throw new Error('Unavailable')
  })
  try {
    await click('Start free trial')
    expect(state.upgrade).not.toHaveBeenCalled()
    expect(state.toast).toHaveBeenCalled()
  } finally {
    unavailable.mockRestore()
  }
})

it('checks that the wallet still needs a card before starting a Welcome purchase', async () => {
  billingWithoutCard()
  state.offers = [{ name: 'Starter', eligible: true, durationSeconds: 259_200 }]
  state.refetch.mockResolvedValue({ data: { creditCardConnected: true } })
  await mount()
  await click('Start free trial')
  expect(state.upgrade).not.toHaveBeenCalled()
  expect(state.remember).not.toHaveBeenCalled()
})

it.each([true, false])(
  'stops checkout if credit arrives during the wallet check (first visit: %s)',
  async (firstVisit) => {
    const key = 'boxlite:welcome:user:org'
    if (!firstVisit) localStorage.setItem(key, JSON.stringify({ completedAt: 1 }))
    billingWithoutCard()
    state.offers = [{ name: 'Starter', eligible: true, durationSeconds: 259_200 }]
    state.refetch.mockResolvedValue({ data: { creditCardConnected: false, ongoingBalanceCents: 1 } })
    await mount()
    await click('Start free trial')
    expect(state.upgrade).not.toHaveBeenCalled()
    expect(state.navigate).not.toHaveBeenCalled()
    expect(dialog()).toBeNull()
    const { completedAt } = JSON.parse(localStorage.getItem(key) ?? '{}')
    if (firstVisit) expect(completedAt).toBeGreaterThan(0)
    else expect(completedAt).toBe(1)
  },
)

it('billing recovery abandons a trial dismissed during the wallet check', async () => {
  billingWithoutCard()
  state.offers = [{ name: 'Starter', eligible: true, durationSeconds: 259_200 }]
  let finish!: () => void
  state.refetch.mockReturnValue(new Promise((resolve) => (finish = () => resolve({ data: state.wallet }))))
  await mount()
  await click('Start free trial')
  await clickOutside()
  expect(dialog()).toBeNull()
  await act(async () => finish())
  expect(state.upgrade).not.toHaveBeenCalled()
})

it.each(['success', 'failure'])('ignores late checkout %s after dismissing the trial', async (outcome) => {
  billingWithoutCard()
  state.offers = [{ name: 'Starter', eligible: true, durationSeconds: 259_200 }]
  const checkout = Promise.withResolvers<string>()
  state.upgrade.mockReturnValueOnce(checkout.promise)
  await mount()
  await click('Start free trial')
  expect(state.upgrade).toHaveBeenCalledExactlyOnceWith({ organizationId: 'org', planId: 'starter' })
  await clickOutside()
  expect(dialog()).toBeNull()
  await act(async () => {
    if (outcome === 'success') checkout.resolve('https://checkout.stripe.com/c/pay/cs_test_setup')
    else checkout.reject(new Error('offline'))
  })
  expect(state.location.href).toBe('https://console.example.test/dashboard/quickstart')
  expect(state.remember).not.toHaveBeenCalled()
  expect(state.navigate).not.toHaveBeenCalled()
  expect(state.toast).not.toHaveBeenCalled()
})

it('routes an uncertain trial payment to Billing and suppresses another offer after reload', async () => {
  billingWithoutCard()
  state.offers = [{ name: 'Starter', eligible: true, durationSeconds: 259_200 }]
  state.upgrade.mockRejectedValueOnce(new Error('offline'))
  await mount()
  await click('Start free trial')
  expect(state.navigate).toHaveBeenCalledExactlyOnceWith('/dashboard/billing')
  expect(state.remember).not.toHaveBeenCalled()
  expect(dialog()).toBeNull()
  await remount()
  expect(dialog()).toBeNull()
  expect(state.upgrade).toHaveBeenCalledOnce()
})

it('billing recovery dismisses a failed Welcome save without repeating it', async () => {
  state.save.mockRejectedValue(new Error('Unavailable'))
  await mount()
  await click('Coding agent')
  await click('Get started')
  await clickOutside()
  expect(state.save).toHaveBeenCalledOnce()
  expect(dialog()).toBeNull()
})

it('saves a changed use case on dismissal after a failed trial checkout', async () => {
  billingWithoutCard()
  state.offers = [{ name: 'Starter', eligible: true, durationSeconds: 259_200 }]
  state.refetch.mockRejectedValueOnce(new Error('offline'))
  await mount()
  await click('Coding agent')
  await click('Start free trial')
  expect(state.save).toHaveBeenCalledExactlyOnceWith('org', { useCase: 'coding-agent', note: '' })
  expect(state.upgrade).not.toHaveBeenCalled()
  await click('Run tests or CI')
  await clickOutside()
  expect(state.save).toHaveBeenCalledTimes(2)
  expect(state.save).toHaveBeenLastCalledWith('org', { useCase: 'code-execution', note: '' })
  expect(dialog()).toBeNull()
  expect(JSON.parse(localStorage.getItem('boxlite:welcome:user:org') ?? '{}').completedAt).toBeGreaterThan(0)
})

it('does not save an unchanged use case twice after a failed trial checkout', async () => {
  billingWithoutCard()
  state.offers = [{ name: 'Starter', eligible: true, durationSeconds: 259_200 }]
  state.refetch.mockRejectedValueOnce(new Error('offline'))
  await mount()
  await click('Coding agent')
  await click('Start free trial')
  expect(state.save).toHaveBeenCalledExactlyOnceWith('org', { useCase: 'coding-agent', note: '' })
  expect(state.upgrade).not.toHaveBeenCalled()
  await clickOutside()
  expect(state.save).toHaveBeenCalledOnce()
  expect(dialog()).toBeNull()
  expect(JSON.parse(localStorage.getItem('boxlite:welcome:user:org') ?? '{}').completedAt).toBeGreaterThan(0)
})

it.each(['Add payment method', 'Start free trial'])(
  'records a dismissed Welcome save without continuing to %s',
  async (action) => {
    billingWithoutCard()
    if (action === 'Start free trial') {
      state.offers = [{ name: 'Starter', eligible: true, durationSeconds: 259_200 }]
    }
    let finish!: () => void
    state.save.mockReturnValue(new Promise<void>((resolve) => (finish = resolve)))
    await mount()
    await click('Coding agent')
    await click(action)
    await clickOutside()
    expect(dialog()).toBeNull()
    expect(localStorage.getItem('boxlite:welcome:user:org')).toBeNull()
    await act(async () => finish())
    expect(state.save).toHaveBeenCalledOnce()
    expect(state.connectCard).not.toHaveBeenCalled()
    expect(state.upgrade).not.toHaveBeenCalled()
    expect(localStorage.getItem('boxlite:welcome:user:org')).not.toBeNull()
  },
)
