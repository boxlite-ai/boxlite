// @vitest-environment jsdom
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { act, StrictMode, Suspense } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter, Route, Routes, useLocation, useNavigationType } from 'react-router-dom'
import { toast } from 'sonner'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { LocalStorageKey } from '@/enums/LocalStorageKey'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { OrganizationsProvider } from '@/providers/OrganizationsProvider'
import { SelectedOrganizationProvider } from '@/providers/SelectedOrganizationProvider'
import UserOrganizationInvitations from './UserOrganizationInvitations'

const mocks = vi.hoisted(() => {
  const invitation = {
    id: 'inv-1',
    organizationId: 'org-2',
    organizationName: 'Acme',
    email: 'invitee@example.com',
    invitedBy: 'owner@example.com',
    expiresAt: new Date('2099-01-01T00:00:00.000Z'),
  }
  return {
    auth: { user: { profile: { sub: 'invitee' } } },
    api: {
      organizationsApi: {
        listOrganizationInvitationsForAuthenticatedUser: vi.fn(),
        acceptOrganizationInvitation: vi.fn(),
        listOrganizations: vi.fn(),
        getOrganization: vi.fn(),
        listOrganizationMembers: vi.fn(),
      },
    },
    invitation,
  }
})

vi.mock('@/hooks/useApi', () => ({ useApi: () => mocks.api }))
vi.mock('react-oidc-context', () => ({ useAuth: () => mocks.auth }))
vi.mock('posthog-js/react', () => ({ usePostHog: () => null }))
vi.mock('sonner', () => ({ toast: { success: vi.fn(), error: vi.fn(), dismiss: vi.fn() } }))
// The page chrome reads the banner context, which this test does not mount.
vi.mock('@/components/PageLayout', () => ({
  PageLayout: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
  PageHeader: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
  PageContent: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
  PageTitle: ({ children }: { children: React.ReactNode }) => <h1>{children}</h1>,
}))

function SelectedOrganization() {
  const { selectedOrganization, organizationMembers } = useSelectedOrganization()
  return (
    <output
      data-members={organizationMembers.map((member) => member.userId).join(',')}
      data-default={selectedOrganization?.isDefaultForAuthenticatedUser}
    >
      {selectedOrganization?.id}
    </output>
  )
}

function CurrentLocation() {
  const location = useLocation()
  const navigationType = useNavigationType()
  return <output data-testid="location">{location.pathname + location.search + ' ' + navigationType}</output>
}

