// @vitest-environment jsdom
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BoxliteError } from '@/api/errors'
import { keepPreviousData, QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter, useLocation, useNavigate } from 'react-router-dom'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import OrganizationMembers from './OrganizationMembers'
import OrganizationSettings from './OrganizationSettings'

const mocks = vi.hoisted(() => ({
  copyToClipboard: vi.fn(async () => true),
  api: {
    billingApi: {
      getOrganizationReferralCode: vi.fn<(organizationId: string, signal: AbortSignal) => Promise<string>>(),
    },
    organizationsApi: { listOrganizationInvitations: vi.fn(async () => ({ data: [] })) },
    webhooksApi: {
      webhookControllerGetAppPortalAccess: vi.fn<(id: string) => Promise<{ data: { url: string } }>>(),
    },
  },
  config: { billingApiUrl: '', webhooksEnabled: true as boolean | undefined },
  organizations: { refreshOrganizations: async () => undefined },
  selection: {
    selectedOrganization: { id: 'org-1', name: 'Acme' },
    organizationMembers: [{ userId: 'user-1', email: 'owner@example.com', role: 'owner', isDefaultForUser: true }],
    refreshOrganizationMembers: async () => [],
    authenticatedUserOrganizationMember: { userId: 'user-1', role: 'owner' },
    organizationMembersStatus: 'ready',
  },
  auth: { user: { profile: { sub: 'user-1' } } },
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
    mocks.api.billingApi.getOrganizationReferralCode.mockReset()
    mocks.api.webhooksApi.webhookControllerGetAppPortalAccess.mockReset()
    queryClient = new QueryClient({ defaultOptions: { queries: { placeholderData: keepPreviousData } } })
  })

  afterEach(() => {
    act(() => root?.unmount())
    root = null
    queryClient.clear()
    document.body.innerHTML = ''
    vi.restoreAllMocks()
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

  it('links directly to Privacy Preferences on the Settings tab', async () => {
    await renderPage('/dashboard/settings?tab=settings')
    expect(document.querySelector('[role="tab"][aria-selected="true"]')?.textContent).toBe('Settings')
    expect(document.getElementById('privacy-preferences')?.textContent).toBe('Privacy Preferences')
    expect(document.querySelector('label[for="product-analytics"]')?.textContent).toBe('Product analytics')
  })

  it.each([false, undefined])('hides the portal when webhooksEnabled is %s', async (enabled) => {
    mocks.config.webhooksEnabled = enabled
    await renderPage('/dashboard/settings?tab=settings')
    expect(document.getElementById('privacy-preferences')).not.toBeNull()
    expect(document.querySelector('[aria-labelledby="webhook"]')).toBeNull()
    expect(mocks.api.webhooksApi.webhookControllerGetAppPortalAccess).not.toHaveBeenCalled()
  })

  it.each([
    ['member', 'ready'],
    ['owner', 'loading'],
    ['owner', 'error'],
  ])('hides Webhook settings for a %s with membership %s', async (role, status) => {
    mocks.selection.authenticatedUserOrganizationMember.role = role
    mocks.selection.organizationMembersStatus = status
    await renderPage('/dashboard/settings?tab=settings')
    expect(document.getElementById('privacy-preferences')).not.toBeNull()
    expect(document.querySelector('[aria-labelledby="webhook"]')).toBeNull()
    expect(mocks.api.webhooksApi.webhookControllerGetAppPortalAccess).not.toHaveBeenCalled()
  })

  it('lets an owner open a fresh Svix link below Privacy Preferences on each click', async () => {
    const request = mocks.api.webhooksApi.webhookControllerGetAppPortalAccess
    const open = vi.spyOn(window, 'open')
    await renderPage('/dashboard/settings?tab=settings')
    const section = document.getElementById('privacy-preferences')?.closest('section')?.nextElementSibling
    expect(section?.querySelector('h2')?.textContent).toBe('Webhook')
    const button = section?.querySelector('button')
    expect(button?.textContent).toContain('Open Svix Portal')
    expect(request).not.toHaveBeenCalled()

    for (const key of ['first', 'second']) {
      const url = 'https://app.svix.com/login#key=' + key
      const tab = { location: { replace: vi.fn() }, close: vi.fn(), opener: window }
      open.mockReturnValueOnce(tab as unknown as Window)
      request.mockResolvedValueOnce({ data: { url } })
      await act(async () => button?.click())
      expect(request).toHaveBeenLastCalledWith('org-1')
      expect(tab.opener).toBeNull()
      expect(tab.location.replace).toHaveBeenCalledWith(url)
      expect(tab.close).not.toHaveBeenCalled()
    }
    expect(request).toHaveBeenCalledTimes(2)
  })

  it('discards a pending portal link when the selected organization changes', async () => {
    const tab = { location: { replace: vi.fn() }, close: vi.fn() }
    vi.spyOn(window, 'open').mockReturnValue(tab as unknown as Window)
    const request = mocks.api.webhooksApi.webhookControllerGetAppPortalAccess
    let finishRequest!: () => void
    request.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          finishRequest = () => resolve({ data: { url: 'https://app.svix.com/login#key=old' } })
        }),
    )
    await renderPage('/dashboard/settings?tab=settings')
    const button = document.querySelector<HTMLButtonElement>('[aria-labelledby="webhook"] button')
    await act(async () => button?.click())
    expect(button?.disabled).toBe(true)
    mocks.selection.selectedOrganization = { id: 'org-2', name: 'Research' }
    await renderPage('/dashboard/settings?tab=settings')
    expect(tab.close).toHaveBeenCalled()
    await act(async () => finishRequest())
    expect(tab.location.replace).not.toHaveBeenCalled()
    request.mockResolvedValueOnce({ data: { url: 'https://app.svix.com/login#key=new' } })
    await act(async () => document.querySelector<HTMLButtonElement>('[aria-labelledby="webhook"] button')?.click())
    expect(request).toHaveBeenLastCalledWith('org-2')
    expect(tab.location.replace).toHaveBeenCalledWith('https://app.svix.com/login#key=new')
  })

  it('closes the pending tab and removes the action if the owner loses access', async () => {
    const tab = { close: vi.fn() }
    vi.spyOn(window, 'open').mockReturnValue(tab as unknown as Window)
    mocks.api.webhooksApi.webhookControllerGetAppPortalAccess.mockRejectedValueOnce(
      new BoxliteError('Forbidden', { statusCode: 403 }),
    )
    await renderPage('/dashboard/settings?tab=settings')
    await act(async () => document.querySelector<HTMLButtonElement>('[aria-labelledby="webhook"] button')?.click())
    expect(tab.close).toHaveBeenCalledOnce()
    expect(document.querySelector('[role="alert"]')?.textContent).toContain('no longer have access')
    expect(document.querySelector('[aria-labelledby="webhook"] button')).toBeNull()
  })

  it('closes the blank tab and stops offering retries if webhooks were disabled after page load', async () => {
    const tab = { close: vi.fn() }
    vi.spyOn(window, 'open').mockReturnValue(tab as unknown as Window)
    mocks.api.webhooksApi.webhookControllerGetAppPortalAccess.mockRejectedValueOnce(
      new BoxliteError('Unavailable', { statusCode: 503, code: 'webhooks_disabled' }),
    )
    await renderPage('/dashboard/settings?tab=settings')
    await act(async () => document.querySelector<HTMLButtonElement>('[aria-labelledby="webhook"] button')?.click())
    expect(tab.close).toHaveBeenCalledOnce()
    expect(document.querySelector('[role="alert"]')?.textContent).toContain('Webhooks are disabled')
    expect(document.querySelector('[aria-labelledby="webhook"] button')).toBeNull()
  })

  it('keeps the portal action available after blocked pop-ups, request errors and invalid links', async () => {
    const tab = { location: { replace: vi.fn() }, close: vi.fn() }
    vi.spyOn(window, 'open')
      .mockReturnValueOnce(null)
      .mockReturnValue(tab as unknown as Window)
    const request = mocks.api.webhooksApi.webhookControllerGetAppPortalAccess
    request
      .mockRejectedValueOnce(new BoxliteError('Unavailable', { statusCode: 503 }))
      // eslint-disable-next-line no-script-url -- Verify the portal rejects a script URL before navigating the tab.
      .mockResolvedValueOnce({ data: { url: 'javascript:void(0)' } })
    await renderPage('/dashboard/settings?tab=settings')
    const button = document.querySelector<HTMLButtonElement>('[aria-labelledby="webhook"] button')
    await act(async () => button?.click())
    expect(document.querySelector('[role="alert"]')?.textContent).toContain('pop-ups')
    expect(request).not.toHaveBeenCalled()
    await act(async () => button?.click())
    expect(document.querySelector('[role="alert"]')?.textContent).toContain('Could not open')
    await act(async () => button?.click())
    expect(tab.close).toHaveBeenCalledTimes(2)
    expect(tab.location.replace).not.toHaveBeenCalled()
    expect(button?.disabled).toBe(false)
  })

  it('opens General with metadata and loads members only after choosing Members', async () => {
    await renderPage()
    expect(document.querySelector<HTMLInputElement>('#organization-name')?.value).toBe('Acme')
    expect([...document.querySelectorAll('input')].some((input) => input.value === 'org-1')).toBe(true)
    expect(mocks.api.organizationsApi.listOrganizationInvitations).not.toHaveBeenCalled()
    const tabs = [...document.querySelectorAll<HTMLButtonElement>('[role="tab"]')]
    expect(tabs.map((tab) => tab.textContent)).toEqual(['General', 'Members', 'Settings'])
    expect(tabs[0].getAttribute('aria-selected')).toBe('true')
    await act(async () => tabs[1].dispatchEvent(new MouseEvent('mousedown', { bubbles: true, button: 0 })))
    expect(document.querySelector('output')?.textContent).toBe('/dashboard/settings?tab=member')
    expect(document.querySelector('tbody')?.textContent).toContain('owner@example.com')
    await act(async () =>
      [...document.querySelectorAll('button')].find((button) => button.textContent === 'Back')?.click(),
    )
    expect(document.querySelector('[role="tab"][aria-selected="true"]')?.textContent).toBe('General')
  })

  it('redirects the former CI tab to the top-level Connects page', async () => {
    await renderPage('/dashboard/settings?tab=ci')
    expect(document.querySelector('output')?.textContent).toBe('/dashboard/ci/connects')
  })

  it('opens Members directly from a bookmarked tab URL', async () => {
    await renderPage('/dashboard/settings?tab=member')
    expect(document.querySelector('h1 + p')?.textContent).toBe('Manage settings and members for Acme.')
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

  it('copies the selected organization ID from General', async () => {
    await renderPage()
    const copy = document.querySelector<HTMLButtonElement>('button[title="Copy"]')
    expect(copy).toBeTruthy()
    await act(async () => copy?.click())
    expect(mocks.copyToClipboard).toHaveBeenCalledWith('org-1')
  })

  it('shows and copies the complete referral link on the Console origin', async () => {
    mocks.config.billingApiUrl = 'https://billing.example.test/api/billing'
    mocks.api.billingApi.getOrganizationReferralCode.mockResolvedValueOnce('7KMNP4XZQ2')

    await renderPage()

    const query = [
      'utm_medium=referral',
      'utm_campaign=ambassador-program',
      'utm_content=7kmnp4xzq2',
      'referral-code=7KMNP4XZQ2',
    ].join('&')
    const value = `${window.location.origin}/?${query}`
    await vi.waitFor(() => expect(referralLinkInput()?.value).toBe(value))
    expect(referralLinkInput()?.readOnly).toBe(true)
    expect(document.body.textContent).toContain("Share your organization's referral link to invite others to BoxLite.")
    expect(mocks.api.billingApi.getOrganizationReferralCode).toHaveBeenCalledWith('org-1', expect.any(AbortSignal))
    const copy = document.querySelector<HTMLButtonElement>('button[aria-label="Copy Referral Link"]')
    await act(async () => copy!.click())
    expect(mocks.copyToClipboard).toHaveBeenCalledWith(value)
  })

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

  it.each(['member', 'unconfigured Billing'])('omits the referral row for %s', async (scope) => {
    if (scope === 'member') {
      mocks.config.billingApiUrl = '/api/billing'
      mocks.selection.authenticatedUserOrganizationMember.role = 'member'
    }

    await renderPage()

    expect(document.body.textContent).not.toContain('Referral Link')
    expect(mocks.api.billingApi.getOrganizationReferralCode).not.toHaveBeenCalled()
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
    expect(document.querySelector('[role="status"]')?.textContent).toBe('Loading referral link…')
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
