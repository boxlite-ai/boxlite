// @vitest-environment jsdom
// @vitest-environment-options {"url": "https://app.boxlite.ai/"}
/* Copyright BoxLite AI, 2026 · SPDX-License-Identifier: AGPL-3.0 */
import { webcrypto } from 'node:crypto'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { MemoryRouter } from 'react-router-dom'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { finishLogout, getSignInIntent, markJustLoggedOut } from '@/lib/auth-session'
import { ConfigProvider } from '@/providers/ConfigProvider'
import LandingPage from '../LandingPage'
import Logout from '../Logout'

const assign = vi.fn()
const policy = document.createElement('meta')
policy.name = 'referrer'
const replace = vi.fn(() => policy.content)
const client = new QueryClient()
const container = document.createElement('div')

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true })
  sessionStorage.clear()
  window.history.replaceState({ idx: 1 }, '', '/')
  vi.stubGlobal('crypto', webcrypto)
  policy.content = 'no-referrer'
  document.head.append(policy)
  localStorage.clear()
  vi.stubGlobal('fetch', async () =>
    Response.json({
      issuer: 'https://idp.example/',
      authorization_endpoint: 'https://idp.example/authorize',
      end_session_endpoint: 'https://idp.example/logout',
    }),
  )
  client.setQueryData(queryKeys.config.all, {
    oidc: { issuer: 'https://idp.example/', clientId: 'console' },
  })
})
afterEach(() => {
  policy.remove()
  vi.unstubAllGlobals()
  vi.clearAllMocks()
  vi.restoreAllMocks()
  client.clear()
})

// Leave OIDC state generation and consumption to the real provider.
async function visit(path: string, inspect?: () => Promise<void>) {
  const location = Object.assign(new URL(path, 'https://app.boxlite.ai'), { assign, replace })
  vi.stubGlobal('location', location)
  vi.stubGlobal('self', { location })
  const root = createRoot(container)
  await act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        <ConfigProvider>
          <MemoryRouter initialEntries={[path]}>
            {location.pathname === '/logout' ? <Logout /> : <LandingPage />}
          </MemoryRouter>
        </ConfigProvider>
      </QueryClientProvider>,
    ),
  )
  try {
    await inspect?.()
    return container.textContent
  } finally {
    act(() => root.unmount())
  }
}

it('returns to the homepage only once through a matching hosted logout callback', async () => {
  await visit('/logout')
  expect(assign).toHaveBeenCalledOnce()
  const request = new URL(assign.mock.calls[0][0])
  expect(request.searchParams.get('post_logout_redirect_uri')).toBe('https://app.boxlite.ai')
  const state = request.searchParams.get('state')
  expect(state).toBeTruthy()
  expect(replace).not.toHaveBeenCalled()
  const callback = '/?state=' + state
  expect(await visit(callback)).toContain('Loading')
  expect(replace).toHaveBeenCalledExactlyOnceWith('https://boxlite.ai/')
  expect(replace).toHaveReturnedWith('no-referrer')
  expect(policy.content).toBe('no-referrer')
  expect(getSignInIntent()?.signedOut).toBe(true)
  expect(await visit(callback)).toContain('Sign-out couldn’t be confirmed')
  expect(assign).toHaveBeenCalledOnce()
  expect(replace).toHaveBeenCalledOnce()
})

it('rejects a hosted return with unrelated logout state', () => {
  markJustLoggedOut()
  vi.stubGlobal('location', Object.assign(new URL('https://app.boxlite.ai/?state=opaque'), { replace }))
  expect(() => finishLogout({ userState: 'unrelated' })).toThrow('Unexpected sign-out response')
  expect(replace).not.toHaveBeenCalled()
})

it.each(['/?state=unknown', '/?error=access_denied&state=unknown', '/?code=invalid&state=unknown'])(
  'keeps unmatched returns local at %s',
  async (path) => {
    markJustLoggedOut()
    expect(await visit(path)).toContain(
      path === '/?state=unknown' ? 'Sign-out couldn’t be confirmed' : 'Sign in to BoxLite',
    )
    expect(assign).not.toHaveBeenCalled()
    expect(replace).not.toHaveBeenCalled()
  },
)