describe('review regressions: UserOrganizationInvitations', () => {
  let root: Root | null = null
  let queryClient: QueryClient
  const { organizationsApi } = mocks.api
  const member = { userId: 'invitee', role: 'owner', assignedRoles: [] }

  beforeAll(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    // Pagination asks for the viewport size; jsdom has no matchMedia.
    window.matchMedia = () =>
      ({ matches: false, addEventListener: () => undefined, removeEventListener: () => undefined }) as never
  })

  beforeEach(() => {
    queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    vi.resetAllMocks()
    sessionStorage.clear()
    localStorage.clear()
    localStorage.setItem(LocalStorageKey.SelectedOrganizationId, 'org-1')
    const own = { id: 'org-1', name: 'Personal', isDefaultForAuthenticatedUser: true }
    const joined = { id: 'org-2', name: 'Acme', isDefaultForAuthenticatedUser: false }
    organizationsApi.listOrganizations.mockResolvedValueOnce({ data: [own] }).mockResolvedValue({ data: [own, joined] })
    organizationsApi.getOrganization.mockImplementation(async (id: string) => ({
      data: { id, isDefaultForAuthenticatedUser: false },
    }))
    organizationsApi.listOrganizationMembers.mockResolvedValue({ data: [member] })
    organizationsApi.listOrganizationInvitationsForAuthenticatedUser
      .mockResolvedValueOnce({ data: [mocks.invitation] })
      .mockResolvedValue({ data: [] })
    organizationsApi.acceptOrganizationInvitation.mockResolvedValue({ data: mocks.invitation })
  })

  afterEach(() => {
    act(() => root?.unmount())
    root = null
    queryClient.clear()
    document.body.innerHTML = ''
  })

  async function renderInvitations(path = '/dashboard/user/invitations', strict = false) {
    const host = document.createElement('div')
    document.body.appendChild(host)
    await act(async () => {
      root = createRoot(host)
      const page = (
        <MemoryRouter initialEntries={[path]}>
          <Suspense fallback={null}>
            <OrganizationsProvider>
              <SelectedOrganizationProvider>
                <SelectedOrganization />
                <CurrentLocation />
                <Routes>
                  <Route path="/dashboard/user/invitations" element={<UserOrganizationInvitations />} />
                  <Route path="/dashboard/settings" element={<h1>Organization</h1>} />
                </Routes>
              </SelectedOrganizationProvider>
            </OrganizationsProvider>
          </Suspense>
        </MemoryRouter>
      )
      root.render(
        <QueryClientProvider client={queryClient}>
          {strict ? <StrictMode>{page}</StrictMode> : page}
        </QueryClientProvider>,
      )
    })
    await vi.waitFor(async () => {
      await act(async () => new Promise<void>((resolve) => setTimeout(resolve, 0)))
      expect(host.querySelector('[data-testid="location"]')).not.toBeNull()
    })
  }

  it('keeps the invitation in progress without a separate page heading', async () => {
    organizationsApi.acceptOrganizationInvitation.mockReturnValueOnce(new Promise(() => {}))
    await renderInvitations('/dashboard/user/invitations?id=inv-1', true)
    expect(organizationsApi.acceptOrganizationInvitation).toHaveBeenCalledOnce()
    expect(document.querySelector('[role=status]')).not.toBeNull()
    expect(document.title).toBe('Organization invitation · BoxLite')
    expect(document.querySelector('h1')).toBeNull()
  })

  it('preloads only the selected organization without replacing membership metadata', async () => {
    organizationsApi.listOrganizations.mockReset().mockResolvedValue({
      data: [
        { id: 'org-1', name: 'Personal', isDefaultForAuthenticatedUser: true },
        { id: 'org-2', name: 'Team', isDefaultForAuthenticatedUser: false },
      ],
    })
    await renderInvitations()
    expect(organizationsApi.getOrganization).toHaveBeenCalledExactlyOnceWith('org-1', expect.any(Object))
    expect(document.querySelector('output')?.getAttribute('data-default')).toBe('true')
  })

  it('accepts an email link once without confirmation, including StrictMode replay', async () => {
    await renderInvitations('/dashboard/user/invitations?id=inv-1', true)
    expect(organizationsApi.acceptOrganizationInvitation).toHaveBeenCalledTimes(1)
    expect(organizationsApi.acceptOrganizationInvitation).toHaveBeenCalledWith('inv-1')
    expect(document.querySelector('output')?.textContent).toBe('org-2')
    expect(document.querySelector('[role="dialog"]')).toBeNull()
    expect(document.querySelector('[data-testid="location"]')?.textContent).toBe(
      '/dashboard/settings?tab=member REPLACE',
    )
  })

  it('redirects a bare legacy invitations URL without listing or accepting invitations', async () => {
    await renderInvitations()
    expect(document.querySelector('[data-testid="location"]')?.textContent).toBe(
      '/dashboard/settings?tab=member REPLACE',
    )
    expect(organizationsApi.listOrganizationInvitationsForAuthenticatedUser).not.toHaveBeenCalled()
    expect(organizationsApi.acceptOrganizationInvitation).not.toHaveBeenCalled()
    expect(document.querySelector('table')).toBeNull()
  })

  it('accepts an email invitation without waiting for the removed incoming list', async () => {
    organizationsApi.listOrganizationInvitationsForAuthenticatedUser.mockReturnValue(new Promise(() => undefined))
    await renderInvitations('/dashboard/user/invitations?id=inv-1')
    expect(organizationsApi.acceptOrganizationInvitation).toHaveBeenCalledWith('inv-1')
    expect(organizationsApi.listOrganizationInvitationsForAuthenticatedUser).not.toHaveBeenCalled()
    expect(document.querySelector('[data-testid="location"]')?.textContent).toBe(
      '/dashboard/settings?tab=member REPLACE',
    )
  })

  it.each([404, 409, 503])(
    'shows a failed email-link join with status %s without changing organization',
    async (status) => {
      organizationsApi.acceptOrganizationInvitation.mockRejectedValueOnce({ response: { status } })
      await renderInvitations('/dashboard/user/invitations?id=inv-1')
      expect(organizationsApi.acceptOrganizationInvitation).toHaveBeenCalledTimes(1)
      expect(document.querySelector('[role="alert"]')?.textContent).toContain('Unable to join')
      expect(document.querySelector('output')?.textContent).toBe('org-1')
      expect(localStorage.getItem(LocalStorageKey.SelectedOrganizationId)).toBe('org-1')
      expect(toast.success).not.toHaveBeenCalled()
    },
  )

  it('retries a failed switch without accepting the same invitation twice', async () => {
    organizationsApi.listOrganizationMembers.mockImplementation(async (id: string) => ({
      data: id === 'org-1' ? [member] : [],
    }))
    await renderInvitations('/dashboard/user/invitations?id=inv-1')
    const retry = [...document.querySelectorAll('button')].find((button) => button.textContent === 'Retry switch')
    expect(retry).toBeDefined()
    organizationsApi.listOrganizationMembers.mockResolvedValue({ data: [member] })
    if (!retry) throw new Error('Missing retry action')
    await act(async () => retry.click())
    await vi.waitFor(() => expect(document.querySelector('output')?.textContent).toBe('org-2'))
    expect(organizationsApi.acceptOrganizationInvitation).toHaveBeenCalledOnce()
  })

  it.each(['success', 'failure'])('ignores an invitation %s after leaving the join page', async (outcome) => {
    const pending = Promise.withResolvers<{ data: typeof mocks.invitation }>()
    organizationsApi.acceptOrganizationInvitation.mockReturnValueOnce(pending.promise)
    await renderInvitations('/dashboard/user/invitations?id=inv-1')
    expect(organizationsApi.acceptOrganizationInvitation).toHaveBeenCalledExactlyOnceWith('inv-1')
    await act(async () => {
      root?.unmount()
      root = null
    })
    await act(async () => {
      if (outcome === 'success') pending.resolve({ data: mocks.invitation })
      else pending.reject(new Error('offline'))
    })
    expect(toast.success).not.toHaveBeenCalled()
    expect(toast.error).not.toHaveBeenCalled()
    expect(localStorage.getItem(LocalStorageKey.SelectedOrganizationId)).toBe('org-1')
  })

  it('switches the console to the organization the user just joined', async () => {
    await renderInvitations('/dashboard/user/invitations?id=inv-1')

    expect(document.querySelector('output')?.textContent).toBe('org-2')
    expect(localStorage.getItem(LocalStorageKey.SelectedOrganizationId)).toBe('org-2')
  })

  it.each(['missing membership', 'request failed'])('keeps the previous selection after %s', async (failure) => {
    organizationsApi.listOrganizationMembers.mockImplementation(async (organizationId: string) => {
      if (organizationId === 'org-1') return { data: [member] }
      if (failure === 'request failed') throw new Error('Request failed with status code 429')
      return { data: [] }
    })
    await renderInvitations('/dashboard/user/invitations?id=inv-1')

    expect(document.querySelector('output')?.textContent).toBe('org-1')
    expect(localStorage.getItem(LocalStorageKey.SelectedOrganizationId)).toBe('org-1')
    expect(document.querySelector('output')?.getAttribute('data-members')).toBe('invitee')
    expect(toast.success).toHaveBeenCalledWith('You joined Acme')
    expect(toast.error).not.toHaveBeenCalledWith('Failed to accept invitation', expect.anything())
    expect(document.querySelector('[role="alert"]')?.textContent).toContain('You joined the organization')
    expect(document.querySelector('[data-testid="location"]')?.textContent).toContain('/dashboard/user/invitations')
    expect(organizationsApi.listOrganizationInvitationsForAuthenticatedUser).not.toHaveBeenCalled()
  })
})
