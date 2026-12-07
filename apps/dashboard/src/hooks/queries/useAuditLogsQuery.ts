/*
 * Copyright Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

import { PaginatedAuditLogs } from '@boxlite-ai/api-client'
import { keepPreviousData, useQuery } from '@tanstack/react-query'
import { useApi } from '../useApi'
import { useSelectedOrganization } from '../useSelectedOrganization'
import { queryKeys } from './queryKeys'

export interface AuditLogsQueryParams {
  page: number
  pageSize: number
  from?: Date
  to?: Date
  cursor?: string
  /** Limit the logs to one resource type, or with `id` to one resource such as a single Box. */
  target?: { type: string; id?: string }
  /** Limit the logs to one action, such as delete. */
  action?: string
}

export function useAuditLogsQuery(
  params: AuditLogsQueryParams,
  options?: {
    enabled?: boolean
  },
) {
  const { auditApi } = useApi()
  const { selectedOrganization } = useSelectedOrganization()

  return useQuery<PaginatedAuditLogs>({
    queryKey: queryKeys.audit.logs(selectedOrganization?.id ?? '', params),
    queryFn: async () => {
      if (!selectedOrganization) {
        throw new Error('No organization selected')
      }

      const response = await auditApi.getOrganizationAuditLogs(
        selectedOrganization.id,
        params.page,
        params.pageSize,
        params.from,
        params.to,
        params.cursor,
        true,
        params.target?.type,
        params.target?.id,
        params.action,
      )

      return response.data
    },
    enabled: Boolean(selectedOrganization && options?.enabled !== false),
    placeholderData: keepPreviousData,
  })
}
