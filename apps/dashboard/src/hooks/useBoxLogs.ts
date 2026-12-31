/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { useQuery, useQueryClient, type UseQueryOptions } from '@tanstack/react-query'
import { isAxiosError } from 'axios'
import { BoxliteError } from '@/api/errors'
import { useApi } from '@/hooks/useApi'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { queryKeys } from '@/hooks/queries/queryKeys'

export type BoxLogSource = 'main' | 'exec'
export type BoxLogStream = 'stdout' | 'stderr'

export interface BoxLogEntry {
  timestamp: string
  source: BoxLogSource
  stream: BoxLogStream
  executionId: string
  body: string
}

export interface BoxLogsResponse {
  items: BoxLogEntry[]
  hasMore: boolean
}

export interface BoxLogsQueryParams {
  from: Date
  to: Date
  source?: BoxLogSource
  stream?: BoxLogStream
  executionId?: string
  limit?: number
}

export function getHttpStatus(error: unknown): number | undefined {
  if (error instanceof BoxliteError) {
    if (typeof error.statusCode === 'number') return error.statusCode
    if (isAxiosError(error.cause)) return error.cause.response?.status
  }
  return isAxiosError(error) ? error.response?.status : undefined
}

export function useBoxLogs(
  boxId: string | undefined,
  params: BoxLogsQueryParams,
  options?: Omit<UseQueryOptions<BoxLogsResponse>, 'queryKey' | 'queryFn'>,
) {
  const api = useApi()
  const queryClient = useQueryClient()
  const { selectedOrganization } = useSelectedOrganization()
  const defaultRetry = queryClient.getDefaultOptions().queries?.retry

  return useQuery<BoxLogsResponse>({
    queryKey: queryKeys.telemetry.logs(boxId ?? '', {
      org: selectedOrganization?.id,
      from: params.from.getTime(),
      to: params.to.getTime(),
      source: params.source,
      stream: params.stream,
      executionId: params.executionId,
      limit: params.limit,
    }),
    queryFn: async ({ signal }) => {
      if (!selectedOrganization || !boxId) throw new Error('Missing Box or organization')
      const { data } = await api.axiosInstance.get<BoxLogsResponse>(`/box/${encodeURIComponent(boxId)}/logs`, {
        signal,
        headers: { 'X-BoxLite-Organization-ID': selectedOrganization.id },
        params: {
          from: params.from.getTime(),
          to: params.to.getTime(),
          ...(params.source && { source: params.source }),
          ...(params.stream && { stream: params.stream }),
          ...(params.executionId && { executionId: params.executionId }),
          ...(params.limit && { limit: params.limit }),
        },
      })
      return data
    },
    enabled: !!boxId && !!selectedOrganization,
    staleTime: 4_000,
    retry:
      defaultRetry === false
        ? false
        : (failureCount, error) => {
            const status = getHttpStatus(error)
            if (status !== undefined && ((status >= 400 && status < 500) || status === 503)) {
              return false
            }
            return failureCount < 3
          },
    placeholderData: (previousData, previousQuery) => {
      const prevKey = previousQuery?.queryKey
      const prevOrg = (prevKey?.[3] as { org?: string } | undefined)?.org
      return prevKey?.[0] === 'telemetry' &&
        prevKey?.[1] === (boxId ?? '') &&
        prevKey?.[2] === 'logs' &&
        prevOrg === selectedOrganization?.id
        ? previousData
        : undefined
    },
    ...options,
  })
}
