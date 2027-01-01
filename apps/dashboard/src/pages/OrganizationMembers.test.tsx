// @vitest-environment jsdom
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { fireEvent, getByRole, getByText } from '@testing-library/dom'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import OrganizationMembers from './OrganizationMembers'

// Hooks hand out stable references, as the real providers do; fresh objects on
// every render would re-fire the page's effects forever.
const mocks = vi.hoisted(() => {
  const createOrganizationInvitation = vi.fn(async () => ({ data: {} }))
  const cancelOrganizationInvitation = vi.fn(async () => undefined)
  const listOrganizationInvitations = vi.fn(async () => ({ data: [] as unknown[] }))
  return {
    createOrganizationInvitation,
    cancelOrganizationInvitation,
    listOrganizationInvitations,
    handleApiError: vi.fn(),
    success: vi.fn(),
    api: {
      organizationsApi: {
        createOrganizationInvitation,
        cancelOrganizationInvitation,
        deleteOrganizationMember: vi.fn(async () => undefined),
        listOrganizationInvitations,
      },
    },
    organizations: { refreshOrganizations: vi.fn(async () => undefined) },
    selectedOrganization: {
      selectedOrganization: { id: 'org-1' },
      organizationMembersStatus: 'ready',
      organizationMembers: [{ userId: 'user-1', role: 'owner', email: 'owner@example.com', isDefaultForUser: true }],
      refreshOrganizationMembers: vi.fn(async () => []),
      authenticatedUserOrganizationMember: { userId: 'user-1', role: 'owner' },
    },
    auth: { user: { profile: { sub: 'user-1' } } },
  }
})

vi.mock('@/hooks/useApi', () => ({ useApi: () => mocks.api }))
vi.mock('@/hooks/useOrganizations', () => ({ useOrganizations: () => mocks.organizations }))
vi.mock('@/hooks/useSelectedOrganization', () => ({ useSelectedOrganization: () => mocks.selectedOrganization }))
vi.mock('react-oidc-context', () => ({ useAuth: () => mocks.auth }))
vi.mock('sonner', () => ({ toast: { success: mocks.success, error: vi.fn() } }))
vi.mock('@/lib/error-handling', () => ({ handleApiError: mocks.handleApiError }))
// The page chrome reads the banner context, which this test does not mount.
vi.mock('@/components/PageLayout', () => ({
  PageLayout: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
  PageHeader: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
  PageContent: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
  PageTitle: ({ children }: { children: React.ReactNode }) => <h1>{children}</h1>,
}))

