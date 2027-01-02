// @vitest-environment jsdom
/*
 * Modified by BoxLite AI, 2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { screen } from '@testing-library/dom'
import userEvent from '@testing-library/user-event'
import { act, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter } from 'react-router-dom'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { ConfigContext } from '@/contexts/ConfigContext'
import { ConsoleNavigation } from './ConsoleNavigation'
import { BoxFiltersControl } from './BoxTable/BoxFiltersControl'

vi.mock('@/hooks/useConfig', () => ({
  useConfig: () => ({ billingApiUrl: '/billing', webhooksEnabled: organizationState.webhooksEnabled }),
}))
vi.mock('@/hooks/queries/billingQueries', () => ({
  useOwnerWalletQuery: () => ({ isSuccess: true, data: { ongoingBalanceCents: 1234 } }),
  useOwnerPlanQuery: () => ({ isSuccess: true, data: null }),
}))

vi.mock('posthog-js/react', () => ({
  usePostHog: () => ({ capture: vi.fn(), reset: vi.fn() }),
}))

const authState = vi.hoisted(() => ({
  profile: { sub: 'user-a', name: 'BoxLite User', email: 'user@example.com', picture: '' },
}))
vi.mock('react-oidc-context', () => ({
  useAuth: () => ({
    user: { profile: authState.profile },
    signoutRedirect: vi.fn(),
  }),
}))

vi.mock('@/hooks/useApi', () => ({ useApi: () => ({ organizationsApi: { listOrganizationMembers: vi.fn() } }) }))

vi.mock('usehooks-ts', () => ({
  useCopyToClipboard: () => [undefined, vi.fn()],
}))

vi.mock('sonner', () => ({ toast: { success: vi.fn() } }))

vi.mock('@/contexts/ThemeContext', () => ({
  useTheme: () => ({ theme: 'dark', setTheme: vi.fn() }),
}))
const organizationState = vi.hoisted(() => {
  const personal = { id: 'org-1', name: 'Default Organization', isDefaultForAuthenticatedUser: true }
  return {
    personal,
    role: 'member',
    webhooksEnabled: true,
    organizations: [personal],
    onSelectOrganization: vi.fn(async () => true),
    permissions: new Set<string>(['read:apps', 'read:audit_logs']),
  }
})
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: organizationState.personal,
    organizationMembersStatus: 'ready',
    authenticatedUserOrganizationMember: { role: organizationState.role },
    onSelectOrganization: organizationState.onSelectOrganization,
    authenticatedUserHasPermission: (permission: string) => organizationState.permissions.has(permission),
  }),
}))
vi.mock('@/hooks/useOrganizations', () => ({
  useOrganizations: () => ({ organizations: organizationState.organizations }),
}))

describe('ConsoleNavigation primary navigation', () => {
  let root: Root | null = null
  let compact = false

  beforeAll(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    vi.stubGlobal(
      'ResizeObserver',
      class {
        observe() {}
        unobserve() {}
        disconnect() {}
      },
    )
    window.matchMedia = vi.fn().mockImplementation((query: string) => ({
      matches: !compact && query === '(min-width: 1024px)',
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    }))
  })

  beforeEach(() => {
    compact = false
    organizationState.role = 'member'
    organizationState.webhooksEnabled = true
    localStorage.clear()
    authState.profile = { sub: 'user-a', name: 'BoxLite User', email: 'user@example.com', picture: '' }
  })

  afterEach(() => {
    act(() => root?.unmount())
    root = null
    document.body.innerHTML = ''
    vi.useRealTimers()
    // A test that adds organizations must not leak them into the next one.
    organizationState.organizations = [organizationState.personal]
    organizationState.permissions = new Set(['read:apps', 'read:audit_logs'])
  })

  function renderRoute(path: string, children?: ReactNode) {
    const host = document.createElement('div')
    document.body.appendChild(host)
    act(() => {
      root = createRoot(host)
      root.render(
        <MemoryRouter initialEntries={[path]}>
          <ConsoleNavigation isBannerVisible={false}>{children}</ConsoleNavigation>
        </MemoryRouter>,
      )
    })
  }

  function required<T>(el: T | null): T {
    if (!el) throw Error('Expected element')
    return el
  }
  function profileAvatar() {
    return required(document.querySelector('[aria-label^="Open profile menu"] > span'))
  }

  it('moves keyboard focus past navigation when Skip to content is activated', async () => {
    const user = userEvent.setup()
    renderRoute('/dashboard/boxes')

    await act(async () => user.tab())
    expect(document.activeElement).toBe(screen.getByRole('link', { name: 'Skip to content' }))
    await act(async () => user.keyboard('{Enter}'))
    expect(document.activeElement).toBe(required(document.getElementById('workspace-content')))
  })

  it('includes the visible account name in the profile button label', () => {
    renderRoute('/dashboard/boxes')
    expect(profileAvatar().closest('button')?.getAttribute('aria-label')).toContain('BoxLite User')
  })

  function rerenderProfile() {
    act(() =>
      root?.render(
        <MemoryRouter initialEntries={['/dashboard/boxes']}>
          <ConsoleNavigation isBannerVisible={false} />
        </MemoryRouter>,
      ),
    )
  }

  it('keeps avatar initials visible while loading and replaces them only after success', () => {
    authState.profile.picture = 'https://images.example/avatar.png'
    renderRoute('/dashboard/boxes')
    const avatar = profileAvatar()
    const image = required(avatar.querySelector('img'))
    expect(avatar.textContent).toBe('BU')
    expect(image.classList.contains('invisible')).toBe(true)
    act(() => image.dispatchEvent(new Event('load')))
    expect(profileAvatar().textContent).toBe('')
    expect(image.classList.contains('invisible')).toBe(false)
    expect(image.alt).toBe('')
  })

  it('removes a failed avatar image and retains initials without retrying', () => {
    authState.profile.picture = 'https://images.example/broken.png'
    renderRoute('/dashboard/boxes')
    const image = required(profileAvatar().querySelector('img'))
    act(() => image.dispatchEvent(new Event('error')))
    expect(profileAvatar().querySelector('img')).toBeNull()
    expect(profileAvatar().textContent).toBe('BU')
    rerenderProfile()
    expect(profileAvatar().querySelector('img')).toBeNull()
  })

  it('resets avatar failures when the URL changes and ignores events from the old image', () => {
    authState.profile.picture = 'https://images.example/broken.png'
    renderRoute('/dashboard/boxes')
    const oldImage = required(profileAvatar().querySelector('img'))
    act(() => oldImage.dispatchEvent(new Event('error')))
    authState.profile.picture = 'https://images.example/new.png'
    rerenderProfile()
    const newImage = required(profileAvatar().querySelector('img'))
    expect(newImage.src).toBe(authState.profile.picture)
    act(() => oldImage.dispatchEvent(new Event('load')))
    expect(profileAvatar().textContent).toBe('BU')
    act(() => newImage.dispatchEvent(new Event('load')))
    expect(newImage.classList.contains('invisible')).toBe(false)
  })

  it('resets the avatar for another account even when its URL is unchanged', () => {
    authState.profile.picture = 'https://images.example/shared.png'
    renderRoute('/dashboard/boxes')
    const oldImage = required(profileAvatar().querySelector('img'))
    act(() => oldImage.dispatchEvent(new Event('load')))
    authState.profile = { ...authState.profile, sub: 'user-b', name: 'Next Account' }
    rerenderProfile()
    const newImage = required(profileAvatar().querySelector('img'))
    expect(newImage).not.toBe(oldImage)
    expect(profileAvatar().textContent).toBe('NA')
    expect(newImage.classList.contains('invisible')).toBe(true)
  })

  it.each([
    ['  BoxLite   User  ', 'user@example.com', 'BU'],
    ['  ', ' user@example.com ', 'U'],
    ['', '', ''],
  ])('uses a stable avatar fallback for name %j and email %j', (name, email, initials) => {
    authState.profile = { ...authState.profile, name, email, picture: '  ' }
    renderRoute('/dashboard/boxes')
    expect(profileAvatar().querySelector('img')).toBeNull()
    expect(profileAvatar().textContent).toBe(initials)
    expect(!!profileAvatar().querySelector('svg')).toBe(!initials)
    expect(profileAvatar().getAttribute('aria-hidden')).toBe('true')
  })

  it('places Webhooks immediately after API Keys for an owner', () => {
    organizationState.role = 'owner'
    renderRoute('/dashboard/webhooks')
    const current = document.querySelector('nav [aria-current="page"]')
    expect(current?.textContent).toBe('Webhooks')
    expect(current?.previousElementSibling?.textContent).toBe('API Keys')
    expect(current?.nextElementSibling).toBeNull()
  })

  it.each([
    ['member', true],
    ['owner', false],
  ] as const)('hides Webhooks for %s when enabled is %s', (role, enabled) => {
    organizationState.role = role
    organizationState.webhooksEnabled = enabled
    renderRoute('/dashboard/audit')
    expect(document.querySelector('a[href="/dashboard/webhooks"]')).toBeNull()
  })

  it.each([
    ['Resources', '/dashboard/checkpoints', 'Checkpoints'],
    ['Resources', '/dashboard/images', 'Images'],
    ['Resources', '/dashboard/images/registries', 'Images'],
    ['Resources', '/dashboard/volumes', 'Volumes'],
    ['Applications', '/dashboard/ci/connections', 'CI'],
    ['Applications', '/dashboard/apps', 'Applet'],
    ['Developers', '/dashboard/keys', 'API Keys'],
    ['Organization', '/dashboard/billing', 'Billing'],
    ['Organization', '/dashboard/settings', 'Settings'],
    ['Organization', '/dashboard/audit', 'Audit'],
  ])('marks only the matching destination in %s for %s', (group, path, label) => {
    renderRoute(path)
    const links = document.querySelectorAll('nav [aria-current="page"]')
    expect(links[0]?.closest('[role="group"]')?.getAttribute('aria-label')).toBe(group)
    expect(links).toHaveLength(1)
    expect(links[0].textContent).toBe(label)
  })

  it('leaves audit logs out of Organization without read access', async () => {
    organizationState.permissions.clear()
    renderRoute('/dashboard/settings')
    expect(document.querySelector('a[href="/dashboard/audit"]')).toBeNull()
    expect(document.querySelector('a[href="/dashboard/billing"]')).not.toBeNull()
  })

  it.each([undefined, false, true])('lists Agents only when it is on (%s)', (agentsConsoleEnabled) => {
    const host = document.body.appendChild(document.createElement('div'))
    act(() => {
      root = createRoot(host)
      root.render(
        <ConfigContext.Provider value={{ agentsConsoleEnabled } as never}>
          <MemoryRouter initialEntries={['/dashboard/boxes']}>
            <ConsoleNavigation isBannerVisible={false} />
          </MemoryRouter>
        </ConfigContext.Provider>,
      )
    })
    expect(document.querySelectorAll('a[href="/dashboard/agents"]')).toHaveLength(agentsConsoleEnabled ? 1 : 0)
  })

  it('keeps Boxes current at Quickstart', () => {
    renderRoute('/dashboard/quickstart')
    expect(document.querySelector('nav [aria-current="page"]')?.textContent).toBe('Boxes')
  })

  it('shows the owner balance inside the only Billing link, including on Wallet', () => {
    organizationState.role = 'owner'
    renderRoute('/dashboard/billing?tab=wallet')
    const links = document.querySelectorAll('a[href="/dashboard/billing"]')
    expect(links).toHaveLength(1)
    expect(links[0].closest('[role="group"]')?.getAttribute('aria-label')).toBe('Organization')
    expect(links[0].textContent).toContain('$12.34 left')
    expect(links[0].getAttribute('aria-current')).toBe('page')
  })

  it('puts developer and organization tools after product resources', () => {
    renderRoute('/dashboard/boxes')
    const groups = [...document.querySelectorAll('nav [role="group"]')].map((group) => group.getAttribute('aria-label'))
    expect(groups).toEqual(['Resources', 'Applications', 'Developers', 'Organization'])
  })

  it('has one link per destination while the desktop sidebar is open', () => {
    renderRoute('/dashboard/boxes')
    const destinations = [...document.querySelectorAll<HTMLAnchorElement>('header a[href]')].map((link) => link.href)
    expect(new Set(destinations).size).toBe(destinations.length)
  })

  it('groups Webhooks with API Keys in the drawer even without Audit access', async () => {
    organizationState.role = 'owner'
    organizationState.permissions.clear()
    await openDrawer()
    for (const [path, group] of [
      ['keys', 'Developers'],
      ['webhooks', 'Developers'],
      ['billing', 'Organization'],
    ]) {
      const links = document.querySelectorAll(`a[href="/dashboard/${path}"]`)
      expect(links).toHaveLength(1)
      expect(links[0].closest('[role="group"]')?.getAttribute('aria-label')).toBe(group)
    }
    expect(document.querySelector('nav a[href="/dashboard/keys"]')?.nextElementSibling?.textContent).toBe('Webhooks')
    expect(document.querySelector('nav a[href="/dashboard/billing"]')?.textContent).toContain('$12.34 left')
  })

  it('hides the whole sidebar and restores it without changing the destination', () => {
    renderRoute('/dashboard/images')
    const trigger = required(document.querySelector<HTMLButtonElement>('[aria-label="Hide sidebar"]'))
    act(() => trigger.click())
    expect(trigger.getAttribute('aria-expanded')).toBe('false')
    act(() => trigger.click())
    expect(trigger.getAttribute('aria-expanded')).toBe('true')
    expect(document.querySelector('nav [aria-current="page"]')?.textContent).toBe('Images')
  })

  it('remembers the desktop choice and lets users reopen the sidebar after a reload', () => {
    renderRoute('/dashboard/images')
    const toggle = () => required(document.querySelector<HTMLButtonElement>('.workspace-collapse'))
    act(() => toggle().click())
    act(() => root?.unmount())
    renderRoute('/dashboard/boxes')
    expect(toggle().getAttribute('aria-expanded')).toBe('false')
    act(() => toggle().click())
    act(() => root?.unmount())
    renderRoute('/dashboard/images')
    expect(toggle().getAttribute('aria-expanded')).toBe('true')
  })

  async function openDrawer() {
    compact = true
    renderRoute('/dashboard/boxes')
    const trigger = required(document.querySelector<HTMLButtonElement>('button.workspace-menu'))
    await act(async () => trigger.click())
    return trigger
  }

  it('closes the sidebar drawer on Escape and restores focus to the trigger', async () => {
    const trigger = await openDrawer()
    expect(document.querySelector('[role="dialog"] nav [aria-current="page"]')?.textContent).toBe('Boxes')
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }))
    })
    await vi.waitFor(() => expect(document.activeElement).toBe(trigger))
    expect(document.querySelector('[role="dialog"]')).toBeNull()
  })

  it('locks background controls around live updates and releases only drawer locks on close or unmount', async () => {
    compact = true
    renderRoute(
      '/dashboard/boxes',
      <>
        <button>Refresh</button>
        <button>Archived</button>
        <span aria-live="polite">3 Boxes</span>
      </>,
    )
    const trigger = screen.getByRole('button', { name: 'Show sidebar' })
    const refresh = screen.getByRole('button', { name: 'Refresh' })
    const archived = screen.getByRole('button', { name: 'Archived' })
    archived.inert = true

    await act(async () => trigger.click())
    expect(refresh.inert).toBe(true)
    const status = screen.getByText('3 Boxes')
    expect(status.closest('[aria-hidden="true"]')).toBeNull()
    expect(status.inert).toBeFalsy()
    await act(async () => userEvent.keyboard('{Escape}'))
    expect(refresh.inert).toBe(false)
    expect(archived.inert).toBe(true)

    await act(async () => trigger.click())
    expect(refresh.inert).toBe(true)
    act(() => root?.unmount())
    root = null
    expect(refresh.inert).toBe(false)
    expect(archived.inert).toBe(true)
  })

  it('respects the saved slash shortcut and lets the user turn it on and off', async () => {
    const host = document.createElement('div')
    document.body.appendChild(host)
    localStorage.setItem('boxlite-box-search-shortcut', 'false')
    root = createRoot(host)
    act(() => {
      root?.render(
        <MemoryRouter initialEntries={['/dashboard/boxes']}>
          <ConsoleNavigation isBannerVisible={false}>
            <BoxFiltersControl filters={{}} onChange={vi.fn()} count={0} />
          </ConsoleNavigation>
        </MemoryRouter>,
      )
    })
    const input = required(document.querySelector<HTMLInputElement>('.box-tools input'))
    Object.defineProperty(input, 'offsetWidth', { value: 120 })
    const select = vi.spyOn(input, 'select')
    function pressSlash(target: HTMLElement) {
      const event = new KeyboardEvent('keydown', { key: '/', bubbles: true, cancelable: true })
      target.dispatchEvent(event)
      return event.defaultPrevented
    }
    async function toggle() {
      const trigger = required(document.querySelector('button[aria-label^="Open profile menu"]'))
      await act(async () => {
        trigger.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true, cancelable: true }))
      })
      const shortcut = required(document.querySelector<HTMLElement>('[role="menuitemcheckbox"]'))
      expect(shortcut.textContent).toContain('Use / to search Boxes and Secrets')
      await act(async () => shortcut.click())
      expect(document.querySelector('[role="menu"]')).toBeNull()
      await vi.waitFor(() => expect(document.activeElement).toBe(trigger))
    }
    expect(pressSlash(document.body)).toBe(false)
    expect(select).not.toHaveBeenCalled()
    await toggle()
    expect(localStorage.getItem('boxlite-box-search-shortcut')).toBe('true')
    expect(pressSlash(input)).toBe(false)
    expect(pressSlash(document.body)).toBe(true)
    expect(select).toHaveBeenCalledOnce()
    await toggle()
    expect(pressSlash(document.body)).toBe(false)
    expect(localStorage.getItem('boxlite-box-search-shortcut')).toBe('false')
  })

  it('offers Privacy and Quickstart without personal invitations in the profile menu', async () => {
    const host = document.createElement('div')
    document.body.appendChild(host)
    act(() => {
      root = createRoot(host)
      root.render(
        <MemoryRouter initialEntries={['/dashboard/boxes']}>
          <ConsoleNavigation isBannerVisible={false} />
        </MemoryRouter>,
      )
    })

    const trigger = document.querySelector<HTMLButtonElement>('button[aria-label^="Open profile menu"]')
    // Radix opens menus on pointerdown; jsdom has no PointerEvent, and React reads only `button`.
    await act(async () =>
      trigger?.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true, cancelable: true, button: 0 })),
    )

    const invitations = document.querySelector('a[role="menuitem"][href="/dashboard/user/invitations"]')
    expect(invitations).toBeNull()
    expect(document.querySelector('a[role="menuitem"][href="/dashboard/user/privacy"]')?.textContent).toBe('Privacy')
    expect(document.querySelector('a[role="menuitem"][href="/dashboard/quickstart"]')?.textContent).toContain(
      'Quickstart',
    )
  })

  it.each([
    ['keys', 'API Keys'],
    ['boxes', 'Boxes'],
  ])('closes the drawer after selecting %s', async (path, label) => {
    await openDrawer()
    const link = document.querySelector<HTMLAnchorElement>(`[role="dialog"] nav a[href="/dashboard/${path}"]`)
    expect(link?.textContent).toContain(label)
    await act(async () => required(link).click())
    expect(document.querySelector('[role="dialog"]')).toBeNull()
  })

  it('reveals the single organization ID on activation without switching', async () => {
    renderRoute('/dashboard/boxes')
    const label = required(document.querySelector<HTMLElement>('.workspace-organization [data-slot="tooltip-trigger"]'))
    await act(async () => label.click())
    expect(document.querySelector('[role="tooltip"]')?.textContent ?? '').toContain(organizationState.personal.id)
    expect(document.querySelector('[aria-label^="Switch organization"]')).toBeNull()
  })

  it('reveals the single organization name and ID on focus without offering a switch', async () => {
    renderRoute('/dashboard/boxes')
    const label = required(document.querySelector<HTMLElement>('.workspace-organization [data-slot="tooltip-trigger"]'))
    expect(document.querySelector('[aria-label^="Switch organization"]')).toBeNull()
    expect(label.textContent).toBe(organizationState.personal.name)
    expect(label.tabIndex).toBe(0)
    await act(async () => label.focus())
    await vi.waitFor(() => {
      const tooltip = required(document.querySelector('[role="tooltip"]'))
      expect(tooltip.textContent).toContain(organizationState.personal.name)
      expect(tooltip.textContent).toContain(organizationState.personal.id)
    })
  })

  it('shows the global switcher with complete IDs and removes the profile organization list', async () => {
    organizationState.organizations = [
      { id: 'org-1', name: 'Default Organization', isDefaultForAuthenticatedUser: true },
      { id: 'org-2', name: 'Acme', isDefaultForAuthenticatedUser: false },
    ]
    const host = document.createElement('div')
    document.body.appendChild(host)
    act(() => {
      root = createRoot(host)
      root.render(
        <MemoryRouter initialEntries={['/dashboard/boxes']}>
          <ConsoleNavigation isBannerVisible={false} />
        </MemoryRouter>,
      )
    })

    const trigger = document.querySelector<HTMLButtonElement>('button[aria-label^="Open profile menu"]')
    // Radix opens menus on pointerdown; jsdom has no PointerEvent, and React reads only `button`.
    await act(async () =>
      trigger?.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true, cancelable: true, button: 0 })),
    )

    const items = [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')]
    expect(items.some((item) => item.textContent?.includes('Acme'))).toBe(false)
    await act(async () => document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true })))
    const switcher = required(
      document.querySelector<HTMLButtonElement>('button[aria-label="Switch organization: Default Organization"]'),
    )
    await act(async () => switcher.click())
    const dialog = required(document.querySelector('[role="dialog"]'))
    const title = document.getElementById(dialog.getAttribute('aria-labelledby') ?? '')
    expect(title?.textContent).toBe('Organizations')
    expect(dialog.textContent).toContain('Default Organizationorg-1')
    expect(dialog.textContent).toContain('Acmeorg-2')
    expect(dialog.querySelector('[aria-current="true"]')?.textContent).toContain('org-1')
  })
})
