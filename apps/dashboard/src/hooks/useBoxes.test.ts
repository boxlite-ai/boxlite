/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { expect, it, vi } from 'vitest'
import { BoxliteError } from '@/api/errors'
import { useBoxes } from './useBoxes'

const id = '36cd067d-f10e-4591-a6a3-c5919baa9d68'
const listBoxesPaginated = vi.fn(async () => ({ data: { items: [] as { id: string }[], total: 0 } }))
const getBox = vi.fn(async () => ({ data: { id, state: 'stopped' } }))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({ selectedOrganization: { id: 'org' } }),
}))
vi.mock('@/hooks/useApi', () => ({
  useApi: () => ({
    boxApi: {
      listBoxesPaginated,
      getBox,
    },
  }),
}))
vi.mock('@tanstack/react-query', () => ({ useQuery: (options: { queryFn: () => unknown }) => options.queryFn() }))

it('rejects an incomplete UUID search and includes the exact Box on retry', async () => {
  const params = { page: 1, pageSize: 10, filters: { idOrName: id } }
  const error = new BoxliteError('Unavailable', { statusCode: 503 })
  getBox.mockRejectedValueOnce(error)
  await expect(useBoxes([], params)).rejects.toBe(error)
  expect(await useBoxes([], params)).toMatchObject({ items: [{ id }], total: 1 })
})

it('accepts the name search results when the exact UUID is absent', async () => {
  const data = { items: [{ id: 'prefix-match' }], total: 1 }
  listBoxesPaginated.mockResolvedValueOnce({ data })
  getBox.mockRejectedValueOnce(new BoxliteError('Box not found', { statusCode: 404 }))
  expect(await useBoxes([], { page: 1, pageSize: 10, filters: { idOrName: id } })).toEqual(data)
})

it('keeps one row when the exact UUID lookup falls back to a matching name', async () => {
  const data = { items: [{ id: 'by-name', name: id }], total: 1 }
  listBoxesPaginated.mockResolvedValueOnce({ data })
  getBox.mockResolvedValueOnce({ data: { id: 'by-name', state: 'stopped' } })
  expect(await useBoxes([], { page: 1, pageSize: 10, filters: { idOrName: id } })).toEqual(data)
})

it('skips a second lookup when the list contains the exact UUID', async () => {
  getBox.mockClear()
  listBoxesPaginated.mockResolvedValueOnce({ data: { items: [{ id }], total: 1 } })
  expect(await useBoxes([], { page: 1, pageSize: 10, filters: { idOrName: id } })).toMatchObject({
    items: [{ id }],
    total: 1,
  })
  expect(getBox).not.toHaveBeenCalled()
})

it('applies the status filter to the exact ID lookup too', async () => {
  const result = await useBoxes([], { page: 1, pageSize: 10, filters: { idOrName: id, states: ['started'] } })
  expect(result).toMatchObject({ items: [], total: 0 })
})

it('includes an exact match for any checked status on the first page only', async () => {
  const filters = { idOrName: id, states: ['started' as const, 'stopped' as const] }
  expect(await useBoxes([], { page: 1, pageSize: 10, filters })).toMatchObject({ items: [{ id }], total: 1 })
  expect(await useBoxes([], { page: 2, pageSize: 10, filters })).toMatchObject({ items: [], total: 0 })
})
