/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { useMemo, useState } from 'react'
import { ListBoxesPaginatedSortEnum as Field } from '@boxlite-ai/api-client'
import {
  createParser,
  parseAsArrayOf,
  parseAsNumberLiteral,
  parseAsString,
  parseAsStringLiteral,
  useQueryStates,
} from 'nuqs'
import { DEFAULT_PAGE_SIZE, PAGE_SIZE_OPTIONS } from '@/constants/Pagination'
import type { BoxFilters, BoxSorting } from '@/hooks/useBoxes'
import type { CapacitySort } from './types'
import { statuses } from './statuses'

const fields = [Field.NAME, Field.STATE, Field.UPDATED_AT] as const
const direction = parseAsStringLiteral(['asc', 'desc'])
const listParams = {
  q: parseAsString.withDefault(''),
  status: parseAsArrayOf(parseAsStringLiteral(statuses.map(({ states }) => states[0]))).withDefault([]),
  sort: parseAsStringLiteral(fields).withDefault(Field.UPDATED_AT),
  order: direction.withDefault('desc'),
  capacity: parseAsStringLiteral(['cpu', 'memory']),
  capacityOrder: direction.withDefault('asc'),
  page: createParser({
    parse: (value) => (/^[1-9]\d*$/.test(value) && Number.isSafeInteger(Number(value)) ? Number(value) : null),
    serialize: String,
  }).withDefault(1),
  pageSize: parseAsNumberLiteral(PAGE_SIZE_OPTIONS).withDefault(DEFAULT_PAGE_SIZE),
  view: parseAsStringLiteral(['list', 'cards']).withDefault('list'),
  box: parseAsString,
}

const push = { history: 'push' } as const

/** Shallow updates keep the active workspace mounted while Back restores deliberate changes. */
export function useBoxListState(orgId?: string) {
  const [params, setParams] = useQueryStates(listParams)
  const { q, status, sort, order, capacity, capacityOrder, page, pageSize, view, box } = params
  // Keep the landing URL stable. Pin the initial selection when a user changes the list.
  const [initial, setInitial] = useState<{ orgId?: string; id: string }>()
  const selectedId = box ?? (initial?.orgId === orgId ? initial?.id : undefined)
  const filters = useMemo<BoxFilters>(() => {
    const states = statuses.filter((item) => status.includes(item.states[0])).flatMap((item) => item.states)
    return { ...(q && { idOrName: q }), ...(states.length && { states }) }
  }, [q, status])
  const sorting = useMemo(() => ({ field: sort, direction: order }), [sort, order])
  const query = useMemo(() => ({ page, pageSize, filters, sorting }), [page, pageSize, filters, sorting])
  const capacitySort = useMemo(
    () => (capacity ? { field: capacity, direction: capacityOrder } : undefined),
    [capacity, capacityOrder],
  )

  return {
    query,
    setParams,
    setView: (view: 'list' | 'cards') => setParams({ view, box: selectedId }, push),
    table: {
      view,
      filters,
      sorting,
      pagination: { pageIndex: page - 1, pageSize },
      selectedId,
      onSelectionChange: (id?: string, replace = false) => {
        if (replace && selectedId === undefined) setInitial({ orgId, id: id ?? 'none' })
        else void setParams({ box: id ?? 'none' }, replace ? {} : push)
      },
      onFiltersChange: ({ idOrName = '', states }: BoxFilters) => {
        const status = statuses.map((item) => item.states[0]).filter((value) => states?.includes(value))
        void setParams({ q: idOrName, status, page: 1, box: selectedId }, q === idOrName ? push : {})
      },
      onSortingChange: ({ field, direction }: BoxSorting) =>
        setParams(
          {
            sort: fields.find((value) => value === field),
            order: direction === 'asc' ? 'asc' : 'desc',
            box: selectedId,
            page: 1,
            capacity: null,
            capacityOrder: null,
          },
          push,
        ),
      capacitySort,
      onCapacitySort: (sort: CapacitySort) =>
        setParams({ capacity: sort.field, capacityOrder: sort.direction, box: selectedId }, push),
      onPaginationChange: ({ pageIndex, pageSize }: { pageIndex: number; pageSize: number }) =>
        setParams(
          { page: pageIndex + 1, pageSize: PAGE_SIZE_OPTIONS.find((size) => size === pageSize), box: selectedId },
          push,
        ),
    },
  }
}
