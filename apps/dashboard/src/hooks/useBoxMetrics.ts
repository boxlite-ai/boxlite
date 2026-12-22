/*
 * Copyright Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

import { useQuery, UseQueryOptions } from '@tanstack/react-query'
import { useApi } from '@/hooks/useApi'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { queryKeys } from '@/hooks/queries/queryKeys'
import type { MetricsResponse } from '@/types/telemetry'

export type MetricsQueryParams = { metricNames?: string[] } & ({ from: Date; to: Date } | { lastHour: true })

export function useBoxMetrics(
  boxId: string | undefined,
  params: MetricsQueryParams,
  options?: Omit<UseQueryOptions<MetricsResponse>, 'queryKey' | 'queryFn'>,
) {
  const api = useApi()
  const { selectedOrganization } = useSelectedOrganization()

  return useQuery<MetricsResponse>({
    queryKey: queryKeys.telemetry.metrics(boxId ?? '', { ...params, organizationId: selectedOrganization?.id }),
    queryFn: async () => {
      if (!selectedOrganization || !boxId || !api.analyticsTelemetryApi) {
        throw new Error('Missing required parameters')
      }
      const metricNames = params.metricNames?.length ? params.metricNames.join(',') : undefined

      const to = 'lastHour' in params ? new Date() : params.to
      const from = 'lastHour' in params ? new Date(to.getTime() - 3600000) : params.from
      const response = await api.analyticsTelemetryApi.organizationOrganizationIdBoxBoxIdTelemetryMetricsGet(
        selectedOrganization.id,
        boxId,
        from.toISOString(),
        to.toISOString(),
        metricNames,
      )

      // Group flat ModelsMetricPoint[] into MetricSeries[]
      const seriesMap = new Map<string, { timestamp: string; value: number }[]>()
      for (const point of response.data ?? []) {
        const name = point.metricName
        if (
          !name ||
          !point.timestamp ||
          !Number.isFinite(Date.parse(point.timestamp)) ||
          point.value == null ||
          !Number.isFinite(point.value)
        )
          continue
        if (!seriesMap.has(name)) {
          seriesMap.set(name, [])
        }
        seriesMap.get(name)!.push({
          timestamp: point.timestamp,
          value: point.value,
        })
      }

      const series = Array.from(seriesMap.entries()).map(([metricName, dataPoints]) => ({
        metricName,
        dataPoints,
      }))

      return { series }
    },
    enabled: !!boxId && !!selectedOrganization && !!api.analyticsTelemetryApi,
    staleTime: 10_000,
    ...options,
  })
}
