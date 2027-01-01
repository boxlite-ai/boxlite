// @vitest-environment jsdom
import React, { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { getByRole, queryByRole } from '@testing-library/dom'
import { MemoryRouter } from 'react-router-dom'
import { ConsoleTrackerFixture } from '../tests/ConsoleTrackerFixture'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { FirstBoxQuickstart } from './FirstBoxOnboarding'
const state = vi.hoisted(() => ({ navigate: vi.fn(), post: vi.fn(), sub: '' }))
vi.mock('react-oidc-context', () => ({ useAuth: () => ({ user: { profile: { sub: state.sub } } }) }))
vi.mock('@/hooks/useApi', () => ({ useApi: () => ({ axiosInstance: { post: state.post } }) }))
vi.mock('@/hooks/useConfig', () => ({ useConfig: () => ({}) }))
vi.mock('react-router-dom', async () => ({
  ...(await vi.importActual('react-router-dom')),
  useNavigate: () => state.navigate,
}))
vi.mock('./ConsoleTemplatePicker', () => ({ ConsoleTemplatePicker: () => <p>Image picker</p> }))
vi.mock('@/components/OnboardingGuideDialog', () => ({
  OnboardingGuideDialog: ({ preview, onOpenChange, onProgressChange }: any) => (
    <div data-testid="guide" data-recipe={preview.recipe.id}>
      <button onClick={() => preview.onConsole()}>Choose image</button>
      <button onClick={() => onOpenChange(false)}>Close guide</button>
      <button onClick={() => onProgressChange({})}>Progress</button>
    </div>
  ),
}))
let root: Root, host: HTMLDivElement
beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  host = document.createElement('div')
  document.body.append(host)
  root = createRoot(host)
  vi.clearAllMocks()
  state.sub = 'mock-user-00000001'
  vi.stubEnv('VITE_QUICKSTART_USE_CASES', 'false')
  state.post.mockResolvedValue({})
})
afterEach(async () => {
  await act(async () => root.unmount())
  host.remove()
  vi.unstubAllGlobals()
  vi.unstubAllEnvs()
})
async function mount(url = '/dashboard/quickstart') {
  await act(async () =>
    root.render(
      <MemoryRouter initialEntries={[url]}>
        <ConsoleTrackerFixture subject={state.sub}>
          <FirstBoxQuickstart />
        </ConsoleTrackerFixture>
      </MemoryRouter>,
    ),
  )
}
async function click(label: string) {
  await act(async () =>
    Array.from(host.querySelectorAll('button'))
      .find((e) => e.querySelector('[data-replay-label]')?.textContent === label || e.textContent === label)!
      .click(),
  )
}
it('switches between SDK, console and agent prompt without reopening the old modal', async () => {
  await mount()
  expect(queryByRole(host, 'link')).toBeNull()
  expect(
    host.querySelector('[data-replay-label="Deploy from SDK / CLI"]')?.closest('button')?.getAttribute('aria-pressed'),
  ).toBe('true')
  await click('Deploy from console')
  expect(host.textContent).toContain('Image picker')
  expect(host.querySelector('[data-testid="guide"]')!.parentElement!.hidden).toBe(true)
  await click('Deploy from prompt')
  expect(host.querySelector('[data-testid="guide"]')!.parentElement!.hidden).toBe(false)
  await click('Progress')
  await click('Choose image')
  expect(host.textContent).toContain('Image picker')
  await click('Deploy from SDK / CLI')
  await click('Close guide')
  expect(state.navigate).toHaveBeenCalledWith('/dashboard/boxes')
  const deployments = state.post.mock.calls.filter(([, body]) => body.event === 'console_onboarding_step')
  expect(deployments).toEqual(
    ['console', 'prompt', 'sdk_cli'].map((selection) => [
      '/analytics/organizations/org-1/console-events',
      expect.objectContaining({
        event: 'console_onboarding_step',
        action: 'quickstart_deploy_mode_selected',
        selection,
      }),
      expect.any(Object),
    ]),
  )
})
it('opens the console directly from an image catalog deep link', async () => {
  await mount('/?method=console&template=python')
  expect(host.textContent).toContain('Image picker')
  expect(host.querySelector('[data-testid="guide"]')!.parentElement!.hidden).toBe(true)
})

const steps = () =>
  state.post.mock.calls.map(([, event]) => event).filter((event) => event.event === 'console_onboarding_step')

it('counts control entries with no link or click and keeps the SDK default', async () => {
  vi.stubEnv('VITE_QUICKSTART_USE_CASES', 'true')
  state.sub = 'mock-user-00000000'
  await mount()
  expect(queryByRole(host, 'link')).toBeNull()
  expect(getByRole(host, 'button', { name: /Deploy from SDK/ }).getAttribute('aria-pressed')).toBe('true')
  expect(steps()).toEqual([expect.objectContaining({ action: 'quickstart_use_cases_entered', selection: 'control' })])
  expect(steps()[0].occurredAt).toBe(state.post.mock.calls[0][1].occurredAt)
})

it('counts a visible link once and opens docs without changing the deployment method', async () => {
  vi.stubEnv('VITE_QUICKSTART_USE_CASES', 'true')
  let notify: (entries: Partial<IntersectionObserverEntry>[]) => void = () => {
    throw new Error('The link observer did not start')
  }
  const observe = vi.fn()
  const disconnect = vi.fn()
  vi.stubGlobal(
    'IntersectionObserver',
    class {
      constructor(callback: typeof notify) {
        notify = callback
      }
      observe = observe
      disconnect = disconnect
    },
  )
  await mount('/dashboard/quickstart?method=console&template=python')
  const link = getByRole(host, 'link', { name: 'Explore use cases' }) as HTMLAnchorElement
  expect(link.href).toBe('https://docs.boxlite.ai/use-cases')
  expect(link.target).toBe('_blank')
  expect(link.relList.contains('noreferrer')).toBe(true)
  expect(observe).toHaveBeenCalledWith(link)
  const hidden = vi.spyOn(document, 'hidden', 'get').mockReturnValue(true)
  document.dispatchEvent(new Event('visibilitychange'))
  notify([{ isIntersecting: true, intersectionRatio: 1 }])
  hidden.mockRestore()
  document.dispatchEvent(new Event('visibilitychange'))
  notify([{ isIntersecting: false, intersectionRatio: 0 }])
  expect(steps()).toEqual([expect.objectContaining({ action: 'quickstart_use_cases_entered', selection: 'link' })])
  notify([{ isIntersecting: true, intersectionRatio: 1 }])
  notify([{ isIntersecting: true, intersectionRatio: 1 }])
  link.addEventListener('click', (event) => event.preventDefault())
  link.click()
  expect(steps().map(({ action }) => action)).toEqual([
    'quickstart_use_cases_entered',
    'quickstart_use_cases_visible',
    'quickstart_use_cases_clicked',
  ])
  expect(getByRole(host, 'button', { name: /Deploy from console/ }).getAttribute('aria-pressed')).toBe('true')
  expect(state.navigate).not.toHaveBeenCalled()
  expect(state.post.mock.calls.every(([path]) => path === '/analytics/organizations/org-1/console-events')).toBe(true)
})
