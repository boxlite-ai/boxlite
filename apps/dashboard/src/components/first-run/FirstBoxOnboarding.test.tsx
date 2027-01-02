// @vitest-environment jsdom
import React, { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter } from 'react-router-dom'
import { ConsoleTrackerFixture } from '../tests/ConsoleTrackerFixture'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { FirstBoxQuickstart } from './FirstBoxOnboarding'
const state = vi.hoisted(() => ({ navigate: vi.fn(), post: vi.fn() }))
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
  state.post.mockResolvedValue({})
})
afterEach(async () => {
  await act(async () => root.unmount())
  host.remove()
})
async function mount(url = '/dashboard/quickstart') {
  await act(async () =>
    root.render(
      <MemoryRouter initialEntries={[url]}>
        <ConsoleTrackerFixture>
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
  expect(document.title).toBe('Create your first Box · BoxLite')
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
