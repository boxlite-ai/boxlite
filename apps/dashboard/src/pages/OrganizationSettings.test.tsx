// @vitest-environment jsdom
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BoxliteError } from '@/api/errors'
import type { OrganizationTag } from '@/billing-api'
import { keepPreviousData, QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { fireEvent, screen } from '@testing-library/dom'
import { AxiosError } from 'axios'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter, useLocation, useNavigate } from 'react-router-dom'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import OrganizationMembers from './OrganizationMembers'
import OrganizationSettings from './OrganizationSettings'
import Webhooks from './Webhooks'

const mocks = vi.hoisted(() => ({
  copyToClipboard: vi.fn(async () => true),
  api: {
    axiosInstance: { patch: vi.fn() },
    getOrganizationReferralCount: vi.fn<(organizationId: string, signal: AbortSignal) => Promise<number>>(),
    billingApi: {
      getOrganizationTag:
        vi.fn<(organizationId: string, tag: string, signal: AbortSignal) => Promise<OrganizationTag | null>>(),
      getOrganizationReferralCode: vi.fn<(organizationId: string, signal: AbortSignal) => Promise<string>>(),
    },
    organizationsApi: { listOrganizationInvitations: vi.fn(async () => ({ data: [] })) },
    getWebhookMessages: vi.fn(),
    webhooksApi: {
      getWebhookCallback: vi.fn(),
      saveWebhookCallback: vi.fn(),
      testWebhookCallback: vi.fn(),
      getWebhookCallbackTest: vi.fn(),
      getWebhookSigningSecret: vi.fn(),
      deleteWebhookCallback: vi.fn(),
    },
  },
  config: { billingApiUrl: '', webhooksEnabled: true as boolean | undefined },
  organizations: { refreshOrganizations: vi.fn(async () => undefined) },
  selection: {
    selectedOrganization: { id: 'org-1', name: 'Acme' },
    organizationMembers: [{ userId: 'user-1', email: 'owner@example.com', role: 'owner', isDefaultForUser: true }],
    refreshOrganizationMembers: async () => [],
    authenticatedUserOrganizationMember: { userId: 'user-1', role: 'owner' },
    organizationMembersStatus: 'ready',
  },
  auth: { user: { profile: { sub: 'user-1' } }, signinRedirect: vi.fn() },
}))

vi.mock('@/hooks/useApi', () => ({ useApi: () => mocks.api }))
vi.mock('@/hooks/useConfig', () => ({ useConfig: () => mocks.config }))
vi.mock('@/hooks/useOrganizations', () => ({ useOrganizations: () => mocks.organizations }))
vi.mock('@/hooks/useSelectedOrganization', () => ({ useSelectedOrganization: () => mocks.selection }))
vi.mock('react-oidc-context', () => ({ useAuth: () => mocks.auth }))
vi.mock('usehooks-ts', () => ({ useCopyToClipboard: () => [false, mocks.copyToClipboard] }))
vi.mock('sonner', () => ({ toast: { success: vi.fn(), error: vi.fn() } }))
vi.mock('@/components/Banner', () => ({ BannerStack: () => null }))

function Navigation() {
  const location = useLocation()
  const navigate = useNavigate()
  return (
    <>
      <output>
        {location.pathname}
        {location.search}
      </output>
      <button onClick={() => navigate(-1)}>Back</button>
    </>
  )
}

function referralLinkInput() {
  return document.querySelector<HTMLInputElement>('input[aria-label="Referral Link"]')
}

function ambassador(organizationId: string, tagInfo: Record<string, unknown> = {}): OrganizationTag {
  return { organizationId, tag: 'ambassador', tagInfo, visibleToUser: true }
}

function billingError(status: number) {
  const cause = Object.assign(new AxiosError('Request failed'), { response: { status } })
  return new BoxliteError('Request failed', { cause })
}

