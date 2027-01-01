// @vitest-environment jsdom
// @vitest-environment-options {"url": "https://app.boxlite.ai/"}
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, Link } from 'react-router-dom'
import { getAllByRole, getByRole, getByText, queryByRole } from '@testing-library/dom'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { ProductAnalyticsProvider, ProductAnalyticsSettings } from '../ProductAnalyticsPreferences'
import { captureSignupEntry, clearSignupSource } from '@/lib/signup-attribution'
import { captureWebsiteVisitor, takeWebsiteHubspotVisitor } from '@/lib/website-visitor'
import { recordConsoleTabSelection } from '@/hooks/useConsoleAnalytics'
import { BOX_TEMPLATES } from '@/lib/quickstart/box-templates'
import { getOnboardingInterfaces } from '@/lib/onboarding-code-examples'
import { validOnboardingInteraction } from '../../../../shared/console-analytics'
import { RoutePath } from '@/enums/RoutePath'
import { analyticsNoticeVersion } from '../../../../shared/console-analytics'

const http = vi.hoisted(() => ({ get: vi.fn(), put: vi.fn(), post: vi.fn() }))
const record = vi.hoisted(() => vi.fn())
vi.mock('@/hooks/useConsoleRecording', () => ({ useConsoleRecording: record }))
vi.mock('@/hooks/useApi', () => ({ useApi: () => ({ axiosInstance: http }) }))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({ selectedOrganization: { id: organizationId } }),
}))
vi.mock('react-oidc-context', () => ({
  useAuth: () => ({ isAuthenticated: true, user: { profile: { sub: 'person' } } }),
}))
vi.mock('@/hooks/useConfig', () => ({
  useConfig: () => ({ posthog: { host: 'https://example.invalid', apiKey: posthogApiKey } }),
}))

let root: Root
let host: HTMLDivElement
let client: QueryClient
let organizationId: string
let posthogApiKey: string | undefined
let allowed: boolean | null
let recording: boolean
let shareReports: boolean
let signup: boolean
let creatorOff: boolean
const pause = () => new Promise<void>((r) => setTimeout(r, 5))
// The account details reach PostHog without a browser, so the switch that stops them has to name them.
const usageSwitch = () =>
  getByRole(host, 'switch', {
    name: 'Usage analytics',
    description: /name, email, sign-in method, signup date, organization count and ownership with PostHog/,
  })
const recordingSwitch = () => getByRole(host, 'switch', { name: 'Session recordings' })
const reports = 'Error reports'
const attribution = 'Signup attribution'
const signupSwitch = () => getByRole(host, 'switch', { name: attribution })
const claims = () => http.post.mock.calls.filter(([route]) => route === '/analytics/signup-source')
const hubspotLinks = () => http.post.mock.calls.filter(([route]) => String(route).endsWith('/hubspot-signup'))
const hutk = '0123456789abcdef0123456789abcdef'
function handedOver() {
  Object.defineProperty(document, 'referrer', { value: 'https://boxlite.ai/pricing', configurable: true })
  window.history.replaceState(null, '', `/#bl_hs=${hutk}`)
  captureWebsiteVisitor()
  window.history.replaceState(null, '', '/')
}
const saved = (setting: string, enabled: boolean) => [
  '/analytics/preferences',
  { setting, enabled, version: analyticsNoticeVersion },
]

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
  posthogApiKey = 'phc_test'
  allowed = null
  recording = true
  shareReports = true
  signup = true
  creatorOff = false
  http.get.mockImplementation(async () => ({
    data: {
      allowed,
      recording,
      reports: shareReports,
      signup,
      signupEnabled: signup && allowed !== false && !creatorOff,
      reportsEnabled: shareReports && allowed !== false && !creatorOff,
      recordingEnabled: recording && allowed !== false && !creatorOff,
      usage: allowed !== false && !creatorOff,
      enabledFrom: allowed && !creatorOff ? new Date(0).toISOString() : null,
    },
  }))
  http.put.mockImplementation(async (_path, choice) => {
    if (choice.setting === 'usage') allowed = choice.enabled ? null : false
    if (choice.setting === 'signup') signup = choice.enabled
    if (choice.setting === 'reports') shareReports = choice.enabled
    if (choice.setting === 'recording') recording = choice.enabled
    return {
      data: {
        allowed,
        recording,
        reports: shareReports,
        signup,
        version: analyticsNoticeVersion,
        decidedAt: new Date().toISOString(),
      },
    }
  })
  http.post.mockResolvedValue({})
  host = document.createElement('div')
  document.body.append(host)
  root = createRoot(host)
  client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } })
})
afterEach(async () => {
  await act(async () => root.unmount())
  vi.unstubAllEnvs()
  client.clear()
  host.remove()
  localStorage.clear()
  clearSignupSource()
  takeWebsiteHubspotVisitor('person', false)
})
it('explains disabled switches once when analytics is unconfigured', async () => {
  posthogApiKey = undefined
  await mount('/dashboard/user/privacy')
  getByText(host, 'Unavailable in this environment')
  const switches = getAllByRole(host, 'switch')
  expect(switches).toHaveLength(4)
  for (const control of switches) expect(control.hasAttribute('disabled')).toBe(true)
  expect(http.get).not.toHaveBeenCalled()
})

