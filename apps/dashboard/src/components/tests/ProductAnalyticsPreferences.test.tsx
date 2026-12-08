// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, Link } from 'react-router-dom'
import { getByRole, queryByRole } from '@testing-library/dom'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { ProductAnalyticsProvider, ProductAnalyticsSettings } from '../ProductAnalyticsPreferences'
import { captureSignupEntry, clearSignupSource } from '@/lib/signup-attribution'
import { recordConsoleOnboardingStep, recordConsoleTabSelection } from '@/hooks/useConsoleAnalytics'
import { BOX_TEMPLATES } from '@/lib/quickstart/box-templates'
import { getOnboardingInterfaces } from '@/lib/onboarding-code-examples'
import { validOnboardingInteraction } from '../../../../shared/console-analytics'
import { RoutePath } from '@/enums/RoutePath'

const http = vi.hoisted(() => ({ get: vi.fn(), put: vi.fn(), post: vi.fn() }))
vi.mock('@/hooks/useApi', () => ({ useApi: () => ({ axiosInstance: http }) }))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({ selectedOrganization: { id: organizationId } }),
}))
vi.mock('react-oidc-context', () => ({
  useAuth: () => ({ isAuthenticated: true, user: { profile: { sub: 'person' } } }),
}))
vi.mock('@/hooks/useConfig', () => ({
  useConfig: () => ({ posthog: { host: 'https://example.invalid', apiKey: 'phc_test' } }),
}))

let root: Root
let host: HTMLDivElement
let client: QueryClient
let organizationId: string
let allowed: boolean | null
const pause = () => new Promise<void>((r) => setTimeout(r, 5))

