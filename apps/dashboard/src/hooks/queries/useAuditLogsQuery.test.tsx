// @vitest-environment jsdom
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { useAuditLogsQuery } from './useAuditLogsQuery'

const getOrganizationAuditLogs = vi.hoisted(() => vi.fn())
vi.mock('../useApi', () => ({ useApi: () => ({ auditApi: { getOrganizationAuditLogs } }) }))
vi.mock('../useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({ selectedOrganization: { id: 'org-1' } }),
}))

describe('useAuditLogsQuery', () => {
  let client: QueryClient
  let root: ReturnType<typeof createRoot>
  let host: HTMLDivElement

  function Probe({ params }: { params: Parameters<typeof useAuditLogsQuery>[0] }) {
    const query = useAuditLogsQuery(params)
    return <div>{query.data?.items.map((log) => log.targetId).join(',') ?? 'none'}</div>
  }

  async function render(params: Parameters<typeof useAuditLogsQuery>[0], waitForIdle = true) {
    await act(async () => {
      root.render(
        <QueryClientProvider client={client}>
          <Probe params={params} />
        </QueryClientProvider>,
      )
    })
    if (waitForIdle) {
      await act(async () => {
        await vi.waitFor(() => expect(client.isFetching()).toBe(0))
        await new Promise((resolve) => setTimeout(resolve, 0))
      })
    }
  }

  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    getOrganizationAuditLogs.mockReset().mockImplementation(async (...args: unknown[]) => ({
      data: { items: [{ targetId: args[8] }], total: 1, page: 1, totalPages: 1 },
    }))
    client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity } } })
    host = document.createElement('div')
    root = createRoot(host)
  })

  afterEach(() => {
    act(() => root.unmount())
    client.clear()
  })

  it('keeps each Box apart when switching between Boxes on the same page', async () => {
    await render({ page: 1, pageSize: 25, target: { type: 'box', id: 'box-a' } })
    expect(host.textContent).toBe('box-a')

    await render({ page: 1, pageSize: 25, target: { type: 'box', id: 'box-b' } })
    expect(getOrganizationAuditLogs).toHaveBeenLastCalledWith(
      'org-1',
      1,
      25,
      undefined,
      undefined,
      undefined,
      true,
      'box',
      'box-b',
      undefined,
    )
    expect(host.textContent).toBe('box-b')
  })

  it('keeps previous rows when paging within one filter scope, and drops them when the scope changes', async () => {
    let resolveNext!: (value: unknown) => void
    const deferred = () =>
      new Promise((resolve) => {
        resolveNext = resolve
      })

    getOrganizationAuditLogs.mockReset().mockResolvedValueOnce({
      data: { items: [{ targetId: 'key-1' }], total: 2, page: 1, totalPages: 2, nextToken: 'cursor-2' },
    })

    await render({ page: 1, pageSize: 25, target: { type: 'api_key' } })
    expect(host.textContent).toBe('key-1')

    getOrganizationAuditLogs.mockImplementationOnce(deferred)
    await render({ page: 2, pageSize: 25, cursor: 'cursor-2', target: { type: 'api_key' } }, false)
    expect(host.textContent).toBe('key-1')

    await act(async () => {
      resolveNext({ data: { items: [{ targetId: 'key-2' }], total: 2, page: 2, totalPages: 2 } })
      await vi.waitFor(() => expect(host.textContent).toBe('key-2'))
    })

    getOrganizationAuditLogs.mockImplementationOnce(deferred)
    await render({ page: 1, pageSize: 25, target: { type: 'box' } }, false)
    expect(host.textContent).toBe('none')

    await act(async () => {
      resolveNext({ data: { items: [{ targetId: 'box-1' }], total: 1, page: 1, totalPages: 1 } })
      await vi.waitFor(() => expect(host.textContent).toBe('box-1'))
    })
  })
})