it('shows all four switches on by default, ignores the old browser choice, and sends sanitized activity', async () => {
  localStorage.setItem('privacy_consent_person', JSON.stringify({ analytics: false }))
  await mount()
  expect(usageSwitch().getAttribute('aria-checked')).toBe('true')
  expect(recordingSwitch().getAttribute('aria-checked')).toBe('true')
  expect(getByRole(host, 'switch', { name: reports }).getAttribute('aria-checked')).toBe('true')
  expect(signupSwitch().getAttribute('aria-checked')).toBe('true')
  expect(record).toHaveBeenLastCalledWith(organizationId, true, true)
  for (const name of ['Session recordings', reports, attribution]) {
    getByRole(host, 'switch', { name, description: /^On by default with usage analytics\./ })
  }
  await click('terminal content')
  await click('Private project name')
  await act(async () => recordConsoleTabSelection('view_billing_wallet'))
  await click('Open private box', 'link')
  expect(http.put).not.toHaveBeenCalled()
  const events = http.post.mock.calls.map(([, e]) => e)
  expect(events.map((e) => e.event)).toEqual([
    '$pageview',
    'console_control_click',
    'console_control_click',
    'console_control_click',
    '$pageview',
  ])
  expect(events[0]).toMatchObject({ page: '/dashboard/boxes' })
  expect(events[1]).toMatchObject({ action: 'new_box', page: '/dashboard/boxes' })
  expect(events[2]).toMatchObject({ action: 'view_billing_wallet', control: 'tab' })
  expect(events[3].destination).toBe('/dashboard/boxes/:boxId')
  expect(events[4].page).toBe('/dashboard/boxes/:boxId')
  expect(JSON.stringify(events)).not.toMatch(
    /raw-query|private-box-id|private-referrer|Private project name|terminal content/,
  )
})
it('requires an affirmative organization decision before recording, reporting or attributing a signup', async () => {
  window.history.replaceState(null, '', '/?utm_source=docs')
  captureSignupEntry()
  const pending = Promise.withResolvers<unknown>()
  http.get.mockReturnValueOnce(pending.promise)
  await mount()
  expect(record).toHaveBeenLastCalledWith(organizationId, false, false)
  expect(claims()).toHaveLength(0)
  await act(async () => {
    pending.resolve({ data: { allowed: null, recording: true, reports: true, signup: true, usage: true } })
    await pause()
  })
  expect(recordingSwitch().getAttribute('aria-checked')).toBe('true')
  expect(record).not.toHaveBeenCalledWith(organizationId, true, expect.anything())
  expect(record).not.toHaveBeenCalledWith(organizationId, expect.anything(), true)
  expect(claims()).toHaveLength(0)
})
it('sends nothing when the organization creator turned analytics off', async () => {
  creatorOff = true
  await mount()
  await click('Private project name')
  await click('Open private box', 'link')
  expect(http.post).not.toHaveBeenCalled()
  expect(usageSwitch().getAttribute('aria-checked')).toBe('true')
  expect(record).not.toHaveBeenCalledWith(organizationId, true, expect.anything())
})
it('keeps the creator off when the member saves a choice of their own', async () => {
  creatorOff = true
  allowed = false
  await mount()
  await click('Usage analytics', 'switch')
  await click(reports, 'switch')
  expect(http.put.mock.calls).toEqual([saved('usage', true), saved('reports', false)])
  expect(record).toHaveBeenLastCalledWith(organizationId, false, false)
  await click('Private project name')
  await click('Open private box', 'link')
  expect(http.post.mock.calls.filter(([route]) => String(route).includes('console-events'))).toEqual([])
})
it('saves a refusal when usage is turned off and clears it when turned back on', async () => {
  await mount()
  http.post.mockClear()
  await click('Usage analytics', 'switch')
  expect(http.put).toHaveBeenLastCalledWith(...saved('usage', false))
  expect(usageSwitch().getAttribute('aria-checked')).toBe('false')
  await click('Private project name')
  expect(http.post).not.toHaveBeenCalled()
  await click('Usage analytics', 'switch')
  expect(http.put).toHaveBeenLastCalledWith(...saved('usage', true))
  expect(usageSwitch().getAttribute('aria-checked')).toBe('true')
  expect(record).toHaveBeenLastCalledWith(organizationId, true, true)
  expect(signupSwitch().getAttribute('aria-checked')).toBe('true')
  await click('Private project name')
  expect(http.post.mock.calls.map(([, e]) => e.event)).toEqual(['console_control_click'])
})
it('keeps each choice independent and restores saved choices after usage withdrawal', async () => {
  await mount()
  await click('Session recordings', 'switch')
  expect(record).toHaveBeenLastCalledWith(organizationId, false, true)
  await click('Session recordings', 'switch')
  expect(record).toHaveBeenLastCalledWith(organizationId, true, true)
  await click(attribution, 'switch')
  expect(http.put).toHaveBeenLastCalledWith(...saved('signup', false))
  expect(record).toHaveBeenLastCalledWith(organizationId, true, true)
  await click(reports, 'switch')
  expect(record).toHaveBeenLastCalledWith(organizationId, true, false)
  await click('Session recordings', 'switch')
  expect(http.put).toHaveBeenLastCalledWith(...saved('recording', false))
  expect(record).toHaveBeenLastCalledWith(organizationId, false, false)
  expect(getByRole(host, 'switch', { name: reports }).hasAttribute('disabled')).toBe(false)
  expect(recordingSwitch().getAttribute('aria-checked')).toBe('false')
  expect(usageSwitch().getAttribute('aria-checked')).toBe('true')
  await click('Session recordings', 'switch')
  expect(http.put).toHaveBeenLastCalledWith(...saved('recording', true))
  expect(record).toHaveBeenLastCalledWith(organizationId, true, false)
  await click('Usage analytics', 'switch')
  expect(http.put).toHaveBeenLastCalledWith(...saved('usage', false))
  expect(record).toHaveBeenLastCalledWith(organizationId, false, false)
  expect(recordingSwitch().hasAttribute('disabled')).toBe(true)
  expect(signupSwitch().hasAttribute('disabled')).toBe(true)
  expect(getByRole(host, 'switch', { name: reports }).hasAttribute('disabled')).toBe(true)
  expect(recordingSwitch().getAttribute('aria-checked')).toBe('false')
  expect(usageSwitch().getAttribute('aria-checked')).toBe('false')
  await click('Usage analytics', 'switch')
  expect(record).toHaveBeenLastCalledWith(organizationId, true, false)
  expect(signupSwitch().getAttribute('aria-checked')).toBe('false')
  await click(attribution, 'switch')
  expect(http.put).toHaveBeenLastCalledWith(...saved('signup', true))
  expect(signupSwitch().getAttribute('aria-checked')).toBe('true')
  expect(record).toHaveBeenLastCalledWith(organizationId, true, false)
  await click(reports, 'switch')
  expect(record).toHaveBeenLastCalledWith(organizationId, true, true)
})
it('keeps reporting off when a fresh denial arrives during a failed withdrawal', async () => {
  await mount()
  await click('Private project name')
  const sent = http.post.mock.calls.length

  const withdrawal = Promise.withResolvers<never>()
  http.put.mockReturnValueOnce(withdrawal.promise)
  await click('Usage analytics', 'switch')
  expect(http.put).toHaveBeenLastCalledWith(...saved('usage', false))
  http.get.mockResolvedValueOnce({ data: { allowed: false, usage: false, enabledFrom: null } })
  await act(async () => {
    await client.invalidateQueries()
    await pause()
  })
  await act(async () => withdrawal.reject(new Error('network unavailable')))
  await click('Open private box', 'link')

  expect(http.post).toHaveBeenCalledTimes(sent)
})
it('skips failed preference reads', async () => {
  await mount()
  expect(http.post).toHaveBeenCalledTimes(1)
  http.get.mockRejectedValue(Error('offline'))
  await act(async () => {
    await client.invalidateQueries()
    await pause()
  })
  await click('Private project name')
  expect(http.post).toHaveBeenCalledTimes(1)
  expect(record).toHaveBeenLastCalledWith(organizationId, false, false)
})

