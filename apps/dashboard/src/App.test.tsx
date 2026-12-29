// @vitest-environment jsdom
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import React, { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { createPath, MemoryRouter, Outlet, useLocation, useParams } from 'react-router-dom'
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest'
import App from './App'

vi.mock('@/components/OrganizationExperience', () => ({
  OrganizationGate: ({ children }: { children: React.ReactNode }) => children,
}))

// The route table is what is under test, so everything it mounts around a page
// is a pass-through and every page is a marker naming itself.
vi.mock('react-oidc-context', () => ({
  useAuth: () => ({ error: undefined, isAuthenticated: false, user: undefined, removeUser: vi.fn() }),
}))
vi.mock('posthog-js/react', () => ({ usePostHog: () => undefined }))
vi.mock('./hooks/useConfig', () => ({ useConfig: () => ({ agentsConsoleEnabled: agents.enabled }) }))

const { agents, passThrough, registration, organizationMount, notificationMount } = vi.hoisted(() => ({
  agents: { enabled: undefined as boolean | undefined },
  passThrough: ({ children }: { children?: React.ReactNode }) => children,
  registration: { required: false },
  organizationMount: vi.fn(),
  notificationMount: vi.fn(),
}))
vi.mock('./providers/ApiProvider', () => ({ ApiProvider: passThrough }))
vi.mock('./components/RegistrationGate', () => ({
  RegistrationGate: ({ children }: { children: React.ReactNode }) =>
    registration.required ? <p>Registration required</p> : children,
}))
vi.mock('@/providers/OrganizationsProvider', () => ({
  OrganizationsProvider: ({ children }: { children: React.ReactNode }) => {
    organizationMount()
    return children
  },
}))
vi.mock('@/providers/SelectedOrganizationProvider', () => ({ SelectedOrganizationProvider: passThrough }))
vi.mock('./providers/RegionsProvider', () => ({ RegionsProvider: passThrough }))
vi.mock('@/providers/NotificationSocketProvider', () => ({
  NotificationSocketProvider: ({ children }: { children: React.ReactNode }) => {
    notificationMount()
    return children
  },
}))
vi.mock('./providers/BoxSessionProvider', () => ({ BoxSessionProvider: passThrough }))
vi.mock('./components/Banner', () => ({ BannerProvider: passThrough }))

vi.mock('./pages/Dashboard', () => ({ default: () => <Outlet /> }))
vi.mock('./pages/LandingPage', () => ({ default: () => <p>landing page</p> }))
vi.mock('./pages/Logout', () => ({ default: () => <p>logout page</p> }))
vi.mock('./pages/NotFound', () => ({ default: () => <p>not found page</p> }))
vi.mock('./pages/Boxes', () => ({
  default: function BoxesMarker() {
    return <p>boxes page at {useLocation().pathname}</p>
  },
}))
vi.mock('./pages/ImagesPage', () => ({
  default: function ImagesMarker({ tab }: { tab: string }) {
    return <p>images page, {tab} tab</p>
  },
}))
vi.mock('./pages/Agents', () => ({ default: () => <p>agents page</p> }))
vi.mock('./pages/Agent', () => ({ default: () => <p>agent page</p> }))
vi.mock('./pages/AgentAccounts', () => ({ default: () => <p>agent accounts page</p> }))
vi.mock('./pages/Domains', () => ({ default: () => <p>domains page</p> }))
vi.mock('./pages/Billing', () => ({
  default: function BillingMarker() {
    return <p>{createPath(useLocation())}</p>
  },
}))
vi.mock('@/components/ProductAnalyticsPreferences', () => ({
  ProductAnalyticsSettings: function PrivacyMarker() {
    return <p>privacy at {createPath(useLocation())}</p>
  },
}))
vi.mock('./pages/ImageDetails', () => ({
  default: function ImageDetailsMarker() {
    return <p>image details page for {useParams().idOrRef}</p>
  },
}))
vi.mock('@/pages/OrganizationSettings', () => ({
  default: function OrganizationMarker() {
    const location = useLocation()
    return <p>organization page at {location.pathname + location.search}</p>
  },
}))

describe('App routes', () => {
  let root: Root | null = null

  beforeAll(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
  })

  afterEach(() => {
    act(() => root?.unmount())
    root = null
    document.body.innerHTML = ''
    registration.required = false
    agents.enabled = undefined
    organizationMount.mockClear()
    notificationMount.mockClear()
    vi.unstubAllGlobals()
  })

  async function renderAt(path: string) {
    const host = document.createElement('div')
    document.body.appendChild(host)
    root = createRoot(host)
    act(() => {
      root?.render(
        <React.StrictMode>
          <MemoryRouter initialEntries={[path]}>
            <App />
          </MemoryRouter>
        </React.StrictMode>,
      )
    })
    // The pages are lazy chunks: let the dynamic imports settle.
    for (let i = 0; i < 3; i += 1) {
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 0))
      })
    }
    return document.body.textContent
  }

  it.each([
    ['/docs', 'https://docs.boxlite.ai'],
    ['/slack', 'https://go.boxlite.ai/discord'],
  ])('opens %s in the current tab without loading the dashboard', async (path, url) => {
    const replace = vi.fn()
    const open = vi.fn()
    vi.stubGlobal('location', { replace, href: path })
    vi.stubGlobal('open', open)
    await renderAt(path + '?next=https://example.org')
    expect(replace).toHaveBeenCalledExactlyOnceWith(url)
    expect(open).not.toHaveBeenCalled()
    expect(organizationMount).not.toHaveBeenCalled()
  })

  // A dashboard path without its own route ends on the box list (hidden) or on
  // not-found (unknown); the catalog is reachable only if both of its paths
  // mount their pages.
  it('opens the image catalog', async () => {
    expect(await renderAt('/dashboard/images')).toBe('images page, images tab')
  })

  it.each([
    ['/dashboard/agents', 'agents page'],
    ['/dashboard/agents/starting/start-1', 'agent page'],
    ['/dashboard/agents/box-1/agent-1', 'agent page'],
    ['/dashboard/agent-accounts', 'agent accounts page'],
  ])('opens %s only when Agents is on', async (path, text) => {
    expect(await renderAt(path)).not.toContain(text)
    act(() => root?.unmount())
    document.body.innerHTML = ''
    agents.enabled = true
    expect(await renderAt(path)).toBe(text)
  })

  it('keeps organization and notification providers behind registration', async () => {
    registration.required = true
    expect(await renderAt('/dashboard/boxes?template=python')).toBe('Registration required')
    expect(organizationMount).not.toHaveBeenCalled()
    expect(notificationMount).not.toHaveBeenCalled()
  })

  it('opens Domains as a peer dashboard page', async () => {
    expect(await renderAt('/dashboard/domains')).toBe('domains page')
  })

  // `registries` is a static segment under the same prefix as `:idOrRef`; it
  // must reach its tab rather than read as an image named "registries".
  it('opens private registries as the second tab of Images', async () => {
    expect(await renderAt('/dashboard/images/registries')).toBe('images page, registries tab')
  })

  it('sends the old registries path to its tab', async () => {
    expect(await renderAt('/dashboard/registries')).toBe('images page, registries tab')
  })

  it('opens one image by the id in its path', async () => {
    expect(await renderAt('/dashboard/images/img-1')).toBe('image details page for img-1')
  })

  it('still bounces a hidden route to the box list', async () => {
    expect(await renderAt('/dashboard/roles')).toBe('boxes page at /dashboard/boxes')
  })

  it.each(['/dashboard/user/privacy', '/dashboard/settings?tab=settings'])(
    'opens account privacy from %s',
    async (path) => {
      expect(await renderAt(path)).toBe('privacy at /dashboard/user/privacy')
    },
  )

  it.each(['/dashboard/billing/wallet', '/dashboard/billing/wallet?tab=plans&code=unused#history'])(
    'selects Wallet without forwarding a claim from %s',
    async (path) => {
      expect(await renderAt(path)).toBe('/dashboard/billing?tab=wallet')
    },
  )

  it.each(['/dashboard/billing', '/dashboard/billing?tab=wallet&code=SAVE'])('preserves canonical %s', async (path) => {
    expect(await renderAt(path)).toBe(path)
  })

  it('treats the retired account settings path as unknown', async () => {
    expect(await renderAt('/dashboard/user/account-settings')).toBe('not found page')
  })

  it('redirects the legacy members route to the Organization Member tab', async () => {
    expect(await renderAt('/dashboard/members')).toBe('organization page at /dashboard/settings?tab=member')
  })
})
