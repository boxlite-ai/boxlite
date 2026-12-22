/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { expect, it, vi } from 'vitest'
import { useBoxes } from './useBoxes'

const id = '36cd067d-f10e-4591-a6a3-c5919baa9d68'
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({ selectedOrganization: { id: 'org' } }),
}))
vi.mock('@/hooks/useApi', () => ({
  useApi: () => ({
    boxApi: {
      listBoxesPaginated: async () => ({ data: { items: [], total: 0 } }),
      getBox: async () => ({ data: { id, state: 'stopped' } }),
    },
  }),
}))
vi.mock('@tanstack/react-query', () => ({ useQuery: (options: { queryFn: () => unknown }) => options.queryFn() }))

it('applies the status filter to the exact ID lookup too', async () => {
  const result = await useBoxes([], { page: 1, pageSize: 10, filters: { idOrName: id, states: ['started'] } })
  expect(result).toMatchObject({ items: [], total: 0 })
})

it('includes an exact match for any checked status on the first page only', async () => {
  const filters = { idOrName: id, states: ['started' as const, 'stopped' as const] }
  expect(await useBoxes([], { page: 1, pageSize: 10, filters })).toMatchObject({ items: [{ id }], total: 1 })
  expect(await useBoxes([], { page: 2, pageSize: 10, filters })).toMatchObject({ items: [], total: 0 })
})
