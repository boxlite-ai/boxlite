// @vitest-environment jsdom
/*
 * Modified by BoxLite AI, 2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { OrganizationsContext, type IOrganizationsContext } from '@/contexts/OrganizationsContext'
import { handleApiError } from '@/lib/error-handling'
import { QueryClient, QueryClientProvider, keepPreviousData } from '@tanstack/react-query'
import { act, StrictMode, Suspense, useContext, useEffect, useRef, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { ErrorBoundary } from 'react-error-boundary'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { OrganizationsProvider } from './OrganizationsProvider'

const auth = vi.hoisted(() => ({ user: { profile: { sub: 'first' } } }))
let organizationsApiMock: { listOrganizations: ReturnType<typeof vi.fn> }

vi.mock('react-oidc-context', () => ({ useAuth: () => auth }))
vi.mock('@/lib/error-handling', () => ({ handleApiError: vi.fn() }))
vi.mock('@/hooks/useApi', () => ({
  useApi: () => ({
    organizationsApi: organizationsApiMock,
  }),
}))

function RefreshProbe() {
  const context = useContext(OrganizationsContext)
  const didRefresh = useRef(false)

  if (!context) {
    throw new Error('OrganizationsContext missing')
  }

  useEffect(() => {
    if (didRefresh.current) {
      return
    }

    didRefresh.current = true
    void context.refreshOrganizations('org-renamed')
  }, [context])

  return <div>{context.organizations.map((org) => org.name).join(', ')}</div>
}

async function flushReactWork() {
  await act(async () => {
    await Promise.resolve()
    await new Promise((resolve) => setTimeout(resolve, 0))
  })
}

describe('OrganizationsProvider', () => {
  let root: Root | null = null
  let client: QueryClient

  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    localStorage.clear()
    vi.mocked(handleApiError).mockClear()
    auth.user.profile.sub = 'first'
    organizationsApiMock = { listOrganizations: vi.fn() }
    client = new QueryClient({ defaultOptions: { queries: { placeholderData: keepPreviousData } } })
    root = createRoot(document.body.appendChild(document.createElement('div')))
  })

  afterEach(() => {
    act(() => {
      root?.unmount()
    })
    root = null
    client.clear()
    document.body.innerHTML = ''
    vi.restoreAllMocks()
  })

  async function render(children: ReactNode) {
    await act(async () =>
      root?.render(
        <StrictMode>
          <ErrorBoundary fallback="failed">
            <QueryClientProvider client={client}>
              <Suspense fallback="suspended">
                <OrganizationsProvider key={auth.user.profile.sub}>{children}</OrganizationsProvider>
              </Suspense>
            </QueryClientProvider>
          </ErrorBoundary>
        </StrictMode>,
      ),
    )
  }

  async function expectContent(text: string) {
    await vi.waitFor(async () => {
      await flushReactWork()
      expect(document.body.textContent).toBe(text)
    })
  }

  it('waits for organizations without suspending startup and distinguishes an empty list', async () => {
    let complete!: () => void
    organizationsApiMock.listOrganizations.mockReturnValueOnce(
      new Promise((resolve) => {
        complete = () => resolve({ data: [] })
      }),
    )
    await render(
      <OrganizationsContext.Consumer>{(value) => value?.organizations.length}</OrganizationsContext.Consumer>,
    )
    expect(document.body.textContent).toBe('Loading your session…')
    await act(async () => complete())
    await expectContent('0')
    expect(organizationsApiMock.listOrganizations).toHaveBeenCalledOnce()
  })

  it('keeps the previous account hidden when the next organization request fails', async () => {
    organizationsApiMock.listOrganizations
      .mockResolvedValueOnce({ data: [{ name: 'First Org' }] })
      .mockRejectedValueOnce(new Error('unavailable'))
    const list = (
      <OrganizationsContext.Consumer>{(value) => value?.organizations[0].name}</OrganizationsContext.Consumer>
    )
    await render(list)
    await expectContent('First Org')
    auth.user.profile.sub = 'second'
    await render(list)
    await expectContent('failed')
    expect(organizationsApiMock.listOrganizations).toHaveBeenCalledTimes(2)
  })

  it.each(['success', 'failure'])('isolates a pending %s on a same-account remount', async (outcome) => {
    const old = Promise.withResolvers<unknown>()
    organizationsApiMock.listOrganizations.mockReturnValueOnce(old.promise)
    const list = (
      <OrganizationsContext.Consumer>{(value) => value?.organizations[0].name}</OrganizationsContext.Consumer>
    )
    await render(list)
    expect(organizationsApiMock.listOrganizations).toHaveBeenCalledOnce()
    await act(async () => root?.render(null))
    organizationsApiMock = { listOrganizations: vi.fn().mockResolvedValue({ data: [{ name: 'Current' }] }) }
    await render(list)
    await act(async () => {
      if (outcome === 'success') old.resolve({ data: [{ name: 'Obsolete' }] })
      else old.reject(new Error('old request'))
    })
    await vi.waitFor(async () => {
      await flushReactWork()
      expect([document.body.textContent, vi.mocked(handleApiError).mock.calls.length]).toEqual(['Current', 0])
    })
    expect(organizationsApiMock.listOrganizations).toHaveBeenCalledOnce()
  })

  it.each(['a newer refresh', 'unmount'])('ignores a late organization list after %s', async (action) => {
    const old = Promise.withResolvers<unknown>()
    organizationsApiMock.listOrganizations
      .mockResolvedValueOnce({ data: [{ name: 'Initial' }] })
      .mockReturnValueOnce(old.promise)
      .mockResolvedValueOnce({ data: [{ name: 'Newer' }] })
    let refresh!: IOrganizationsContext['refreshOrganizations']
    await render(
      <OrganizationsContext.Consumer>
        {(value) => {
          if (!value) throw new Error('OrganizationsContext missing')
          refresh = value.refreshOrganizations
          return value.organizations[0].name
        }}
      </OrganizationsContext.Consumer>,
    )
    await expectContent('Initial')
    const first = refresh('older')
    if (action === 'unmount') await act(async () => root?.render(null))
    else await act(async () => refresh('newer'))
    await act(async () => {
      old.resolve({ data: [{ name: 'Older' }] })
      await first
    })
    expect([document.body.textContent, localStorage.getItem('SelectedOrganizationId')]).toEqual(
      action === 'unmount' ? ['', null] : ['Newer', 'newer'],
    )
  })

  it('refreshes organization state without forcing a page reload', async () => {
    organizationsApiMock.listOrganizations
      .mockResolvedValueOnce({
        data: [{ id: 'org-original', name: 'Original Org', isDefaultForAuthenticatedUser: true }],
      })
      .mockResolvedValueOnce({
        data: [{ id: 'org-renamed', name: 'Renamed Org', isDefaultForAuthenticatedUser: true }],
      })

    await render(<RefreshProbe />)
    await expectContent('Renamed Org')
    expect(localStorage.getItem('SelectedOrganizationId')).toBe('org-renamed')
    expect(organizationsApiMock.listOrganizations).toHaveBeenCalledTimes(2)
  })
})