const invitation = '/dashboard/user/invitations?id=inv-123#accept'
async function expectHostedLogin() {
  await vi.waitFor(() => expect(assign).toHaveBeenCalledOnce())
  expect(new URL(assign.mock.calls[0][0]).pathname).toBe('/authorize')
}
it.each([invitation, '/logout?switch=1'])('goes home on cached Back from sign-in at %s', async (path) => {
  await visit(path, async () => {
    await expectHostedLogin()
    await act(async () => window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: false })))
    expect(replace).not.toHaveBeenCalled()
    await act(async () => window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true })))
    await act(async () => window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true })))
    expect(replace).toHaveBeenCalledExactlyOnceWith('https://boxlite.ai/')
    if (path === invitation) expect(getSignInIntent()).toBeNull()
    else expect(getSignInIntent()).toEqual({ signedOut: true, returnTo: '/dashboard' })
    expect(assign).toHaveBeenCalledOnce()
    if (path === invitation) expect(window.history.state.idx).toBe(1)
  })
})

it('goes home on uncached Back to the sign-in entry without replaying login', async () => {
  await visit(invitation, expectHostedLogin)
  vi.stubGlobal(
    'performance',
    Object.create(performance, { getEntriesByType: { value: () => [{ type: 'back_forward' }] } }),
  )
  await visit(invitation)
  expect(replace).toHaveBeenCalledExactlyOnceWith('https://boxlite.ai/')
  expect(assign).toHaveBeenCalledOnce()
  expect(getSignInIntent()).toBeNull()
})

it('validates a real cancellation callback and sends no parameters home', async () => {
  await visit(invitation, expectHostedLogin)
  const state = new URL(assign.mock.calls[0][0]).searchParams.get('state')
  expect(state).toBeTruthy()
  window.history.replaceState({}, '', '/')
  const message = await visit('/?error=access_denied&state=' + state, async () => {
    // Reading the saved authorization request recomputes its challenge asynchronously.
    await vi.waitFor(async () => {
      await act(async () => {})
      expect(replace).toHaveBeenCalledOnce()
    })
  })
  expect(replace).toHaveBeenCalledExactlyOnceWith('https://boxlite.ai/')
  expect(message).not.toContain('Sign in to BoxLite')
  expect(getSignInIntent()).toBeNull()
})

it('keeps the error visible after a policy denial even when the browser restores the page', async () => {
  await visit(invitation, expectHostedLogin)
  const state = new URL(assign.mock.calls[0][0]).searchParams.get('state')
  window.history.replaceState({}, '', '/')
  const text = await visit('/?error=access_denied&error_description=blocked&state=' + state, async () => {
    await vi.waitFor(async () => {
      await act(async () => {})
      expect(container.querySelector('[role="alert"]')).not.toBeNull()
    })
    await act(async () => window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true })))
  })
  expect(text).toContain('We couldn’t sign you in')
  expect(getSignInIntent()?.returnTo).toBe(invitation)
  expect(replace).not.toHaveBeenCalled()
  expect(assign).toHaveBeenCalledOnce()
})

it.each(['Back', 'Cancel'])('still requires login after unconfirmed logout and %s', async (action) => {
  markJustLoggedOut('/dashboard/keys')
  await visit('/?state=unknown')
  expect(assign).not.toHaveBeenCalled()
  expect(replace).not.toHaveBeenCalled()
  await visit(invitation, async () => {
    await expectHostedLogin()
    expect(new URL(assign.mock.calls[0][0]).searchParams.get('prompt')).toBe('login')
    if (action === 'Back') {
      await act(async () => window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true })))
    }
  })
  if (action === 'Cancel') {
    const state = new URL(assign.mock.calls[0][0]).searchParams.get('state')
    window.history.replaceState({}, '', '/')
    await visit('/?error=access_denied&state=' + state, async () => {
      await vi.waitFor(async () => {
        await act(async () => {})
        expect(replace).toHaveBeenCalledOnce()
      })
    })
  }
  expect(replace).toHaveBeenCalledExactlyOnceWith('https://boxlite.ai/')
  assign.mockClear()
  window.history.replaceState({}, '', '/')
  await visit('/', expectHostedLogin)
  expect(new URL(assign.mock.calls[0][0]).searchParams.get('prompt')).toBe('login')
  expect(getSignInIntent()).toEqual({ signedOut: true, returnTo: '/dashboard' })
})