describe('Organization settings', () => {
  let root: Root | null = null
  let queryClient: QueryClient

  beforeAll(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    window.matchMedia = () =>
      ({ matches: false, addEventListener: () => undefined, removeEventListener: () => undefined }) as never
  })

  beforeEach(() => {
    mocks.selection.authenticatedUserOrganizationMember.role = 'owner'
    mocks.selection.organizationMembersStatus = 'ready'
    mocks.selection.selectedOrganization = { id: 'org-1', name: 'Acme' }
    mocks.config.billingApiUrl = ''
    mocks.config.webhooksEnabled = true
    mocks.api.getOrganizationReferralCount.mockReset().mockResolvedValue(0)
    mocks.api.billingApi.getOrganizationTag.mockReset().mockImplementation(async (id) => ambassador(id))
    mocks.api.billingApi.getOrganizationReferralCode.mockReset()
    mocks.api.getWebhookMessages.mockReset().mockResolvedValue([])
    Object.values(mocks.api.webhooksApi).forEach((mock) => mock.mockReset())
    mocks.api.webhooksApi.getWebhookCallback.mockResolvedValue({ data: { status: 'unconfigured', url: null } })
    queryClient = new QueryClient({ defaultOptions: { queries: { placeholderData: keepPreviousData } } })
  })

  afterEach(() => {
    act(() => root?.unmount())
    root = null
    queryClient.clear()
    vi.useRealTimers()
    document.body.innerHTML = ''
    vi.restoreAllMocks()
    vi.unstubAllGlobals()
    vi.clearAllMocks()
  })

  async function renderPage(path = '/dashboard/settings', content = <OrganizationSettings />) {
    if (!root) {
      const host = document.createElement('div')
      document.body.appendChild(host)
      root = createRoot(host)
    }
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={[path]}>
            {content}
            <Navigation />
          </MemoryRouter>
        </QueryClientProvider>,
      )
    })
  }

  it('offers an in-place callback editor without a portal link', async () => {
    await renderPage('/dashboard/webhooks', <Webhooks />)
    expect(document.querySelector('h1')?.textContent).toBe('Webhooks')
    expect(document.body.textContent).not.toContain('Open Svix Portal')
    expect(mocks.api.getWebhookMessages).not.toHaveBeenCalled()
    await vi.waitFor(() => expect(document.querySelector('input[type="url"]')).not.toBeNull())
  })

  it.each([false, undefined])('hides callback settings when webhooksEnabled is %s', async (enabled) => {
    mocks.config.webhooksEnabled = enabled
    await renderPage('/dashboard/webhooks', <Webhooks />)
    expect(document.querySelector('[aria-labelledby="webhook"]')).toBeNull()
    expect(mocks.api.webhooksApi.getWebhookCallback).not.toHaveBeenCalled()
    expect(mocks.api.getWebhookMessages).not.toHaveBeenCalled()
  })

  it.each([
    ['member', 'ready'],
    ['owner', 'loading'],
    ['owner', 'error'],
  ])('hides Webhook settings for a %s with membership %s', async (role, status) => {
    mocks.selection.authenticatedUserOrganizationMember.role = role
    mocks.selection.organizationMembersStatus = status
    await renderPage('/dashboard/webhooks', <Webhooks />)
    expect(document.querySelector('[aria-labelledby="webhook"]')).toBeNull()
    expect(mocks.api.webhooksApi.getWebhookCallback).not.toHaveBeenCalled()
    expect(mocks.api.getWebhookMessages).not.toHaveBeenCalled()
  })

  const webhook = mocks.api.webhooksApi
  const initial = { status: 'active', url: 'https://hooks.example.com/first', revision: 1 }
  function callbackButton(text: string) {
    const button = Array.from(document.querySelectorAll<HTMLButtonElement>('[aria-labelledby="webhook"] button')).find(
      (b) => (b.getAttribute('aria-label') ?? b.textContent) === text,
    )
    if (!button) throw Error('Missing callback button ' + text)
    return button
  }
  async function clickCallback(text: string) {
    await act(async () => callbackButton(text).click())
  }
  async function advanceDelivery(ms: number) {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(ms)
    })
  }
  async function sendTest() {
    vi.useFakeTimers()
    await clickCallback('Test')
  }
  function testSpinner() {
    return document.querySelector('[aria-labelledby="webhook"] svg[aria-label="Testing callback"]')
  }
  async function editAddress(url: string) {
    const input = document.querySelector<HTMLInputElement>('#webhook-url')
    const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set
    if (!input || !setValue) throw new Error('Missing callback URL input')
    await act(async () => {
      setValue.call(input, url)
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
  }
  async function openCallbacks() {
    await renderPage('/dashboard/webhooks', <Webhooks />)
    await vi.waitFor(() => expect(document.querySelector('#webhook-url')).not.toBeNull())
  }

  it('shows the latest messages below the signing secret and refreshes without sending a test', async () => {
    webhook.getWebhookCallback.mockResolvedValue({ data: initial })
    const messages = Array.from({ length: 10 }, (_, i) => ({
      id: 'msg_' + i,
      timestamp: '2026-12-12T08:30:05.000Z',
      status: i ? 'success' : 'failed',
      eventType: 'box.state.updated',
      resourceId: 'testbox' + i,
      oldState: 'started',
      newState: 'stopping',
    }))
    mocks.api.getWebhookMessages.mockResolvedValueOnce(messages)
    await openCallbacks()
    const history = () => document.querySelector('[aria-labelledby="recent-messages"]')
    await vi.waitFor(() => expect(history()?.textContent).toContain('testbox9'))
    expect(mocks.api.getWebhookMessages).toHaveBeenCalledWith('org-1', expect.any(AbortSignal))
    expect(document.body.textContent).toMatch(/Signing secret.*Recent messages/s)
    expect(history()?.textContent).toContain('started → stopping')
    expect(history()?.textContent).toContain('Failed')
    expect(history()?.textContent).toContain('Success')
    await clickCallback('Refresh messages')
    await vi.waitFor(() => expect(history()?.textContent).toContain('No messages yet'))
    expect(webhook.testWebhookCallback).not.toHaveBeenCalled()
  })

  it('filters recent messages locally and lets an owner inspect and copy the failed delivery IDs', async () => {
    webhook.getWebhookCallback.mockResolvedValue({ data: initial })
    const event = { timestamp: '2026-12-12T08:30:05.000Z', eventType: 'box.state.updated', resourceId: 'box_42' }
    mocks.api.getWebhookMessages.mockResolvedValueOnce([
      { ...event, id: 'msg_sent', status: 'success' },
      { ...event, id: 'msg_failed', status: 'failed' },
      { ...event, id: 'msg_waiting', status: 'pending' },
    ])
    const writeText = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('navigator', { clipboard: { writeText } })
    await openCallbacks()
    const history = await vi.waitFor(() => {
      const section = document.querySelector('[aria-labelledby="recent-messages"]')
      if (!section?.textContent?.includes('box_42')) throw Error('Missing recent Box messages')
      return section
    })
    expect(document.body.textContent).toContain('Configured')
    expect(history.querySelectorAll('summary')).toHaveLength(3)
    await clickCallback('Failed (1)')
    expect(history.querySelectorAll('summary')).toHaveLength(1)
    const details = history.querySelector('details')
    const summary = details?.querySelector('summary')
    if (!details || !summary) throw Error('Missing failed delivery details')
    await act(async () => summary.click())
    expect(details.open).toBe(true)
    expect(details.textContent).toContain('msg_failed')
    await clickCallback('Copy message ID')
    await clickCallback('Copy resource ID')
    expect(writeText.mock.calls).toEqual([['msg_failed'], ['box_42']])
    await clickCallback('All (3)')
    expect(history.querySelectorAll('summary')).toHaveLength(3)
    expect(mocks.api.getWebhookMessages).toHaveBeenCalledTimes(1)
    expect(webhook.testWebhookCallback).not.toHaveBeenCalled()
  })

  it('distinguishes a signed test without a resource from an empty failed filter', async () => {
    webhook.getWebhookCallback.mockResolvedValue({ data: initial })
    mocks.api.getWebhookMessages.mockResolvedValue([
      { id: 'msg_ping', timestamp: '2026-12-12T08:30:05.000Z', status: 'success', eventType: 'svix.ping' },
    ])
    await openCallbacks()
    await vi.waitFor(() => expect(document.body.textContent).toContain('svix.ping'))
    expect(document.querySelector('summary')?.textContent).toContain('Test')
    expect(document.querySelector('[aria-label="Copy resource ID"]')).toBeNull()
    await clickCallback('Failed (0)')
    expect(document.body.textContent).toContain('No failed messages')
    expect(document.querySelector('summary')).toBeNull()
    await clickCallback('All (1)')
    expect(document.querySelector('summary')?.textContent).toContain('svix.ping')
  })

  it('keeps the callback usable when history fails and clears messages on organization changes', async () => {
    webhook.getWebhookCallback.mockResolvedValue({ data: initial })
    mocks.api.getWebhookMessages
      .mockRejectedValueOnce(new Error('Unavailable'))
      .mockResolvedValueOnce([
        { id: 'msg_previous', timestamp: '2026-12-12T08:30:05.000Z', status: 'pending', eventType: 'svix.ping' },
      ])
    await openCallbacks()
    await vi.waitFor(() => expect(document.body.textContent).toContain('Could not load messages'))
    expect(callbackButton('Test').disabled).toBe(false)
    expect(document.querySelector<HTMLInputElement>('#webhook-url')?.disabled).toBe(false)
    await clickCallback('Refresh messages')
    await vi.waitFor(() => expect(document.body.textContent).toContain('svix.ping'))
    mocks.selection.selectedOrganization = { id: 'org-2', name: 'Next' }
    await openCallbacks()
    expect(document.body.textContent).not.toContain('svix.ping')
    expect(mocks.api.getWebhookMessages).toHaveBeenLastCalledWith('org-2', expect.any(AbortSignal))
  })

  it('labels the saved callback actions Test and Save', async () => {
    webhook.getWebhookCallback.mockResolvedValue({ data: initial })
    await openCallbacks()
    const actions = document.querySelectorAll('[aria-labelledby="webhook"] form button')
    expect([...actions].map((button) => button.textContent)).toEqual(['Test', '', 'Save'])
  })

  it.each([
    [10_000, undefined],
    [13_000, 13],
  ] as const)('blocks a second webhook test for %i ms after a 429', async (delay, retryAfterSeconds) => {
    webhook.getWebhookCallback.mockResolvedValue({ data: initial })
    webhook.testWebhookCallback
      .mockRejectedValueOnce(new BoxliteError('Limited', { statusCode: 429, retryAfterSeconds }))
      .mockResolvedValueOnce({ data: { testId: 'retry', status: 'success', httpStatus: 204 } })
    await openCallbacks()
    await sendTest()
    expect(testSpinner()).toBeNull()
    expect(callbackButton('Show').disabled).toBe(false)
    expect(callbackButton('Remove callback').disabled).toBe(false)
    await advanceDelivery(delay - 1)
    await clickCallback('Test')
    expect(webhook.testWebhookCallback).toHaveBeenCalledOnce()
    expect(callbackButton('Test').disabled).toBe(true)
    expect(webhook.getWebhookCallbackTest).not.toHaveBeenCalled()
    await advanceDelivery(1)
    expect(callbackButton('Test').disabled).toBe(false)
    expect(webhook.testWebhookCallback).toHaveBeenCalledOnce()
    await clickCallback('Test')
    expect(webhook.testWebhookCallback).toHaveBeenCalledTimes(2)
    expect(document.body.textContent).toContain('Test delivered · HTTP 204')
  })

  it('keeps the spinner beside Test from submission through pending checks and prevents duplicate sends', async () => {
    const sending = Promise.withResolvers<unknown>()
    webhook.getWebhookCallback.mockResolvedValue({ data: initial })
    webhook.testWebhookCallback.mockReturnValue(sending.promise)
    webhook.getWebhookCallbackTest
      .mockResolvedValueOnce({ data: { status: 'pending' } })
      .mockResolvedValue({ data: { status: 'success', httpStatus: 204 } })
    await openCallbacks()
    await sendTest()
    const spinner = testSpinner()
    expect(spinner).not.toBeNull()
    const button = callbackButton('Test')
    expect(button.nextElementSibling).toBe(spinner)
    expect(button.disabled).toBe(true)
    await act(async () => sending.resolve({ data: { testId: 'delivery', status: 'pending' } }))
    await advanceDelivery(1000)
    expect(testSpinner()).toBe(spinner)
    await advanceDelivery(600)
    expect(testSpinner()).toBe(spinner)
    expect(document.body.textContent).not.toContain('Delivery confirmation pending.')
    await clickCallback('Test')
    expect(webhook.testWebhookCallback).toHaveBeenCalledTimes(1)
    await advanceDelivery(1500)
    expect(testSpinner()).toBeNull()
    expect(button.disabled).toBe(false)
    expect(document.body.textContent).toContain('Test delivered · HTTP 204')
    expect(mocks.api.getWebhookMessages).toHaveBeenCalledTimes(2)
  })

  it('saves and replaces a single callback and tests only the saved address', async () => {
    const open = vi.spyOn(window, 'open')
    const next = 'https://hooks.example.com/replacement'
    webhook.saveWebhookCallback
      .mockResolvedValueOnce({ data: initial })
      .mockResolvedValueOnce({ data: { ...initial, url: next, revision: 2 } })
    webhook.testWebhookCallback.mockResolvedValue({ data: { testId: 'delivery', status: 'pending' } })
    webhook.getWebhookCallbackTest.mockResolvedValue({ data: { status: 'success', httpStatus: 204, durationMs: 21 } })
    await openCallbacks()
    expect(callbackButton('Save').disabled).toBe(true)
    await editAddress(initial.url)
    await clickCallback('Save')
    expect(webhook.saveWebhookCallback).toHaveBeenCalledWith('org-1', { url: initial.url })
    await vi.waitFor(() => expect(callbackButton('Test').disabled).toBe(false))
    await editAddress(next)
    expect(callbackButton('Test').disabled).toBe(true)
    await clickCallback('Save')
    await vi.waitFor(() => expect(callbackButton('Test').disabled).toBe(false))
    expect(webhook.saveWebhookCallback).toHaveBeenLastCalledWith('org-1', { url: next })
    expect(document.querySelectorAll('#webhook-url')).toHaveLength(1)
    await sendTest()
    await advanceDelivery(1499)
    expect(webhook.getWebhookCallbackTest).not.toHaveBeenCalled()
    await advanceDelivery(10)
    expect(document.body.textContent).toContain('Test delivered · HTTP 204 · 21 ms')
    expect(webhook.testWebhookCallback).toHaveBeenCalledWith('org-1', undefined, { timeout: 30_000 })
    expect(webhook.getWebhookCallbackTest).toHaveBeenCalledWith('org-1', 'delivery', undefined, expect.anything())
    expect(open).not.toHaveBeenCalled()
  })

  it('reports an unsuccessful delivery even when the send request was accepted', async () => {
    webhook.getWebhookCallback.mockResolvedValue({ data: initial })
    webhook.testWebhookCallback.mockResolvedValue({ data: { testId: 'test', status: 'pending' } })
    webhook.getWebhookCallbackTest.mockResolvedValue({ data: { status: 'failed', httpStatus: 502 } })
    await openCallbacks()
    await sendTest()
    await advanceDelivery(1510)
    expect(document.body.textContent).toContain('Test delivery failed · HTTP 502')
    expect(testSpinner()).toBeNull()
  })

  it('recovers from repeated 503s within the polling window without sending another callback', async () => {
    webhook.getWebhookCallback.mockResolvedValue({ data: initial })
    webhook.testWebhookCallback.mockResolvedValue({ data: { testId: 'delivery', status: 'pending' } })
    webhook.getWebhookCallbackTest.mockRejectedValue(new BoxliteError('Unavailable', { statusCode: 503 }))
    await openCallbacks()
    await sendTest()
    await advanceDelivery(20_000)
    expect(testSpinner()).not.toBeNull()
    webhook.getWebhookCallbackTest
      .mockResolvedValueOnce({ data: { status: 'pending' } })
      .mockResolvedValue({ data: { status: 'success', httpStatus: 204, durationMs: 1250 } })
    await advanceDelivery(4000)
    expect(document.body.textContent).toContain('Test delivered · HTTP 204 · 1250 ms')
    expect(testSpinner()).toBeNull()
    expect(webhook.testWebhookCallback).toHaveBeenCalledTimes(1)
    expect(webhook.getWebhookCallbackTest.mock.calls.every((args) => args[1] === 'delivery')).toBe(true)
  })

  it('stops automatic checks after 30 seconds and lets the owner check the same test again', async () => {
    webhook.getWebhookCallback.mockResolvedValue({ data: initial })
    webhook.testWebhookCallback.mockResolvedValue({ data: { testId: 'delivery', status: 'pending' } })
    webhook.getWebhookCallbackTest.mockRejectedValue(new BoxliteError('Unavailable', { statusCode: 503 }))
    await openCallbacks()
    await sendTest()
    await advanceDelivery(28_600)
    expect(document.body.textContent).not.toContain('Check again')
    await advanceDelivery(1500)
    expect(document.body.textContent).toContain('Delivery confirmation timed out.')
    expect(testSpinner()).toBeNull()
    const reads = webhook.getWebhookCallbackTest.mock.calls.length
    expect(reads).toBeGreaterThan(4)
    await advanceDelivery(5000)
    expect(webhook.getWebhookCallbackTest).toHaveBeenCalledTimes(reads)
    const recheck = Promise.withResolvers<unknown>()
    webhook.getWebhookCallbackTest.mockReturnValue(recheck.promise)
    await clickCallback('Check again')
    await advanceDelivery(10)
    expect(testSpinner()).not.toBeNull()
    expect(document.body.textContent).not.toContain('timed out')
    recheck.resolve({ data: { status: 'success', httpStatus: 204 } })
    await advanceDelivery(10)
    expect(testSpinner()).toBeNull()
    expect(document.body.textContent).toContain('Test delivered · HTTP 204')
    expect(webhook.getWebhookCallbackTest).toHaveBeenLastCalledWith('org-1', 'delivery', undefined, expect.anything())
    expect(webhook.testWebhookCallback).toHaveBeenCalledTimes(1)
  })

  it.each(['pending', 'stalled'])('times out a %s lookup without declaring the callback failed', async (state) => {
    webhook.getWebhookCallback.mockResolvedValue({ data: initial })
    webhook.testWebhookCallback.mockResolvedValue({ data: { testId: 'test', status: 'pending' } })
    if (state === 'pending') webhook.getWebhookCallbackTest.mockResolvedValue({ data: { status: 'pending' } })
    else webhook.getWebhookCallbackTest.mockReturnValue(new Promise(() => {}))
    await openCallbacks()
    await sendTest()
    await advanceDelivery(30_100)
    expect(document.body.textContent).toContain('Delivery confirmation timed out.')
    expect(document.body.textContent).not.toContain('Test delivery failed')
    expect(testSpinner()).toBeNull()
    expect(callbackButton('Check again').disabled).toBe(false)
    expect(webhook.testWebhookCallback).toHaveBeenCalledTimes(1)
  })

  it('stops the spinner and reports a failed test submission', async () => {
    webhook.getWebhookCallback.mockResolvedValue({ data: initial })
    webhook.testWebhookCallback.mockRejectedValue(new BoxliteError('Unavailable', { statusCode: 503 }))
    await openCallbacks()
    await sendTest()
    expect(document.body.textContent).toContain('Failed to send test.')
    expect(testSpinner()).toBeNull()
    expect(webhook.getWebhookCallbackTest).not.toHaveBeenCalled()
  })

  it.each([
    [403, 'You no longer have access to manage webhooks.'],
    [404, 'This test is no longer available.'],
  ] as const)('stops polling and explains a %s result without resending', async (statusCode, message) => {
    webhook.getWebhookCallback.mockResolvedValue({ data: initial })
    webhook.testWebhookCallback.mockResolvedValue({ data: { testId: 'delivery', status: 'pending' } })
    webhook.getWebhookCallbackTest.mockRejectedValue(new BoxliteError('Unavailable', { statusCode }))
    await openCallbacks()
    await sendTest()
    await advanceDelivery(5000)
    expect(document.body.textContent).toContain(message)
    expect(webhook.getWebhookCallbackTest).toHaveBeenCalledTimes(1)
    expect(webhook.testWebhookCallback).toHaveBeenCalledTimes(1)
    expect(document.body.textContent).not.toContain('Check again')
  })

  it('distinguishes a pending edit from the last confirmed address', async () => {
    webhook.getWebhookCallback.mockResolvedValue({
      data: { ...initial, status: 'pending', appliedUrl: 'https://hooks.example.com/confirmed' },
    })
    await openCallbacks()
    expect(document.body.textContent).toContain('Syncing callback')
    expect(document.body.textContent).toContain('https://hooks.example.com/confirmed')
    expect(document.querySelector('[aria-labelledby="webhook"] form')?.textContent).not.toContain('Test')
    expect(callbackButton('Save').disabled).toBe(true)
  })

  it('allows retrying a failed save without editing the URL', async () => {
    webhook.getWebhookCallback.mockResolvedValue({ data: { ...initial, status: 'failed' } })
    webhook.saveWebhookCallback.mockResolvedValue({ data: initial })
    await openCallbacks()
    await clickCallback('Save')
    await vi.waitFor(() => expect(callbackButton('Test').disabled).toBe(false))
    expect(webhook.saveWebhookCallback).toHaveBeenCalledWith('org-1', { url: initial.url })
  })

  it('places the remove icon beside Save and lets the owner cancel without saving', async () => {
    webhook.getWebhookCallback.mockResolvedValue({ data: initial })
    await openCallbacks()
    const remove = callbackButton('Remove callback')
    expect(remove.nextElementSibling).toBe(callbackButton('Save'))
    expect(remove.querySelector('svg')).not.toBeNull()
    expect(remove.textContent).toBe('')
    expect(remove.type).toBe('button')
    await clickCallback('Remove callback')
    await clickCallback('Cancel')
    expect(document.body.textContent).not.toContain('Confirm removal')
    expect(webhook.deleteWebhookCallback).not.toHaveBeenCalled()
    expect(webhook.saveWebhookCallback).not.toHaveBeenCalled()
    await editAddress('https://hooks.example.com/edited')
    expect(callbackButton('Remove callback').disabled).toBe(true)
  })

  it('reveals the signing secret only on demand and requires confirmation to remove', async () => {
    webhook.getWebhookCallback.mockResolvedValue({ data: initial })
    webhook.getWebhookSigningSecret.mockResolvedValue({ data: { key: 'whsec_test' } })
    await openCallbacks()
    expect(webhook.getWebhookSigningSecret).not.toHaveBeenCalled()
    await clickCallback('Show')
    expect(document.querySelector<HTMLInputElement>('[aria-label="Signing secret"]')?.value).toBe('whsec_test')
    await clickCallback('Hide')
    expect(document.querySelector('[aria-label="Signing secret"]')).toBeNull()
    await clickCallback('Remove callback')
    expect(webhook.deleteWebhookCallback).not.toHaveBeenCalled()
    await clickCallback('Confirm removal')
    expect(webhook.deleteWebhookCallback).toHaveBeenCalledWith('org-1')
    await vi.waitFor(() => expect(document.querySelector<HTMLInputElement>('#webhook-url')?.value).toBe(''))
    expect(document.querySelector('button[aria-label="Remove callback"]')).toBeNull()
  })

  it('discards the previous secret and address when the selected organization changes', async () => {
    webhook.getWebhookCallback.mockResolvedValueOnce({ data: initial })
    webhook.getWebhookSigningSecret.mockResolvedValue({ data: { key: 'whsec_test' } })
    await openCallbacks()
    await clickCallback('Show')
    mocks.selection.selectedOrganization = { id: 'org-2', name: 'Next' }
    await openCallbacks()
    expect(document.querySelector('[aria-label="Signing secret"]')).toBeNull()
    expect(document.querySelector<HTMLInputElement>('#webhook-url')?.value).toBe('')
  })

  it('leaves conflicting subscriptions untouched', async () => {
    webhook.getWebhookCallback.mockResolvedValue({ data: { status: 'conflict', url: null } })
    await renderPage('/dashboard/webhooks', <Webhooks />)
    await vi.waitFor(() => expect(document.body.textContent).toContain('subscriptions need review'))
    expect(document.querySelector('[aria-labelledby="webhook"] button')).toBeNull()
  })

  it.each([
    [403, 'forbidden', 'no longer have access'],
    [503, 'webhooks_disabled', 'Webhooks are disabled'],
  ] as const)('stops offering controls after access fails with %s', async (statusCode, code, message) => {
    webhook.saveWebhookCallback.mockRejectedValue(new BoxliteError('Unavailable', { statusCode, code }))
    await openCallbacks()
    await editAddress(initial.url)
    await clickCallback('Save')
    await vi.waitFor(() => expect(document.body.textContent).toContain(message))
    expect(document.querySelector('[aria-labelledby="webhook"] button')).toBeNull()
  })

  it('opens General with metadata and loads members only after choosing Members', async () => {
    await renderPage()
    expect(document.querySelector('h1')?.textContent).toBe('Organization settings')
    expect(document.title).toBe('Organization settings · BoxLite')
    expect(document.querySelector<HTMLInputElement>('#organization-name')?.value).toBe('Acme')
    expect([...document.querySelectorAll('input')].some((input) => input.value === 'org-1')).toBe(true)
    expect(mocks.api.organizationsApi.listOrganizationInvitations).not.toHaveBeenCalled()
    const tabs = [...document.querySelectorAll<HTMLButtonElement>('[role="tab"]')]
    expect(tabs.map((tab) => tab.textContent)).toEqual(['General', 'Members'])
    expect(document.querySelector('[data-analytics-preferences], [aria-labelledby="webhook"]')).toBeNull()
    expect(mocks.api.webhooksApi.getWebhookCallback).not.toHaveBeenCalled()
    expect(tabs[0].getAttribute('aria-selected')).toBe('true')
    await act(async () => tabs[1].dispatchEvent(new MouseEvent('mousedown', { bubbles: true, button: 0 })))
    expect(document.querySelector('output')?.textContent).toBe('/dashboard/settings?tab=member')
    expect(document.querySelector('tbody')?.textContent).toContain('owner@example.com')
    await act(async () =>
      [...document.querySelectorAll('button')].find((button) => button.textContent === 'Back')?.click(),
    )
    expect(document.querySelector('[role="tab"][aria-selected="true"]')?.textContent).toBe('General')
  })

  it('redirects the former CI tab to GitHub connections', async () => {
    await renderPage('/dashboard/settings?tab=ci')
    expect(document.querySelector('output')?.textContent).toBe('/dashboard/ci/connects')
  })

  it('opens Members directly from a bookmarked tab URL', async () => {
    await renderPage('/dashboard/settings?tab=member')
    expect(document.querySelector('header p')?.textContent).toBe('Acme')
    expect(document.querySelector('[role="tab"][aria-selected="true"]')?.textContent).toBe('Members')
    expect(document.querySelector('tbody')?.textContent).toContain('owner@example.com')
  })

  it('returns to General without discarding other query parameters', async () => {
    await renderPage('/dashboard/settings?tab=member&source=profile')
    const general = [...document.querySelectorAll('[role="tab"]')].find((tab) => tab.textContent === 'General')
    expect(general).toBeTruthy()
    await act(async () => general?.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, button: 0 })))
    expect(document.querySelector('output')?.textContent).toBe('/dashboard/settings?source=profile')
    expect(document.querySelector<HTMLInputElement>('#organization-name')?.value).toBe('Acme')
    expect(document.querySelector('table')).toBeNull()
  })

  it('shows Personal Project for an empty name without enabling Save', async () => {
    mocks.selection.selectedOrganization.name = ''
    await renderPage()

    expect(screen.getByText('Personal Project')).toBeTruthy()
    expect(screen.getByRole('textbox', { name: 'Organization name' })).toHaveProperty('value', 'Personal Project')
    expect(screen.getByRole('button', { name: 'Save' })).toHaveProperty('disabled', true)
  })

  it('retries only the read when a confirmed rename cannot refresh', async () => {
    mocks.organizations.refreshOrganizations.mockRejectedValueOnce(new Error('unavailable'))
    await renderPage()
    const name = screen.getByRole('textbox', { name: 'Organization name' })
    act(() => fireEvent.change(name, { target: { value: 'New organization' } }))
    await act(async () => screen.getByRole('button', { name: 'Save' }).click())
    expect(screen.getByRole('button', { name: 'Save' })).toHaveProperty('disabled', true)
    await act(async () => screen.getByRole('button', { name: 'Retry' }).click())
    expect(mocks.organizations.refreshOrganizations).toHaveBeenCalledTimes(2)
    expect(mocks.api.axiosInstance.patch).toHaveBeenCalledOnce()
  })

  it('shows a pending rename and disables editing until the request finishes', async () => {
    const rename = Promise.withResolvers<void>()
    mocks.api.axiosInstance.patch.mockReturnValueOnce(rename.promise)
    await renderPage()
    const name = screen.getByRole('textbox', { name: 'Organization name' })
    const save = screen.getByRole('button', { name: 'Save' })
    act(() => {
      fireEvent.change(name, { target: { value: '  Acme Labs  ' } })
    })
    act(() => save.click())
    expect(mocks.api.axiosInstance.patch).toHaveBeenCalledWith('/organizations/org-1/name', { name: 'Acme Labs' })
    expect(save.textContent).toBe('Saving…')
    expect(save.hasAttribute('disabled')).toBe(true)
    expect(name.hasAttribute('disabled')).toBe(true)
    await act(async () => rename.resolve())
    expect(save.textContent).toBe('Save')
    expect(name.hasAttribute('disabled')).toBe(false)
  })

  it('copies the selected organization ID from General', async () => {
    await renderPage()
    const copy = document.querySelector<HTMLButtonElement>('button[title="Copy"]')
    expect(copy).toBeTruthy()
    await act(async () => copy?.click())
    expect(mocks.copyToClipboard).toHaveBeenCalledWith('org-1')
  })

  it('separates Referrals from organization details for eligible owners', async () => {
    mocks.config.billingApiUrl = '/api/billing'
    mocks.api.billingApi.getOrganizationReferralCode.mockResolvedValueOnce('7KMNP4XZQ2')
    mocks.api.getOrganizationReferralCount.mockResolvedValueOnce(1)
    await renderPage()
    await vi.waitFor(() => expect(referralLinkInput()).not.toBeNull())
    const referrals = referralLinkInput()?.closest('section')
    expect(referrals?.querySelector('h2')?.textContent).toBe('Referrals')
    expect(referrals?.querySelector('#organization-name, [aria-label="Organization ID"]')).toBeNull()
    await vi.waitFor(() => expect(referrals?.textContent).toContain('1 organization referred across all channels.'))
  })

  it('shows and copies the complete referral link on the Console origin', async () => {
    mocks.config.billingApiUrl = 'https://billing.example.test/api/billing'
    mocks.api.getOrganizationReferralCount.mockResolvedValueOnce(12)
    mocks.api.billingApi.getOrganizationTag.mockResolvedValueOnce(
      ambassador('org-1', { ambassador: { name: 'A & 李+#' } }),
    )
    mocks.api.billingApi.getOrganizationReferralCode.mockResolvedValueOnce('7KMNP4XZQ2')

    await renderPage()

    const query = [
      'utm_medium=referral',
      'utm_campaign=ambassador-program',
      'utm_content=7kmnp4xzq2',
      'referral-code=7KMNP4XZQ2',
      'ambassador_name=A+%26+%E6%9D%8E%2B%23',
    ].join('&')
    const value = `${window.location.origin}/?${query}`
    await vi.waitFor(() => expect(referralLinkInput()?.value).toBe(value))
    expect(referralLinkInput()?.readOnly).toBe(true)
    expect(mocks.api.billingApi.getOrganizationTag).toHaveBeenCalledWith('org-1', 'ambassador', expect.any(AbortSignal))
    expect(mocks.api.billingApi.getOrganizationReferralCode).toHaveBeenCalledWith('org-1', expect.any(AbortSignal))
    expect(mocks.api.getOrganizationReferralCount).toHaveBeenCalledWith('org-1', expect.any(AbortSignal))
    await vi.waitFor(() =>
      expect(document.body.textContent).toContain('12 organizations referred across all channels.'),
    )
    const copy = document.querySelector<HTMLButtonElement>('button[aria-label="Copy Referral Link"]')
    await act(async () => copy!.click())
    expect(mocks.copyToClipboard).toHaveBeenCalledWith(value)
  })

  it.each([null, 'Alice', {}, { name: '   ' }, { name: 42 }])(
    'keeps the link without a name for incomplete ambassador data (%j)',
    async (profile) => {
      mocks.config.billingApiUrl = '/api/billing'
      mocks.api.billingApi.getOrganizationTag.mockResolvedValueOnce(ambassador('org-1', { ambassador: profile }))
      mocks.api.billingApi.getOrganizationReferralCode.mockResolvedValueOnce('7KMNP4XZQ2')
      await renderPage()
      await vi.waitFor(() => expect(referralLinkInput()?.value).toMatch(/referral-code=7KMNP4XZQ2$/))
    },
  )

  it('copies the selected channel in order and restores the default link with BoxLite', async () => {
    mocks.config.billingApiUrl = '/api/billing'
    mocks.api.billingApi.getOrganizationReferralCode.mockResolvedValueOnce('7KMNP4XZQ2')
    await renderPage()
    await vi.waitFor(() => expect(referralLinkInput()).not.toBeNull())

    const defaultLink = referralLinkInput()!.value
    const channelGroup = document.querySelector('[role="radiogroup"][aria-label="Referral channel"]')!
    const [boxlite, ...options] = [...channelGroup.querySelectorAll<HTMLButtonElement>('[role="radio"]')]
    const channels = [
      ['X', 'x'],
      ['YouTube', 'youtube'],
      ['Discord', 'discord'],
      ['LinkedIn', 'linkedin'],
      ['Threads', 'threads'],
      ['Telegram', 'telegram'],
      ['Reddit', 'reddit'],
    ]
    expect(boxlite.getAttribute('aria-label')).toBe('BoxLite')
    expect(boxlite.getAttribute('aria-checked')).toBe('true')
    expect(options.map((option) => option.getAttribute('aria-label'))).toEqual(channels.map(([label]) => label))

    for (const [index, [, platform]] of channels.entries()) {
      const option = options[index]
      await act(async () => option.click())
      const params = new URL(referralLinkInput()!.value).searchParams
      expect([...params.keys()]).toEqual(['utm_source', 'utm_medium', 'utm_campaign', 'utm_content', 'referral-code'])
      expect(params.get('utm_source')).toBe(platform)
      expect(option.getAttribute('aria-checked')).toBe('true')
    }

    const copy = document.querySelector<HTMLButtonElement>('button[aria-label="Copy Referral Link"]')!
    await act(async () => copy.click())
    expect(mocks.copyToClipboard).toHaveBeenCalledWith(referralLinkInput()!.value)
    await act(async () => boxlite.click())
    expect(boxlite.getAttribute('aria-checked')).toBe('true')
    expect(referralLinkInput()!.value).toBe(defaultLink)
  })

  it.each(['member', 'unconfigured Billing', 'loading', 'error'])('omits Referrals for %s', async (scope) => {
    if (scope !== 'unconfigured Billing') mocks.config.billingApiUrl = '/api/billing'
    if (scope === 'member') mocks.selection.authenticatedUserOrganizationMember.role = 'member'
    if (scope === 'loading' || scope === 'error') mocks.selection.organizationMembersStatus = scope

    await renderPage()

    expect(document.body.textContent).not.toContain('Referrals')
    expect(referralLinkInput()).toBeNull()
    expect(mocks.api.billingApi.getOrganizationTag).not.toHaveBeenCalled()
    expect(mocks.api.getOrganizationReferralCount).not.toHaveBeenCalled()
    expect(mocks.api.billingApi.getOrganizationReferralCode).not.toHaveBeenCalled()
  })

  it.each(['missing', 'forbidden'])('skips the referral code when the tag is %s', async (state) => {
    mocks.config.billingApiUrl = '/api/billing'
    const { getOrganizationTag, getOrganizationReferralCode } = mocks.api.billingApi
    if (state === 'missing') getOrganizationTag.mockResolvedValueOnce(null)
    else getOrganizationTag.mockRejectedValueOnce(billingError(403))

    await renderPage()
    await vi.waitFor(() => expect(queryClient.isFetching()).toBe(0))

    expect(document.body.textContent).not.toContain('Referrals')
    expect(referralLinkInput()).toBeNull()
    expect(document.body.textContent).not.toContain('Retry')
    expect(getOrganizationTag).toHaveBeenCalledOnce()
    expect(mocks.api.getOrganizationReferralCount).not.toHaveBeenCalled()
    expect(getOrganizationReferralCode).not.toHaveBeenCalled()
    expect(mocks.auth.signinRedirect).not.toHaveBeenCalled()
  })

  it('offers sign-in for an expired session without fetching a referral code', async () => {
    mocks.config.billingApiUrl = '/api/billing'
    mocks.api.billingApi.getOrganizationTag.mockRejectedValueOnce(billingError(401))
    await renderPage('/dashboard/settings?tab=general')
    await vi.waitFor(() => expect(document.body.textContent).toContain('Sign in again'))
    await act(async () => document.querySelector<HTMLButtonElement>('[role="alert"] button')?.click())
    expect(mocks.auth.signinRedirect).toHaveBeenCalledWith({ state: { returnTo: '/dashboard/settings?tab=general' } })
    expect(mocks.api.billingApi.getOrganizationReferralCode).not.toHaveBeenCalled()
  })

  it('retries an unavailable tag lookup before requesting the referral code', async () => {
    mocks.config.billingApiUrl = '/api/billing'
    mocks.api.billingApi.getOrganizationTag.mockRejectedValueOnce(billingError(503))
    mocks.api.billingApi.getOrganizationReferralCode.mockResolvedValueOnce('7KMNP4XZQ2')
    await renderPage()
    await vi.waitFor(() => expect(document.body.textContent).toContain('Retry'))
    expect(referralLinkInput()).toBeNull()
    expect(mocks.api.billingApi.getOrganizationReferralCode).not.toHaveBeenCalled()
    await act(async () => document.querySelector<HTMLButtonElement>('[role="alert"] button')?.click())
    await vi.waitFor(() => expect(referralLinkInput()?.value).toContain('referral-code=7KMNP4XZQ2'))
    expect(mocks.api.billingApi.getOrganizationTag).toHaveBeenCalledTimes(2)
  })

  it('hides the previous link until the new organization has a visible tag', async () => {
    mocks.config.billingApiUrl = '/api/billing'
    const { getOrganizationTag, getOrganizationReferralCode } = mocks.api.billingApi
    getOrganizationTag
      .mockResolvedValueOnce(ambassador('org-1', { ambassador: { name: 'Alice' } }))
      .mockImplementationOnce(() => new Promise(() => {}))
    getOrganizationReferralCode.mockResolvedValueOnce('7KMNP4XZQ2')
    await renderPage()
    await vi.waitFor(() => expect(referralLinkInput()?.value).toContain('ambassador_name=Alice'))

    mocks.selection.selectedOrganization = { id: 'org-2', name: 'Research' }
    await renderPage()
    expect(referralLinkInput()).toBeNull()
    expect(getOrganizationTag).toHaveBeenLastCalledWith('org-2', 'ambassador', expect.any(AbortSignal))
    expect(getOrganizationReferralCode).toHaveBeenCalledOnce()
  })

  it('keeps the link usable and retries a failed count without reporting a false zero', async () => {
    mocks.config.billingApiUrl = '/api/billing'
    mocks.api.billingApi.getOrganizationReferralCode.mockResolvedValueOnce('7KMNP4XZQ2')
    mocks.api.getOrganizationReferralCount.mockRejectedValueOnce(new Error('Unavailable'))
    await renderPage()
    await vi.waitFor(() => expect(document.body.textContent).toContain('Could not load referral count.'))
    expect(document.body.textContent).not.toContain('referred across all channels.')
    expect(referralLinkInput()?.value).toContain('7KMNP4XZQ2')
    await act(async () => document.querySelector<HTMLButtonElement>('[aria-label="Retry referral count"]')?.click())
    await vi.waitFor(() => expect(document.body.textContent).toContain('0 organizations referred across all channels.'))
    expect(mocks.api.billingApi.getOrganizationReferralCode).toHaveBeenCalledOnce()
  })

  it('clears the previous total while the next organization loads its own count', async () => {
    mocks.config.billingApiUrl = '/api/billing'
    mocks.api.billingApi.getOrganizationReferralCode
      .mockResolvedValueOnce('7KMNP4XZQ2')
      .mockResolvedValueOnce('ABCD2345EF')
    let finish!: (count: number) => void
    mocks.api.getOrganizationReferralCount
      .mockResolvedValueOnce(12)
      .mockImplementationOnce(() => new Promise((resolve) => (finish = resolve)))
    await renderPage()
    await vi.waitFor(() =>
      expect(document.body.textContent).toContain('12 organizations referred across all channels.'),
    )
    mocks.selection.selectedOrganization = { id: 'org-2', name: 'Research' }
    await renderPage()
    await vi.waitFor(() => expect(referralLinkInput()?.value).toContain('ABCD2345EF'))
    expect(document.body.textContent).not.toContain('referred across all channels.')
    expect(mocks.api.getOrganizationReferralCount).toHaveBeenLastCalledWith('org-2', expect.any(AbortSignal))
    await act(async () => finish(3))
    await vi.waitFor(() => expect(document.body.textContent).toContain('3 organizations referred across all channels.'))
  })

  it('retries a failed referral request without affecting the organization ID', async () => {
    mocks.config.billingApiUrl = '/api/billing'
    mocks.api.billingApi.getOrganizationReferralCode
      .mockRejectedValueOnce(new Error('Billing unavailable'))
      .mockResolvedValueOnce('7KMNP4XZQ2')

    await renderPage()

    await vi.waitFor(() => expect(document.body.textContent).toContain('Could not load referral link.'))
    expect(referralLinkInput()).toBeNull()
    expect(document.querySelector<HTMLInputElement>('input[aria-label="Organization ID"]')?.value).toBe('org-1')
    const retry = [...document.querySelectorAll('button')].find((button) => button.textContent === 'Retry')
    await act(async () => retry!.click())
    await vi.waitFor(() => expect(referralLinkInput()?.value).toContain('7KMNP4XZQ2'))
  })

  it('discards a pending referral request when the organization changes', async () => {
    mocks.config.billingApiUrl = '/api/billing'
    let resolveOldCode!: (code: string) => void
    mocks.api.billingApi.getOrganizationReferralCode
      .mockImplementationOnce(() => new Promise((resolve) => (resolveOldCode = resolve)))
      .mockResolvedValueOnce('ABCD2345EF')

    await renderPage()
    await vi.waitFor(() =>
      expect(document.querySelector('[role="status"]')?.textContent).toBe('Loading referral link…'),
    )
    const oldSignal = mocks.api.billingApi.getOrganizationReferralCode.mock.calls[0][1]
    mocks.selection.selectedOrganization = { id: 'org-2', name: 'Research' }
    await renderPage()
    expect(oldSignal.aborted).toBe(true)
    await act(async () => resolveOldCode('7KMNP4XZQ2'))

    await vi.waitFor(() => expect(referralLinkInput()?.value).toContain('referral-code=ABCD2345EF'))
    expect(mocks.api.billingApi.getOrganizationReferralCode).toHaveBeenLastCalledWith('org-2', expect.any(AbortSignal))
  })

  it('lets non-owners view members without requesting outgoing invitations', async () => {
    mocks.selection.authenticatedUserOrganizationMember.role = 'member'
    await renderPage('/dashboard/settings?tab=member', <OrganizationMembers />)
    expect(mocks.api.organizationsApi.listOrganizationInvitations).not.toHaveBeenCalled()
    expect(document.querySelector('tbody')?.textContent).toContain('owner@example.com')
    expect(document.body.textContent).not.toContain('Invite Member')
    expect(document.querySelector('tbody button')).toBeNull()
  })
})
