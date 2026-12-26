/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { QueryKey, useQuery } from '@tanstack/react-query'
import { BoxliteError } from '@/api/errors'
import { useApi } from '@/hooks/useApi'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { isTransitioning } from '@/lib/utils/box'
import {
  ListBoxesPaginatedOrderEnum,
  ListBoxesPaginatedSortEnum,
  ListBoxesPaginatedStatesEnum,
  PaginatedBoxes,
} from '@boxlite-ai/api-client'
import { isValidUUID } from '@/lib/utils'

export interface BoxFilters {
  idOrName?: string
  labels?: Record<string, string>
  includeErroredDeleted?: boolean
  states?: ListBoxesPaginatedStatesEnum[]
  regions?: string[]
  minCpu?: number
  maxCpu?: number
  minMemoryGiB?: number
  maxMemoryGiB?: number
  minDiskGiB?: number
  maxDiskGiB?: number
  lastEventAfter?: Date
  lastEventBefore?: Date
}

export interface BoxSorting {
  field?: ListBoxesPaginatedSortEnum
  direction?: ListBoxesPaginatedOrderEnum
}

export const DEFAULT_BOX_SORTING: BoxSorting = {
  field: ListBoxesPaginatedSortEnum.UPDATED_AT,
  direction: ListBoxesPaginatedOrderEnum.DESC,
}

export interface BoxQueryParams {
  page: number
  pageSize: number
  filters?: BoxFilters
  sorting?: BoxSorting
}

export const getBoxesQueryKey = (organizationId: string | undefined, params?: BoxQueryParams): QueryKey => {
  const baseKey = ['boxes' as const, organizationId]

  if (!params) {
    return baseKey
  }

  const normalizedParams = {
    page: params.page,
    pageSize: params.pageSize,
    ...(params.filters && { filters: params.filters }),
    ...(params.sorting && { sorting: params.sorting }),
  }

  return [...baseKey, normalizedParams]
}

export function useBoxes(queryKey: QueryKey, params: BoxQueryParams) {
  const { boxApi } = useApi()
  const { selectedOrganization } = useSelectedOrganization()

  return useQuery<PaginatedBoxes>({
    queryKey,
    queryFn: async () => {
      if (!selectedOrganization) {
        throw new Error('No organization selected')
      }

      const { page, pageSize, filters = {}, sorting = {} } = params

      const listResponse = await boxApi.listBoxesPaginated(
        selectedOrganization.id,
        page,
        pageSize,
        undefined,
        filters.idOrName,
        filters.labels ? JSON.stringify(filters.labels) : undefined,
        filters.includeErroredDeleted,
        filters.states,
        filters.regions,
        filters.minCpu,
        filters.maxCpu,
        filters.minMemoryGiB,
        filters.maxMemoryGiB,
        filters.minDiskGiB,
        filters.maxDiskGiB,
        filters.lastEventAfter,
        filters.lastEventBefore,
        sorting.field,
        sorting.direction,
      )

      const list = listResponse.data
      const id = filters.idOrName
      if (page !== 1 || !id || !isValidUUID(id) || list.items.some((item) => item.id === id.toLowerCase())) {
        return list
      }

      // The list matches name prefixes. Only a 404 confirms the exact ID is absent.
      try {
        const { data: box } = await boxApi.getBox(id, selectedOrganization.id)
        // The detail endpoint can also resolve a UUID-shaped name.
        if (list.items.some((item) => item.id === box.id)) return list
        if (filters.states?.length && !filters.states.some((state) => state === box.state)) return list
        return { ...list, items: [box, ...list.items], total: list.total + 1 }
      } catch (error) {
        if (error instanceof BoxliteError && error.statusCode === 404) return list
        throw error
      }
    },
    // Keep the list mounted during a filter change, but never carry rows across organizations.
    placeholderData: (previous, query) => (query?.queryKey[1] === selectedOrganization?.id ? previous : undefined),
    enabled: !!selectedOrganization,
    staleTime: 1000 * 10, // 10 seconds
    refetchInterval: (query) => {
      const boxes = query.state.data?.items
      return boxes?.some(isTransitioning) ? 3000 : false
    },
    gcTime: 1000 * 60 * 5, // 5 minutes,
  })
}
