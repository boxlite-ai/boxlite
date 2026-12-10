/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { useApi } from '@/hooks/useApi'
import { queryKeys } from '@/hooks/queries/queryKeys'
import {
  GetOrganizationBoxUsageSortByEnum,
  GetOrganizationBoxUsageSortOrderEnum,
  OrganizationUsageDto,
} from '@boxlite-ai/api-client'
import { keepPreviousData, useQuery } from '@tanstack/react-query'

export interface OrganizationBoxUsageQueryParams {
  organizationId: string
  from: Date
  to: Date
  sortBy?: GetOrganizationBoxUsageSortByEnum
  sortOrder?: GetOrganizationBoxUsageSortOrderEnum
  page?: number
  pageSize?: number
  boxId?: string
  enabled?: boolean
}

export function useOrganizationBoxUsageQuery({
  organizationId,
  from,
  to,
  sortBy,
  sortOrder,
  page,
  pageSize,
  boxId,
  enabled = true,
}: OrganizationBoxUsageQueryParams) {
  const { usageApi } = useApi()
  const queryParams = {
    from: from.toISOString(),
    to: to.toISOString(),
    sortBy,
    sortOrder,
    page,
    pageSize,
    boxId,
  }

  return useQuery<OrganizationUsageDto>({
    queryKey: queryKeys.organization.usage.boxes(organizationId, queryParams),
    queryFn: async () => {
      const response = await usageApi.getOrganizationBoxUsage(
        organizationId,
        from,
        to,
        sortBy,
        sortOrder,
        page,
        pageSize,
        boxId,
      )
      return response.data
    },
    enabled: Boolean(enabled && organizationId),
    // Keeps the card on the previous page/range while the next one loads.
    placeholderData: keepPreviousData,
    staleTime: 60_000,
  })
}
