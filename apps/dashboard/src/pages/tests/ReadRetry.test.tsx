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

  it('keeps the later deadline when overlapping Audit filters are rate limited out of order', async () => {
    const first = Promise.withResolvers<never>()
    audit.mockReturnValueOnce(first.promise).mockRejectedValueOnce(limited(12))
    await render(<AuditLogsView target={{ type: 'box', id: 'one' }} />)
    await render(<AuditLogsView target={{ type: 'box', id: 'two' }} />)
    await advance(1000)
    await act(async () => first.reject(limited(2)))
    await advance(10_999)
    expect(audit).toHaveBeenCalledTimes(2)
    await advance(1)
    expect(audit).toHaveBeenCalledTimes(3)
    expect(audit.mock.lastCall?.[8]).toBe('two')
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