it('waits for a fresh read when returning to a previously allowed organization', async () => {
  await mount()
  expect(record).toHaveBeenLastCalledWith('organization', true, true)
  organizationId = 'another'
  await mount()
  record.mockClear()
  const current = Promise.withResolvers<unknown>()
  http.get.mockReturnValueOnce(current.promise)
  organizationId = 'organization'
  await mount()
  expect(record).toHaveBeenLastCalledWith('organization', false, false)
  await act(async () => {
    current.resolve({
      data: { allowed: null, recording: true, usage: true, recordingEnabled: false, enabledFrom: null },
    })
    await pause()
  })
  expect(record).not.toHaveBeenCalledWith('organization', true, expect.anything())
})

it('cannot authorize recording from a late account save while the new organization is pending', async () => {
  await mount()
  expect(record).toHaveBeenLastCalledWith('organization', true, true)
  organizationId = 'another'
  await mount()
  const save = Promise.withResolvers<unknown>()
  http.put.mockReturnValueOnce(save.promise)
  await click(reports, 'switch')
  expect(http.put).toHaveBeenCalledWith(...saved('reports', false))

  record.mockClear()
  organizationId = 'organization'
  window.history.replaceState(null, '', '/?utm_source=docs')
  captureSignupEntry()
  const scopedRead = Promise.withResolvers<unknown>()
  http.get.mockReturnValue(scopedRead.promise)
  await mount()
  await act(async () => {
    save.resolve({
      data: {
        allowed: null,
        recording: true,
        reports: false,
        signup: true,
        version: analyticsNoticeVersion,
        decidedAt: null,
      },
    })
    await pause()
  })
  expect(http.get).toHaveBeenCalledTimes(4)
  expect(claims()).toHaveLength(0)
  expect(record).not.toHaveBeenCalledWith('organization', true, expect.anything())
  await act(async () => {
    scopedRead.resolve({
      data: {
        allowed: null,
        recording: true,
        usage: true,
        recordingEnabled: false,
        signup: true,
        signupEnabled: true,
        enabledFrom: null,
      },
    })
    await pause()
  })
  expect(record).not.toHaveBeenCalledWith('organization', true, expect.anything())
  expect(claims()).toHaveLength(1)
})

