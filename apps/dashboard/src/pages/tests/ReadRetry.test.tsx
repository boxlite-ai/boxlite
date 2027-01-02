// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { BoxliteError } from '@/api/errors'
import { RunnersPanel } from '@/components/ci/RunnersPanel'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { queryClient } from '@/providers/QueryProvider'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { fireEvent, screen } from '@testing-library/dom'
import { EventEmitter } from 'node:events'
import { act, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter } from 'react-router-dom'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import Apps from '../Apps'
import { AuditLogsView } from '../AuditLogs'

const apps = vi.fn()
const audit = vi.fn()
const runners = vi.fn()
const socket = Object.assign(new EventEmitter(), { connected: true })
let organization: string
vi.mock('@/hooks/useNotificationSocket', () => ({ useNotificationSocket: () => ({ notificationSocket: socket }) }))
vi.mock('@/hooks/useApi', () => ({
  useApi: () => ({
    cloudApps: () => ({ get: (path: string) => (path === '/apps' ? apps() : Promise.resolve({ data: [] })) }),
    auditApi: { getOrganizationAuditLogs: audit },
    getCiRunners: runners,
  }),
}))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: { id: organization, appHostingPermissions: ['read:apps'] },
    organizationMembersStatus: 'ready',
    authenticatedUserHasPermission: () => true,
  }),
}))