async function mount(path = '/dashboard/boxes?secret=raw-query') {
  await act(async () => {
    root.render(
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={[path]}>
          <ProductAnalyticsProvider>
            <ProductAnalyticsSettings />
            <button data-console-action="new_box">Private project name</button>
            <button data-console-action="quickstart_template_selected" data-console-selection="pgvector">
              Select pgvector
            </button>
            <button data-console-action="quickstart_template_create_click">Create Box</button>
            <div data-console-tab-selections>
              <button role="tab">Raw SDK click</button>
            </div>
            <Link to="/dashboard/boxes/private-box-id?utm_source=private-referrer">Open private box</Link>
            <div className="xterm">
              <button>terminal content</button>
            </div>
          </ProductAnalyticsProvider>
        </MemoryRouter>
      </QueryClientProvider>,
    )
  })
  await act(pause)
}
async function click(name: string, role = 'button') {
  await act(async () => {
    getByRole(host, role, { name }).click()
    await pause()
  })
  await act(pause)
}
beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  vi.resetAllMocks()
  organizationId = 'organization'
  allowed = null
  http.get.mockImplementation(async () => ({
    data: { allowed, enabledFrom: allowed ? new Date(0).toISOString() : null },
  }))
  http.put.mockImplementation(async (_path, choice) => {
    allowed = choice.allowed
    return { data: { allowed, version: 1, decidedAt: new Date().toISOString() } }
  })
  http.post.mockResolvedValue({})
  host = document.createElement('div')
  document.body.append(host)
  root = createRoot(host)
  client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } })
})
afterEach(async () => {
  await act(async () => root.unmount())
  client.clear()
  host.remove()
  localStorage.clear()
  clearSignupSource()
})
it('starts off, ignores the old browser choice, and sends only subsequent sanitized activity', async () => {
  localStorage.setItem('privacy_consent_person', JSON.stringify({ analytics: true }))
  await mount()
  expect(getByRole(host, 'switch', { name: 'Product analytics' }).getAttribute('aria-checked')).toBe('false')
  await click('Private project name')
  await click('Product analytics', 'switch')
  expect(http.put).toHaveBeenCalledWith('/analytics/consent', { allowed: true, version: 1 })
  expect(http.get).toHaveBeenCalledTimes(1)
  expect(http.post).not.toHaveBeenCalled()
  await click('terminal content')
  expect(http.post).not.toHaveBeenCalled()
  await click('Private project name')
  await act(async () => recordConsoleTabSelection('view_billing_wallet'))
  await click('Open private box', 'link')
  const events = http.post.mock.calls.map(([, e]) => e)
  expect(events.map((e) => e.event)).toEqual([
    'console_control_click',
    'console_control_click',
    'console_control_click',
    '$pageview',
  ])
  expect(events[0]).toMatchObject({ action: 'new_box', page: '/dashboard/boxes' })
  expect(events[1]).toMatchObject({ action: 'view_billing_wallet', control: 'tab' })
  expect(events[2].destination).toBe('/dashboard/boxes/:boxId')
  expect(events[3].page).toBe('/dashboard/boxes/:boxId')
  expect(JSON.stringify(events)).not.toMatch(
    /raw-query|private-box-id|private-referrer|Private project name|terminal content/,
  )
  await click('Product analytics', 'switch')
  expect(http.put).toHaveBeenLastCalledWith('/analytics/consent', { allowed: false, version: 1 })
  await click('Private project name')
  expect(http.post).toHaveBeenCalledTimes(4)
})
it('keeps reporting after a failed opt-in without replaying the open page', async () => {
  await mount()
  const grant = Promise.withResolvers<never>()
  http.put.mockReturnValueOnce(grant.promise)

  await click('Product analytics', 'switch')
  expect(http.post).not.toHaveBeenCalled()
  await click('Open private box', 'link')
  const events = http.post.mock.calls.map(([, event]) => [event.event, event.page])
  expect(events).toEqual([
    ['console_control_click', '/dashboard/boxes'],
    ['$pageview', '/dashboard/boxes/:boxId'],
  ])

  await act(async () => grant.reject(new Error('network unavailable')))
  await click('Private project name')
  expect(http.post).toHaveBeenCalledTimes(3)
  expect(getByRole(host, 'switch', { name: 'Product analytics' }).getAttribute('aria-checked')).toBe('true')
})
it.each([true, false])('stops local reporting after a scoped denial with personal consent %s', async (allowed) => {
  await mount()
  await click('Product analytics', 'switch')
  await click('Private project name')
  expect(http.post).toHaveBeenCalledTimes(1)
  expect(http.get).toHaveBeenCalledTimes(1)

  http.get.mockResolvedValueOnce({ data: { allowed, enabledFrom: null } })
  await act(async () => {
    await client.invalidateQueries()
    await pause()
  })
  await click('Open private box', 'link')

  expect(http.get).toHaveBeenCalledTimes(2)
  expect(http.post).toHaveBeenCalledTimes(1)
  expect(getByRole(host, 'switch', { name: 'Product analytics' }).getAttribute('aria-checked')).toBe(String(allowed))
})
it('keeps reporting off when a fresh denial arrives during a failed withdrawal', async () => {
  await mount()
  await click('Product analytics', 'switch')
  await click('Private project name')
  expect(http.post).toHaveBeenCalledTimes(1)

  const withdrawal = Promise.withResolvers<never>()
  http.put.mockReturnValueOnce(withdrawal.promise)
  await click('Product analytics', 'switch')
  expect(http.put).toHaveBeenLastCalledWith('/analytics/consent', { allowed: false, version: 1 })
  http.get.mockResolvedValueOnce({ data: { allowed: true, enabledFrom: null } })
  await act(async () => {
    await client.invalidateQueries()
    await pause()
  })
  await act(async () => withdrawal.reject(new Error('network unavailable')))
  await click('Open private box', 'link')

  expect(http.post).toHaveBeenCalledTimes(1)
})
it('keeps analytics off if a user continues without granting consent', async () => {
  await mount()
  expect(getByRole(host, 'switch', { name: 'Product analytics' }).getAttribute('aria-checked')).toBe('false')
  await click('Open private box', 'link')
  expect(http.put).not.toHaveBeenCalled()
  expect(http.post).not.toHaveBeenCalled()
})
it('honors an existing grant on the first admitted view and skips failed preference reads', async () => {
  allowed = true
  await mount()
  expect(http.post).toHaveBeenCalledTimes(1)
  expect(http.post.mock.calls[0][1]).toMatchObject({ event: '$pageview', page: '/dashboard/boxes' })
  http.get.mockRejectedValue(Error('offline'))
  await act(async () => {
    await client.invalidateQueries()
    await pause()
  })
  await click('Private project name')
  expect(http.post).toHaveBeenCalledTimes(1)
})

