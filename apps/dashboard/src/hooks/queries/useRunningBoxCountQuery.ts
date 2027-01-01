/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ListBoxesPaginatedStatesEnum } from '@boxlite-ai/api-client'
import { useQuery, UseQueryOptions } from '@tanstack/react-query'
import { useApi } from '../useApi'
import { queryKeys } from './queryKeys'

/**
 * Count only STARTED, the state the Boxes table labels "Running".
 * Stopped Boxes still count toward the organization's total Box allowance.
 *
 * Read from the LIST endpoint's own `total` with `limit: 1`, so the answer
 * costs one row rather than a page of boxes nobody renders. It is a
 * point-in-time number and nothing more. The usage concurrency endpoint owns
 * historical sampling; this lightweight count keeps summary cards independent
 * from a 30-day series query.
 */
export const useRunningBoxCountQuery = ({
  organizationId,
  enabled = true,
  ...queryOptions
}: {
  organizationId: string | undefined
  enabled?: boolean
} & Omit<UseQueryOptions<number>, 'queryKey' | 'queryFn'>) => {
  const { boxApi } = useApi()

  return useQuery<number>({
    queryKey: queryKeys.boxes.runningCount(organizationId ?? ''),
    queryFn: async () => {
      const response = await boxApi.listBoxesPaginated(
        organizationId,
        1,
        1,
        undefined,
        undefined,
        undefined,
        undefined,
        [ListBoxesPaginatedStatesEnum.STARTED],
      )
      return response.data.total
    },
    enabled: Boolean(enabled && organizationId),
    refetchOnWindowFocus: true,
    ...queryOptions,
  })
}
