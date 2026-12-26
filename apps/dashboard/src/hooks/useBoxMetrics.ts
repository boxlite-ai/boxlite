/*
 * Copyright Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

import { useQuery, UseQueryOptions } from '@tanstack/react-query'
import { useApi } from '@/hooks/useApi'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { queryKeys } from '@/hooks/queries/queryKeys'
import type { MetricsResponse } from '@/types/telemetry'

import { boxMetricSeries, type HistoryRow } from './boxMetricSeries'

export type MetricsQueryParams = { metricNames?: string[] } & ({ from: Date; to: Date } | { lastHour: true })

export function useBoxMetrics(
  boxId: string | undefined,
  params: MetricsQueryParams,
  options?: Omit<UseQueryOptions<MetricsResponse>, 'queryKey' | 'queryFn'>,
) {
  const api = useApi()
  const { selectedOrganization } = useSelectedOrganization()

  return useQuery<MetricsResponse>({
    queryKey: queryKeys.telemetry.metrics(boxId ?? '', { ...params, org: selectedOrganization?.id }),
    placeholderData: undefined,
    queryFn: async ({ signal }) => {
      if (!selectedOrganization || !boxId) throw new Error('Missing Box or organization')
      const to = 'lastHour' in params ? new Date() : params.to
      const from = 'lastHour' in params ? new Date(to.getTime() - 3600000) : params.from
      const { data } = await api.axiosInstance.get<HistoryRow[]>(`/box/${encodeURIComponent(boxId)}/metrics/history`, {
        signal,
        headers: { 'X-BoxLite-Organization-ID': selectedOrganization.id },
        params: { from: from.getTime(), to: to.getTime() },
      })
      return boxMetricSeries(data)
    },
    enabled: !!boxId && !!selectedOrganization,
    staleTime: 10_000,
    ...options,
  })
}