it('keeps the confirmed grant active when a withdrawal fails and allows a retry', async () => {
  allowed = true
  await mount()
  const alreadySent = http.post.mock.calls.length
  http.put.mockRejectedValueOnce(new Error('network unavailable'))
  await click('Product analytics', 'switch')
  expect(getByRole(host, 'alert').textContent).toContain('Could not confirm your preference')
  await click('Private project name')
  expect(http.post).toHaveBeenCalledTimes(alreadySent + 1)
  expect(getByRole(host, 'switch', { name: 'Product analytics' }).getAttribute('aria-checked')).toBe('true')
  await click('Product analytics', 'switch')
  expect(getByRole(host, 'switch', { name: 'Product analytics' }).getAttribute('aria-checked')).toBe('false')
  expect(queryByRole(host, 'alert')).toBeNull()
})

it('collects until withdrawal succeeds and stops across cached organizations on acknowledgement', async () => {
  allowed = true
  await mount()
  http.post.mockClear()

  const withdrawal = Promise.withResolvers<void>()
  http.put.mockImplementationOnce(async () => {
    await withdrawal.promise
    allowed = false
    return { data: { allowed, version: 1, decidedAt: new Date().toISOString() } }
  })
  await click('Product analytics', 'switch')
  await click('Private project name')
  expect(http.post).toHaveBeenCalledTimes(1)

  organizationId = 'other-org'
  await mount()
  const beforeWithdrawal = http.post.mock.calls.length

  // Hold a GET started under the old grant across the acknowledged withdrawal.
  const oldRead = Promise.withResolvers<void>()
  http.get.mockImplementationOnce(async () => {
    await oldRead.promise
    return { data: { allowed: true, enabledFrom: new Date(0).toISOString() } }
  })
  await act(async () => {
    void client.invalidateQueries()
    await pause()
  })
  await act(async () => {
    withdrawal.resolve()
    await pause()
    oldRead.resolve()
    await pause()
  })
  expect(getByRole(host, 'switch', { name: 'Product analytics' }).getAttribute('aria-checked')).toBe('false')
  await click('Private project name')

  organizationId = 'organization'
  await mount()
  await click('Private project name')
  expect(http.post).toHaveBeenCalledTimes(beforeWithdrawal)
})

it('can retry after a failed preference read and keeps a saved refusal off', async () => {
  allowed = false
  http.get.mockRejectedValueOnce(new Error('offline'))
  await mount()
  expect(getByRole(host, 'alert').textContent).toContain('Could not load your preference')
  expect(getByRole(host, 'switch', { name: 'Product analytics' }).hasAttribute('disabled')).toBe(true)
  await click('Refresh')
  expect(queryByRole(host, 'alert')).toBeNull()
  expect(getByRole(host, 'switch', { name: 'Product analytics' }).getAttribute('aria-checked')).toBe('false')
  expect(http.post).not.toHaveBeenCalled()
})

it('queues the destination pageview during a navigation burst and preserves its occurrence time', async () => {
  allowed = true
  await mount()
  http.post.mockClear()
  const slow = Promise.withResolvers<void>()
  http.post.mockReturnValueOnce(slow.promise).mockReturnValueOnce(slow.promise)
  await click('Private project name')
  await click('Open private box', 'link')
  expect(http.post).toHaveBeenCalledTimes(2)
  const beforeDrain = Date.now()
  await act(async () => {
    slow.reject(new Error('transport unavailable'))
    await pause()
  })
  expect(http.post).toHaveBeenCalledTimes(3)
  const pageview = http.post.mock.calls[2][1]
  expect(pageview).toMatchObject({ event: '$pageview', page: '/dashboard/boxes/:boxId' })
  expect(Date.parse(pageview.occurredAt)).toBeLessThanOrEqual(beforeDrain)
})