it('cannot restart from a stale recording decision after withdrawal and an A → B → A switch', async () => {
  await mount()
  const stale = Promise.withResolvers<unknown>()
  http.get.mockReturnValueOnce(stale.promise)
  await act(async () => {
    void client.invalidateQueries()
    await pause()
  })
  await click('Session recordings', 'switch')
  expect(record).toHaveBeenLastCalledWith(organizationId, false, true)
  record.mockClear()
  organizationId = 'another'
  await mount()
  organizationId = 'organization'
  await mount()
  await act(async () => {
    stale.resolve({ data: { allowed: null, recording: true, usage: true, recordingEnabled: true, enabledFrom: null } })
    await pause()
  })
  expect(record).not.toHaveBeenCalledWith(expect.anything(), true, expect.anything())
  expect(recordingSwitch().getAttribute('aria-checked')).toBe('false')
})

it('keeps the confirmed choice when a withdrawal fails and allows a retry', async () => {
  await mount()
  const alreadySent = http.post.mock.calls.length
  http.put.mockRejectedValueOnce(new Error('network unavailable'))
  await click('Usage analytics', 'switch')
  expect(getByRole(host, 'alert').textContent).toContain('Could not confirm your preference')
  await click('Private project name')
  expect(http.post).toHaveBeenCalledTimes(alreadySent + 1)
  expect(usageSwitch().getAttribute('aria-checked')).toBe('true')
  await click('Usage analytics', 'switch')
  expect(usageSwitch().getAttribute('aria-checked')).toBe('false')
  expect(queryByRole(host, 'alert')).toBeNull()
})