describe('OrganizationMembers', () => {
  let root: Root | null = null
  const media = Object.assign(new EventTarget(), { matches: false })

  beforeAll(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    window.matchMedia = () => media as MediaQueryList
  })

  beforeEach(() => {
    vi.clearAllMocks()
    mocks.selectedOrganization.selectedOrganization = { id: 'org-1' }
    mocks.selectedOrganization.organizationMembersStatus = 'ready'
    mocks.selectedOrganization.organizationMembers[0].isDefaultForUser = true
    mocks.selectedOrganization.organizationMembers.splice(1)
    mocks.createOrganizationInvitation.mockResolvedValue({ data: {} })
    mocks.cancelOrganizationInvitation.mockResolvedValue(undefined)
    mocks.listOrganizationInvitations.mockResolvedValue({
      data: [
        {
          id: 'expired-1',
          email: 'expired@example.com',
          role: 'member',
          status: 'pending',
          invitedBy: 'owner@example.com',
          expiresAt: new Date(0),
          assignedRoles: [{ id: 'role-1' }],
        },
      ],
    })
  })

  afterEach(() => {
    act(() => root?.unmount())
    root = null
    media.matches = false
    document.body.innerHTML = ''
  })

  async function renderPage() {
    const host = document.createElement('div')
    document.body.appendChild(host)
    await act(async () => {
      root = createRoot(host)
      root.render(<OrganizationMembers />)
    })
  }

  async function openInvitationMenu() {
    const trigger = getByRole(document.body, 'button', { name: 'Open menu for expired@example.com' })
    await act(async () => trigger.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true, button: 0 })))
    return trigger
  }

  async function resendExpiredInvitation() {
    await openInvitationMenu()
    await act(async () => getByRole(document.body, 'menuitem', { name: 'Resend' }).click())
  }

  async function confirmRemoval(email: string) {
    const trigger = getByRole(document.body, 'button', { name: `Open menu for ${email}` })
    await act(async () => trigger.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true, button: 0 })))
    await act(async () => getByRole(document.body, 'menuitem', { name: 'Remove' }).click())
    const dialog = getByRole(document.body, 'dialog')
    await act(async () => getByRole(dialog, 'button', { name: 'Remove' }).click())
  }

  it('names the expired invitation before removal', async () => {
    await renderPage()
    await openInvitationMenu()
    await act(async () => getByRole(document.body, 'menuitem', { name: 'Remove' }).click())
    expect(getByRole(document.body, 'dialog').textContent).toContain('expired@example.com')
  })

  it('identifies the member and leaves the confirmation open when removal fails', async () => {
    mocks.selectedOrganization.organizationMembers.push({
      userId: 'user-2',
      role: 'owner',
      email: 'other@example.com',
      isDefaultForUser: false,
    })
    mocks.api.organizationsApi.deleteOrganizationMember.mockRejectedValueOnce(new Error('denied'))
    await renderPage()
    await confirmRemoval('other@example.com')
    expect(mocks.success).not.toHaveBeenCalled()
    expect(getByRole(document.body, 'dialog').textContent).toContain('other@example.com')
  })

  it('does not repeat a successful removal when the member list fails to refresh', async () => {
    mocks.selectedOrganization.organizationMembers.push({
      userId: 'user-2',
      role: 'owner',
      email: 'other@example.com',
      isDefaultForUser: false,
    })
    await renderPage()
    mocks.selectedOrganization.refreshOrganizationMembers.mockImplementationOnce(async () => {
      mocks.selectedOrganization.organizationMembersStatus = 'error'
      throw new Error('unavailable')
    })
    await confirmRemoval('other@example.com')
    expect(mocks.success).toHaveBeenCalledWith('Member removed successfully')
    expect(mocks.handleApiError).not.toHaveBeenCalled()
    expect(document.querySelector('[role="dialog"]')).toBeNull()
    expect(document.body.textContent).toContain('Could not load members')
    await act(async () => getByRole(document.body, 'button', { name: 'Retry' }).click())
    expect(mocks.api.organizationsApi.deleteOrganizationMember).toHaveBeenCalledOnce()
    expect(mocks.selectedOrganization.refreshOrganizationMembers).toHaveBeenCalledTimes(3)
  })

  it('retries unavailable invitations without reporting an empty list', async () => {
    mocks.listOrganizationInvitations.mockRejectedValueOnce(new Error('offline'))
    await renderPage()
    expect(document.body.textContent).toContain('Could not load invitations')
    await act(async () => getByRole(document.body, 'button', { name: 'Retry' }).click())
    expect(document.body.textContent).toContain('expired@example.com')
  })

  it.each(['success', 'failure'])(
    'ignores a late invitation list %s after switching organizations',
    async (outcome) => {
      const first = Promise.withResolvers<{ data: unknown[] }>()
      mocks.listOrganizationInvitations.mockReturnValueOnce(first.promise)
      await renderPage()
      mocks.selectedOrganization.selectedOrganization = { id: 'org-2' }
      await act(async () => root?.render(<OrganizationMembers />))
      expect(mocks.listOrganizationInvitations).toHaveBeenLastCalledWith('org-2')
      expect(document.body.textContent).toContain('expired@example.com')
      await act(async () => {
        if (outcome === 'success') first.resolve({ data: [] })
        else first.reject(new Error('offline'))
      })
      expect(document.body.textContent).toContain('expired@example.com')
      expect(document.body.textContent).not.toContain('Could not load invitations')
    },
  )

  it('retries the organization list after leaving without removing the member again', async () => {
    mocks.selectedOrganization.organizationMembers[0].isDefaultForUser = false
    mocks.organizations.refreshOrganizations.mockRejectedValueOnce(new Error('unavailable'))
    await renderPage()
    await confirmRemoval('owner@example.com')
    expect(document.body.textContent).toContain('Could not refresh organizations')
    await act(async () => getByRole(document.body, 'button', { name: 'Retry' }).click())
    expect(mocks.api.organizationsApi.deleteOrganizationMember).toHaveBeenCalledExactlyOnceWith('org-1', 'user-1')
    expect(mocks.organizations.refreshOrganizations).toHaveBeenCalledTimes(2)
    expect(mocks.selectedOrganization.refreshOrganizationMembers).toHaveBeenCalledOnce()
    expect(document.body.textContent).not.toContain('Could not refresh organizations')
  })

  it('keeps current members visible when an older page request fails', async () => {
    const older = Promise.withResolvers<never>()
    mocks.selectedOrganization.organizationMembersStatus = 'loading'
    mocks.selectedOrganization.refreshOrganizationMembers.mockReturnValueOnce(older.promise)
    await renderPage()
    mocks.selectedOrganization.organizationMembersStatus = 'ready'
    mocks.selectedOrganization.organizationMembers.push({
      userId: 'user-2',
      role: 'owner',
      email: 'current@example.com',
      isDefaultForUser: false,
    })
    await act(async () => root?.render(<OrganizationMembers />))
    await act(async () => older.reject(new Error('superseded')))
    expect(document.body.textContent).not.toContain('Could not load members')
    expect(getByRole(document.body, 'row', { name: /current@example.com/ })).toBeTruthy()
    expect(getByRole(document.body, 'button', { name: 'Invite member' })).toBeTruthy()
  })

  it('retries a provider membership failure before showing owner controls', async () => {
    mocks.selectedOrganization.organizationMembersStatus = 'error'
    await renderPage()
    expect(document.body.textContent).toContain('Could not load members')
    expect(mocks.listOrganizationInvitations).not.toHaveBeenCalled()
    await act(async () => getByRole(document.body, 'button', { name: 'Retry' }).click())
    expect(mocks.selectedOrganization.refreshOrganizationMembers).toHaveBeenCalledTimes(2)
    mocks.selectedOrganization.organizationMembersStatus = 'ready'
    await act(async () => root?.render(<OrganizationMembers />))
    expect(document.body.textContent).toContain('expired@example.com')
  })

  it('keeps the selected menu item focused across a layout change in either direction', async () => {
    await renderPage()
    const trigger = await openInvitationMenu()
    const remove = getByRole(document.body, 'menuitem', { name: 'Remove' })
    await act(async () => remove.focus())
    for (const compact of [true, false]) {
      media.matches = compact
      await act(async () => media.dispatchEvent(new Event('change')))
      expect(document.activeElement).toBe(remove)
    }
    await act(async () => remove.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true })))
    await vi.waitFor(() => expect(document.activeElement).toBe(trigger))
  })

  it('keeps the invitation details and resend action together on narrow screens', async () => {
    media.matches = true
    await renderPage()
    const entry = getByText(document.body, 'expired@example.com').closest('tr')
    expect(entry).not.toBeNull()
    expect(entry?.textContent).toContain('expired@example.com')
    expect(entry?.textContent).toContain('Expired')
    expect(entry?.textContent).toContain('Role')
    expect(entry?.textContent).toContain('Invited by')
    expect(entry?.textContent).toContain('owner@example.com')
    expect(entry?.textContent).toContain('Expires')
    expect(document.querySelectorAll('tbody button')).toHaveLength(1)
    await resendExpiredInvitation()
    expect(mocks.createOrganizationInvitation).toHaveBeenCalledWith(
      'org-1',
      expect.objectContaining({ email: 'expired@example.com' }),
    )
    expect(mocks.cancelOrganizationInvitation).toHaveBeenCalledWith('org-1', 'expired-1')
  })

  it.each(['duplicate', 'edit', 'reopen'])('protects a pending invitation from a later %s', async (action) => {
    const pending = Promise.withResolvers<{ data: object }>()
    mocks.createOrganizationInvitation.mockReturnValueOnce(pending.promise)
    await renderPage()
    const open = () => act(async () => getByRole(document.body, 'button', { name: 'Invite member' }).click())
    const enterEmail = async (address: string) => {
      const field = getByRole(document.body, 'textbox', { name: 'Email' })
      await act(async () => {
        fireEvent.change(field, { target: { value: address } })
      })
    }
    await open()
    await enterEmail('first@example.com')
    const form = document.querySelector<HTMLFormElement>('#invitation-form')
    if (!form) throw new Error('Missing invitation form')
    await act(async () => {
      form.requestSubmit()
      if (action === 'duplicate') form.requestSubmit()
    })
    if (action === 'reopen') {
      await act(async () => getByRole(document.body, 'button', { name: 'Close' }).click())
      await open()
    }
    if (action !== 'duplicate') await enterEmail('second@example.com')
    await act(async () => pending.resolve({ data: {} }))
    expect(mocks.createOrganizationInvitation).toHaveBeenCalledTimes(1)
    if (action !== 'duplicate')
      expect(document.querySelector<HTMLInputElement>('#email')?.value).toBe('second@example.com')
  })

  it('invites by email alone, as an owner with no role assignments', async () => {
    await renderPage()

    const openDialog = [...document.querySelectorAll('button')].find((b) => b.textContent?.includes('Invite member'))
    await act(async () => openDialog?.click())

    const email = document.querySelector<HTMLInputElement>('#email')
    expect(email).toBeTruthy()
    // React tracks the value through the native setter, so assign it that way before firing input.
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set?.call(email, 'new@example.com')
      email?.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () =>
      document
        .querySelector('#invitation-form')
        ?.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true })),
    )

    expect(mocks.createOrganizationInvitation).toHaveBeenCalledWith('org-1', {
      email: 'new@example.com',
      role: 'owner',
      assignedRoleIds: [],
    })
  })

  it('resends an expired invitation with the same permissions and a fresh default lifetime before removing the old row', async () => {
    await renderPage()
    await resendExpiredInvitation()
    expect(mocks.createOrganizationInvitation).toHaveBeenCalledWith('org-1', {
      email: 'expired@example.com',
      role: 'member',
      assignedRoleIds: ['role-1'],
    })
    expect(mocks.cancelOrganizationInvitation).toHaveBeenCalledWith('org-1', 'expired-1')
    expect(mocks.createOrganizationInvitation.mock.invocationCallOrder[0]).toBeLessThan(
      mocks.cancelOrganizationInvitation.mock.invocationCallOrder[0],
    )
    expect(mocks.listOrganizationInvitations).toHaveBeenCalledTimes(2)
  })

  it('keeps the expired invitation when replacement creation fails', async () => {
    const error = new Error('Creation failed')
    mocks.createOrganizationInvitation.mockRejectedValueOnce(error)
    await renderPage()
    await resendExpiredInvitation()
    expect(mocks.cancelOrganizationInvitation).not.toHaveBeenCalled()
    expect(mocks.handleApiError).toHaveBeenCalledWith(error, 'Failed to resend invitation')
    expect(mocks.success).not.toHaveBeenCalled()
  })

  it('reports cleanup failure separately after creating the replacement and refreshes the list', async () => {
    const error = new Error('Cleanup failed')
    mocks.cancelOrganizationInvitation.mockRejectedValueOnce(error)
    await renderPage()
    await resendExpiredInvitation()
    expect(mocks.createOrganizationInvitation).toHaveBeenCalledTimes(1)
    expect(mocks.handleApiError).toHaveBeenCalledWith(
      error,
      'New invitation created, but failed to remove the expired invitation',
    )
    expect(mocks.listOrganizationInvitations).toHaveBeenCalledTimes(2)
    expect(mocks.success).toHaveBeenCalledWith('New invitation created')
  })
})