it('bounds the waiting queue during a stalled transport', async () => {
  allowed = true
  await mount()
  http.post.mockClear()
  const slow = Promise.withResolvers<void>()
  http.post.mockReturnValue(slow.promise)
  const button = getByRole(host, 'button', { name: 'Private project name' })
  for (let i = 0; i < 30; i++) button.click()
  expect(http.post).toHaveBeenCalledTimes(2)
  await act(async () => {
    slow.resolve()
    await pause()
  })
  expect(http.post).toHaveBeenCalledTimes(18)
})

it.each(['withdrawal', 'organization switch'])('discards queued interactions on %s', async (change) => {
  allowed = true
  await mount()
  http.post.mockClear()
  const slow = Promise.withResolvers<void>()
  http.post.mockReturnValue(slow.promise)
  await click('Private project name')
  await click('Open private box', 'link')
  if (change === 'withdrawal') {
    await click('Product analytics', 'switch')
  } else {
    organizationId = 'other-org'
    await mount()
  }
  const beforeDrain = http.post.mock.calls.length
  await act(async () => {
    slow.resolve()
    await pause()
  })
  expect(http.post).toHaveBeenCalledTimes(beforeDrain)
})

it('sends a pending signup source only after the Settings grant is saved', async () => {
  window.history.replaceState(null, '', '/#bl_referrer=t.co')
  captureSignupEntry()
  await mount()
  const claims = () => http.post.mock.calls.filter(([route]) => route === '/analytics/signup-source')
  expect(claims()).toHaveLength(0)
  http.put.mockRejectedValueOnce(new Error('offline'))
  await click('Product analytics', 'switch')
  expect(claims()).toHaveLength(0)
  await click('Refresh')
  expect(claims()).toHaveLength(0)
  await click('Product analytics', 'switch')
  expect(claims()).toHaveLength(1)
  expect(claims()[0][1]).toMatchObject({ source: 't.co', kind: 'referrer' })
  expect(http.put).toHaveBeenLastCalledWith('/analytics/consent', { allowed: true, version: 1 })
  expect(http.get).toHaveBeenCalledTimes(2)
})

it('sends one onboarding event per tagged Quickstart interaction', async () => {
  allowed = true
  await mount('/dashboard/quickstart')
  expect(http.post.mock.calls.map(([, event]) => event.event)).toEqual(['$pageview'])
  http.post.mockClear()
  await click('Select pgvector')
  await click('Select pgvector')
  await click('Create Box')
  await click('Raw SDK click', 'tab')
  await act(async () => recordConsoleTabSelection('quickstart_sdk_tab_selected', 'python'))
  expect(http.post.mock.calls.map(([, event]) => [event.event, event.action, event.selection])).toEqual([
    ['console_onboarding_step', 'quickstart_template_selected', 'pgvector'],
    ['console_onboarding_step', 'quickstart_template_selected', 'pgvector'],
    ['console_onboarding_step', 'quickstart_template_create_click', undefined],
    ['console_onboarding_step', 'quickstart_sdk_tab_selected', 'python'],
  ])
})

it('drops Welcome steps before grant and from a different organization', async () => {
  await mount('/dashboard/welcome')
  await act(async () => recordConsoleOnboardingStep('org_create_started', organizationId))
  await click('Product analytics', 'switch')
  expect(http.post).not.toHaveBeenCalled()
  await act(async () => recordConsoleOnboardingStep('use_case_selected', 'old-org', 'browser-agent'))
  await act(async () => recordConsoleOnboardingStep('org_create_started', organizationId))
  expect(http.post).toHaveBeenCalledTimes(1)
  expect(http.post.mock.calls[0][1]).toMatchObject({ event: 'console_onboarding_step', action: 'org_create_started' })
})

it('admits every public Quickstart interface and template ID', () => {
  for (const [action, control, entries] of [
    ['quickstart_sdk_tab_selected', 'tab', getOnboardingInterfaces()],
    ['quickstart_template_selected', 'button', BOX_TEMPLATES],
  ] as const) {
    for (const { id } of entries) {
      expect(validOnboardingInteraction({ page: RoutePath.QUICKSTART, action, control, selection: id })).toBe(true)
    }
  }
})
