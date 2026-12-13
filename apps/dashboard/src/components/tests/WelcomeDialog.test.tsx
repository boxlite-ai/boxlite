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
}))
vi.mock('@/hooks/useApi', () => ({
  useApi: () => ({ saveOrganizationOnboarding: state.save, getOrganizationOnboarding: state.saved }),
}))
vi.mock('react-oidc-context', () => ({ useAuth: () => ({ user: { profile: { sub: 'user' } } }) }))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: { id: 'org', name: 'Default org' },
    authenticatedUserOrganizationMember: { userId: 'user', role: state.role },
  }),
}))
vi.mock('@/components/ProductAnalyticsPreferences', () => ({
  WelcomeAnalyticsConsent: () => <p data-testid="analytics-consent">analytics opt-in</p>,
}))

let root: Root
let host: HTMLDivElement
beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  localStorage.clear()
  state.role = 'owner'
  state.save.mockReset().mockResolvedValue(undefined)
  state.saved.mockReset().mockResolvedValue(null)
  host = document.createElement('div')
  document.body.append(host)
  root = createRoot(host)
})
afterEach(async () => {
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

it('welcomes an owner once with the Terms notice and analytics opt-in; a click outside saves nothing', async () => {
  await mount()
  expect(dialog()?.textContent).toContain('Welcome to BoxLite')
  const hrefs = Array.from(dialog()!.querySelectorAll('a')).map((link) => link.getAttribute('href'))
  expect(hrefs).toEqual(expect.arrayContaining(['https://boxlite.ai/legal/terms', 'https://boxlite.ai/legal/privacy']))
  expect(dialog()!.querySelector('[data-testid="analytics-consent"]')).not.toBeNull()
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

it('stays hidden for members who are not owners', async () => {
  state.role = 'member'
  await mount()
  expect(dialog()).toBeNull()
})
