// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, it, vi } from 'vitest'
import { getBoxesQueryKey, useBoxes, type BoxQueryParams } from '../useBoxes'

const api = vi.hoisted(() => ({ listBoxesPaginated: vi.fn(), getBox: vi.fn() }))
vi.mock('@/hooks/useApi', () => ({ useApi: () => ({ boxApi: api }) }))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({ selectedOrganization: { id: 'org-a' } }),
}))

it('includes an exact UUID match outside the current page once', async () => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  const id = '6c41c643-a512-476c-87b2-c23bc6c64e39'
  const params: BoxQueryParams = { page: 1, pageSize: 25, filters: { idOrName: id } }
  const key = getBoxesQueryKey('org-a', params)
  api.listBoxesPaginated.mockResolvedValue({ data: { items: [], total: 0 } })
  api.getBox.mockResolvedValue({ data: { id } })

  function Probe() {
    const { data } = useBoxes(key, params)
    return <output>{data && `${data.total} ${data.items.map((box) => box.id).join()}`}</output>
  }
  const host = document.createElement('div')
  const root = createRoot(host)
  const client = new QueryClient()
  try {
    await act(async () =>
      root.render(
        <QueryClientProvider client={client}>
          <Probe />
        </QueryClientProvider>,
      ),
    )
    await vi.waitFor(() => expect(host.textContent?.trim()).toBe(`1 ${id}`))
    expect(api.getBox).toHaveBeenCalledWith(id, 'org-a')
  } finally {
    act(() => root.unmount())
    client.clear()
  }
})
