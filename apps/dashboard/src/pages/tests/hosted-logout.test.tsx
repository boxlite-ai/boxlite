// @vitest-environment jsdom
// @vitest-environment-options {"url": "https://app.boxlite.ai/"}
/* Copyright BoxLite AI, 2026 · SPDX-License-Identifier: AGPL-3.0 */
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
  policy.content = 'no-referrer'
  document.head.append(policy)
  localStorage.clear()
  vi.stubGlobal('fetch', async () =>
    Response.json({ issuer: 'https://idp.example/', end_session_endpoint: 'https://idp.example/logout' }),
  )
  client.setQueryData(queryKeys.config.all, {
    oidc: { issuer: 'https://idp.example/', clientId: 'console' },
  })
})
afterEach(() => {
  policy.remove()
  vi.unstubAllGlobals()
  vi.clearAllMocks()
  client.clear()
})

// Leave OIDC state generation and consumption to the real provider.
async function visit(path: string) {
  const location = Object.assign(new URL(path, 'https://app.boxlite.ai'), { assign, replace })
  vi.stubGlobal('location', location)
  vi.stubGlobal('self', { location })
  const root = createRoot(container)
  await act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        <ConfigProvider>
          <MemoryRouter initialEntries={[path]}>{path === '/logout' ? <Logout /> : <LandingPage />}</MemoryRouter>
        </ConfigProvider>
      </QueryClientProvider>,
    ),
  )
  const text = container.textContent
  act(() => root.unmount())
  return text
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
  expect(await visit(callback)).toContain('Sign in')
  expect(assign).toHaveBeenCalledOnce()
  expect(replace).toHaveBeenCalledOnce()
})

it('rejects a hosted return with unrelated logout state', () => {
  markJustLoggedOut()
  vi.stubGlobal('location', Object.assign(new URL('https://app.boxlite.ai/?state=opaque'), { replace }))
  expect(() => finishLogout({ userState: 'unrelated' })).toThrow('Unexpected sign-out response')
  expect(replace).not.toHaveBeenCalled()
})

it.each(['/', '/?state=unknown', '/?error=access_denied&state=unknown', '/?code=invalid&state=unknown'])(
  'keeps unmatched returns local at %s',
  async (path) => {
    markJustLoggedOut()
    expect(await visit(path)).toContain('Sign in')
    expect(assign).not.toHaveBeenCalled()
    expect(replace).not.toHaveBeenCalled()
  },
)
