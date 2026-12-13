// @vitest-environment jsdom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { WelcomeDialog } from '../first-run/WelcomeDialog'

const state = vi.hoisted(() => ({
  role: 'owner' as string,
  save: vi.fn(),
  saved: vi.fn(),
  connectCard: vi.fn(),
  navigate: vi.fn(),
  billingApiUrl: undefined as string | undefined,
  wallet: undefined as { creditCardConnected: boolean } | undefined,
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
  useApi: () => ({ saveOrganizationOnboarding: state.save, getOrganizationOnboarding: state.saved }),
}))
vi.mock('react-oidc-context', () => ({ useAuth: () => ({ user: { profile: { sub: 'user' } } }) }))
vi.mock('react-router-dom', () => ({ useNavigate: () => state.navigate }))
vi.mock('@/hooks/useConfig', () => ({ useConfig: () => ({ billingApiUrl: state.billingApiUrl }) }))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: { id: 'org', name: 'Default org' },
    authenticatedUserOrganizationMember: { userId: 'user', role: state.role },
  }),
}))
vi.mock('@/hooks/useConnectCard', () => ({ useConnectCard: () => ({ connectCard: state.connectCard }) }))
vi.mock('@/hooks/queries/billingQueries', () => ({
  useOwnerWalletQuery: () => ({ data: state.wallet }),
  useOwnerTrialEligibilityQuery: () => ({ data: state.offers, isSuccess: true, isFetching: false }),
}))
vi.mock('@/components/ProductAnalyticsPreferences', () => ({
  WelcomeAnalyticsConsent: () => <p data-testid="analytics-consent">analytics opt-in</p>,
}))
vi.mock('@/hooks/mutations/useUpgradePlanMutation', () => ({
  useUpgradePlanMutation: () => ({ mutateAsync: state.upgrade }),
}))
vi.mock('@/lib/pending-plan-upgrade', () => ({
  rememberPlanUpgrade: state.remember,
  clearPendingPlanUpgrade: state.forget,
}))
vi.mock('sonner', () => ({ toast: { success: state.toast, info: state.toast } }))
vi.mock('@/hooks/queries/usePlansQuery', () => ({ usePlansQuery: () => ({ data: [team, starter] }) }))

let root: Root
let host: HTMLDivElement
beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  localStorage.clear()
  Object.assign(state, { role: 'owner', billingApiUrl: undefined, wallet: undefined, offers: [] })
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
})
afterEach(async () => {
  vi.unstubAllGlobals()
  await act(async () => root.unmount())
  document.body.innerHTML = ''
})
async function mount() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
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
function billingWithoutCard() {
  state.billingApiUrl = 'https://billing.example'
  state.wallet = { creditCardConnected: false }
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

it('saves the chosen use case through the onboarding API when the owner gets started', async () => {
  await mount()
  await click('Coding agent')
  await click('Get started')
  expect(state.save).toHaveBeenCalledExactlyOnceWith('org', { useCase: 'coding-agent', note: '' })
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

it('offers every eligible trial plan, cheapest chosen first, and opens the picked plan’s confirmation', async () => {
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

it('asks for a card on every page load until one is added, without repeating the welcome', async () => {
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

it('shows Billing’s display name for the catalog’s Go plan', async () => {
  billingWithoutCard()
  starter.name = 'Go'
  try {
    state.offers = [{ name: 'Go', eligible: true, durationSeconds: 259_200 }]
    localStorage.setItem('boxlite:welcome:user:org', JSON.stringify({ completedAt: 1 }))
    await mount()
    expect(dialog()!.querySelector('h2')?.textContent).toBe('Try Starter free for 3 days')
  } finally {
    starter.name = 'Starter'
  }
})

it('asks for the product analytics opt-in on the first visit only', async () => {
  billingWithoutCard()
  await mount()
  expect(dialog()!.querySelector('[data-testid="analytics-consent"]')).not.toBeNull()
  await clickOutside()
  await remount()
  expect(dialog()!.textContent).toContain('Add payment method')
  expect(dialog()!.querySelector('[data-testid="analytics-consent"]')).toBeNull()
})