it('collects until withdrawal succeeds and stops across cached organizations on acknowledgement', async () => {
  await mount()
  http.post.mockClear()

  const withdrawal = Promise.withResolvers<void>()
  http.put.mockImplementationOnce(async () => {
    await withdrawal.promise
    allowed = false
    return { data: { allowed, version: analyticsNoticeVersion, decidedAt: new Date().toISOString() } }
  })
  await click('Usage analytics', 'switch')
  await click('Private project name')
  expect(http.post).toHaveBeenCalledTimes(1)

  organizationId = 'other-org'
  await mount()
  const beforeWithdrawal = http.post.mock.calls.length

  // Hold a GET started before the acknowledged withdrawal.
  const oldRead = Promise.withResolvers<void>()
  http.get.mockImplementationOnce(async () => {
    await oldRead.promise
    return { data: { allowed: null, usage: true, enabledFrom: null } }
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
  expect(usageSwitch().getAttribute('aria-checked')).toBe('false')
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
  expect(usageSwitch().hasAttribute('disabled')).toBe(true)
  await click('Refresh')
  expect(queryByRole(host, 'alert')).toBeNull()
  expect(usageSwitch().getAttribute('aria-checked')).toBe('false')
  expect(http.post).not.toHaveBeenCalled()
})

it('queues the destination pageview during a navigation burst and preserves its occurrence time', async () => {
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
  await mount()
  http.post.mockClear()
  const slow = Promise.withResolvers<void>()
  http.post.mockReturnValue(slow.promise)
  await click('Private project name')
  await click('Open private box', 'link')
  if (change === 'withdrawal') {
    await click('Usage analytics', 'switch')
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

it('sends a pending signup source once after a fresh signup decision with replay and reports off', async () => {
  recording = false
  shareReports = false
  window.history.replaceState(null, '', '/#bl_referrer=t.co')
  captureSignupEntry()
  const pending = Promise.withResolvers<unknown>()
  http.get.mockReturnValueOnce(pending.promise)
  await mount()
  expect(claims()).toHaveLength(0)
  await act(async () => {
    pending.resolve({
      data: {
        allowed: null,
        recording: false,
        reports: false,
        signup: true,
        usage: true,
        recordingEnabled: false,
        reportsEnabled: false,
        signupEnabled: true,
        enabledFrom: null,
      },
    })
    await pause()
  })
  expect(http.put).not.toHaveBeenCalled()
  expect(record).toHaveBeenLastCalledWith(organizationId, false, false)
  expect(claims()).toHaveLength(1)
  await click(reports, 'switch')
  await click(reports, 'switch')
  expect(claims()).toHaveLength(1)
  expect(claims()[0][1]).toMatchObject({ source: 't.co', kind: 'referrer' })
})

it.each(['member', 'creator', 'missing decision'])('keeps signup attribution off for %s denial', async (reason) => {
  window.history.replaceState(null, '', '/?utm_source=docs')
  captureSignupEntry()
  signup = reason !== 'member'
  if (reason !== 'member')
    http.get.mockResolvedValueOnce({
      data: {
        allowed: true,
        recording: true,
        reports: true,
        usage: true,
        recordingEnabled: true,
        enabledFrom: new Date().toISOString(),
        reportsEnabled: true,
        signup: true,
        ...(reason === 'creator' && { signupEnabled: false }),
      },
    })
  await mount()
  expect(record).toHaveBeenLastCalledWith(organizationId, true, true)
  expect(claims()).toHaveLength(0)
})

it('waits for usage consent before sending Quickstart assignment at the original entry time', async () => {
  vi.stubEnv('VITE_QUICKSTART_USE_CASES', 'true')
  const grant = Promise.withResolvers<{ data: { usage: boolean } }>()
  http.get.mockReturnValueOnce(grant.promise)
  await mount('/dashboard/quickstart')
  expect(http.post).not.toHaveBeenCalled()
  await act(async () => {
    grant.resolve({ data: { usage: true } })
    await pause()
  })
  const events = http.post.mock.calls.map(([, body]) => body)
  expect(events).toEqual([
    expect.objectContaining({ event: '$pageview' }),
    expect.objectContaining({ action: 'quickstart_use_cases_entered', occurredAt: events[0].occurredAt }),
  ])
  expect(JSON.stringify(events)).not.toContain('person')
})

it('skips Quickstart assignment when the organization has disabled analytics', async () => {
  vi.stubEnv('VITE_QUICKSTART_USE_CASES', 'true')
  creatorOff = true
  await mount('/dashboard/quickstart')
  expect(http.post).not.toHaveBeenCalled()
})

it('sends one onboarding event per tagged Quickstart interaction', async () => {
  vi.stubEnv('VITE_QUICKSTART_USE_CASES', 'false')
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

it('links the website HubSpot visitor once when signup attribution is on', async () => {
  handedOver()
  await mount()
  expect(host.textContent).toContain('also sends your account email to HubSpot')
  expect(hubspotLinks()).toEqual([
    ['/analytics/organizations/organization/hubspot-signup', { hutk }, { timeout: 5000 }],
  ])
  await act(async () => root.unmount())
  root = createRoot(host)
  await mount()
  expect(hubspotLinks()).toHaveLength(1)
})

it.each([
  ['the member', () => (signup = false)],
  ['the organization creator', () => (creatorOff = true)],
])('drops the website HubSpot visitor when %s turned signup attribution off', async (_who, refuse) => {
  refuse()
  handedOver()
  await mount()
  expect(hubspotLinks()).toEqual([])
  expect(takeWebsiteHubspotVisitor('person', true)).toBeUndefined()
})

it.each(['Usage analytics', attribution])('drops the held HubSpot visitor when %s is saved off', async (setting) => {
  handedOver()
  // Without a scoped decision the visitor stays pending, and no later read can settle it.
  http.get.mockResolvedValueOnce({ data: { allowed: null, recording: true, reports: true, signup: true, usage: true } })
  await mount()
  http.get.mockRejectedValue(new Error('offline'))
  await click(setting, 'switch')
  expect(http.put).toHaveBeenCalledTimes(1)
  expect(hubspotLinks()).toEqual([])
  expect(takeWebsiteHubspotVisitor('person', true)).toBeUndefined()
})
