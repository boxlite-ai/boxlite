/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { useApi } from '@/hooks/useApi'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { GetOrganizationBoxUsageGranularityEnum, OrganizationUsageDto } from '@boxlite-ai/api-client'
import { keepPreviousData, useQuery } from '@tanstack/react-query'

export interface OrganizationBoxUsageQueryParams {
  organizationId: string
  from: Date
  to: Date
  granularity: GetOrganizationBoxUsageGranularityEnum
  enabled?: boolean
}

export function useOrganizationBoxUsageQuery({
  organizationId,
  from,
  to,
  granularity,
  enabled = true,
}: OrganizationBoxUsageQueryParams) {
  const { usageApi } = useApi()
  const queryRange = { from: from.toISOString(), to: to.toISOString(), granularity }

  return useQuery<OrganizationUsageDto>({
    queryKey: queryKeys.organization.usage.boxes(organizationId, queryRange),
    queryFn: async () => {
      const response = await usageApi.getOrganizationBoxUsage(organizationId, from, to, granularity)
      return response.data
    },
    enabled: Boolean(enabled && organizationId),
    // Keeps the card on the previous range while a newly picked one loads.
    placeholderData: keepPreviousData,
    staleTime: 60_000,
  })
}