describe('Dashboard read retries', () => {
  let root: Root
  let cache: QueryClient
  const limited = (retryAfterSeconds: number) => new BoxliteError('Limited', { statusCode: 429, retryAfterSeconds })
  const button = (name: RegExp) => screen.getByRole<HTMLButtonElement>('button', { name })
  async function advance(ms: number) {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(ms)
    })
  }
  async function render(view: ReactNode) {
    await act(async () =>
      root.render(
        <QueryClientProvider client={cache}>
          <MemoryRouter>{view}</MemoryRouter>
        </QueryClientProvider>,
      ),
    )
    await advance(0)
  }

  beforeEach(() => {
    vi.useFakeTimers()
    vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
    vi.stubGlobal(
      'ResizeObserver',
      class {
        observe() {}
        unobserve() {}
        disconnect() {}
      },
    )
    organization = 'org-a'
    apps.mockReset().mockResolvedValue({ data: [] })
    audit.mockReset().mockResolvedValue({ data: { items: [], total: 0, page: 1, totalPages: 0 } })
    runners.mockReset().mockResolvedValue({ items: [], total: 0, page: 1, totalPages: 0 })
    cache = new QueryClient({ defaultOptions: queryClient.getDefaultOptions() })
    root = createRoot(document.body.appendChild(document.createElement('div')))
  })
  afterEach(() => {
    act(() => root.unmount())
    cache.clear()
    document.body.replaceChildren()
    vi.unstubAllGlobals()
    vi.useRealTimers()
  })

  it('surfaces a wrapped 403 immediately and still lets an explicit retry recover', async () => {
    audit.mockRejectedValueOnce(new BoxliteError('Forbidden', { statusCode: 403 }))
    await render(<AuditLogsView />)
    await advance(7000)
    expect(audit).toHaveBeenCalledTimes(1)
    await act(async () => button(/^Retry$/).click())
    expect(audit).toHaveBeenCalledTimes(2)
  })

  it('holds both the Apps poll and manual retry until Retry-After expires', async () => {
    apps.mockRejectedValueOnce(limited(12))
    await render(<Apps />)
    await advance(11_999)
    expect(apps).toHaveBeenCalledTimes(1)
    expect(button(/Retry/i).disabled).toBe(true)
    await advance(1)
    expect(apps).toHaveBeenCalledTimes(2)
  })

  it('stops an Apps retry sequence at a wrapped 429 and rejects forced reads until the deadline', async () => {
    apps
      .mockRejectedValueOnce({ response: { status: 503 } })
      .mockRejectedValueOnce(new TypeError('Network unavailable'))
      .mockRejectedValueOnce(limited(12))
    await render(<Apps />)
    await advance(3000)
    expect(apps).toHaveBeenCalledTimes(3)
    // An explicit read can bypass the disabled observer.
    const query = cache.getQueryCache().find({ queryKey: queryKeys.apps.list(organization) })
    expect(query?.state.fetchStatus).toBe('idle')
    await act(async () => {
      await expect(query?.fetch()).rejects.toMatchObject({ statusCode: 429 })
    })
    await advance(11_999)
    expect(apps).toHaveBeenCalledTimes(3)
    await advance(1)
    expect(apps).toHaveBeenCalledTimes(4)
  })

  it.each([
    { departure: 'just after', seconds: 12 },
    { departure: 'before', seconds: 720 },
  ])('retains the Apps deadline when leaving $departure a 429 response', async ({ departure, seconds }) => {
    const queryKey = queryKeys.apps.list(organization)
    cache.setQueryDefaults(queryKey, { retry: false })
    const response = Promise.withResolvers<never>()
    apps.mockReturnValueOnce(response.promise)
    await render(<Apps />)
    const pending = cache.getQueryCache().find({ queryKey })?.promise
    if (departure === 'before') {
      await render(null)
      await advance(1)
    }
    await act(async () => {
      response.reject(limited(seconds))
      await pending?.catch(() => undefined)
      // Leave before the next observer notification can update the page.
      if (departure === 'just after') root.render(null)
    })
    await advance(seconds * 1000 - 1)
    await render(<Apps />)
    expect(apps).toHaveBeenCalledTimes(1)
    await advance(1)
    expect(apps).toHaveBeenCalledTimes(2)
  })

  it('keeps Audit refresh and embedded refresh signals within one deadline across remounts', async () => {
    audit.mockRejectedValueOnce(limited(12))
    await render(<AuditLogsView />)
    await advance(1000)
    expect(button(/^Refresh$/).disabled).toBe(true)
    await render(<AuditLogsView refreshSignal={1} />)
    await render(null)
    await render(<AuditLogsView target={{ type: 'box', id: 'changed' }} />)
    await advance(10_999)
    expect(audit).toHaveBeenCalledTimes(1)
    expect(document.body.textContent).not.toContain('No events for this Box')
    await advance(1)
    expect(audit).toHaveBeenCalledTimes(2)
    expect(audit.mock.lastCall?.[8]).toBe('changed')
  })

  it.each([
    { initial: 12, later: 2, remaining: 11 },
    { initial: 2, later: 12, remaining: 12 },
    { initial: 2, later: 2_147_484, remaining: 2_147_484 },
  ])('honors overlapping Audit waits of $initial then $later seconds', async ({ initial, later, remaining }) => {
    const first = Promise.withResolvers<never>()
    audit.mockReturnValueOnce(first.promise).mockRejectedValueOnce(limited(initial))
    await render(<AuditLogsView target={{ type: 'box', id: 'one' }} />)
    await render(<AuditLogsView target={{ type: 'box', id: 'two' }} />)
    await advance(1000)
    await act(async () => first.reject(limited(later)))
    await advance(remaining * 1000 - 1)
    expect(audit).toHaveBeenCalledTimes(2)
    await advance(1)
    expect(audit).toHaveBeenCalledTimes(3)
    expect(audit.mock.lastCall?.[8]).toBe('two')
  })

  const box = (id: string, signal = 0) => <AuditLogsView target={{ type: 'box', id }} refreshSignal={signal} />

  it('refreshes the requested cached Box audit once after the wait, even across a tab change', async () => {
    await render(box('one'))
    await render(box('two'))
    audit.mockRejectedValueOnce(limited(12))
    await render(box('two', 1))
    expect(audit).toHaveBeenCalledTimes(3)

    await render(box('one', 1))
    await render(box('one', 2))
    await render(box('one', 3))
    await render(null)
    await advance(11_999)
    await render(box('one', 3))
    expect(audit).toHaveBeenCalledTimes(3)
    await advance(1)
    expect(audit).toHaveBeenCalledTimes(4)
    expect(audit.mock.lastCall?.[8]).toBe('one')
  })

  it('keeps a queued Box audit refresh when an older read succeeds during the wait', async () => {
    const other = Promise.withResolvers<never>()
    const earlier = Promise.withResolvers<unknown>()
    audit.mockReturnValueOnce(other.promise).mockReturnValueOnce(earlier.promise)
    await render(box('two'))
    await render(box('one'))
    other.reject(limited(12))
    await advance(0)
    await render(box('one', 1))
    earlier.resolve({ data: { items: [], total: 0, page: 1, totalPages: 0 } })
    await advance(11_999)
    expect(audit).toHaveBeenCalledTimes(2)
    await advance(1)
    expect(audit).toHaveBeenCalledTimes(3)
    expect(audit.mock.lastCall?.[8]).toBe('one')
  })

  it('holds runner socket refreshes, invalidations and polling without blocking another organization', async () => {
    runners.mockRejectedValueOnce(limited(12))
    await render(<RunnersPanel />)
    await act(async () => cache.invalidateQueries({ queryKey: ['ci-runners', organization] }))
    socket.emit('box.state.updated')
    await advance(5100)
    expect(runners).toHaveBeenCalledTimes(1)
    expect(button(/Retry/i).disabled).toBe(true)
    organization = 'org-b'
    await render(<RunnersPanel />)
    expect(runners.mock.lastCall?.[0]).toBe('org-b')
    organization = 'org-a'
    await render(<RunnersPanel />)
    act(() => {
      fireEvent.change(screen.getByLabelText('Filter runners'), { target: { value: 'linux' } })
    })
    await advance(6899)
    expect(runners).toHaveBeenCalledTimes(2)
    await advance(1)
    expect(runners).toHaveBeenCalledTimes(3)
    expect(runners.mock.lastCall?.[3]).toBe('linux')
  })
})
