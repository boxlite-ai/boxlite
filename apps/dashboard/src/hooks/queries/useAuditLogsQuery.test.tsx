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

  function Probe({ boxId }: { boxId: string }) {
    const query = useAuditLogsQuery({ page: 1, pageSize: 25, target: { type: 'box', id: boxId } })
    return <div>{query.data?.items.map((log) => log.targetId).join(',') ?? 'none'}</div>
  }

  async function render(boxId: string) {
    act(() =>
      root.render(
        <QueryClientProvider client={client}>
          <Probe boxId={boxId} />
        </QueryClientProvider>,
      ),
    )
    await act(async () => {
      await vi.waitFor(() => expect(client.isFetching()).toBe(0))
      await new Promise((resolve) => setTimeout(resolve, 0))
    })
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
    await render('box-a')
    expect(host.textContent).toBe('box-a')

    await render('box-b')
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
})
