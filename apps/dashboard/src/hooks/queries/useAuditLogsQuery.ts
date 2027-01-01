/*
 * Copyright Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

import { PaginatedAuditLogs } from '@boxlite-ai/api-client'
import { useQuery } from '@tanstack/react-query'
import { useApi } from '../useApi'
import { useRetryAfter } from '../useRetryAfter'
import { useSelectedOrganization } from '../useSelectedOrganization'
import { queryKeys } from './queryKeys'

type AuditLogsQueryKey = ReturnType<typeof queryKeys.audit.logs>

/** Reuse previous rows only when paging within the same organization and filter scope. */
function isSameAuditLogScope(currentKey: AuditLogsQueryKey, previousKey: readonly unknown[] | undefined): boolean {
  if (
    !previousKey ||
    previousKey[0] !== currentKey[0] ||
    previousKey[1] !== currentKey[1] ||
    previousKey[2] !== currentKey[2]
  ) {
    return false
  }
  const prev = previousKey[3] as Partial<AuditLogsQueryKey[3]> | undefined
  if (!prev) return false
  const curr = currentKey[3]
  return (
    prev.from === curr.from &&
    prev.to === curr.to &&
    prev.targetType === curr.targetType &&
    prev.targetId === curr.targetId &&
    prev.action === curr.action
  )
}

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
  const organizationId = selectedOrganization?.id ?? ''
  const queryKey = queryKeys.audit.logs(organizationId, params)
  const { waiting, run } = useRetryAfter('audit-logs', organizationId)

  const query = useQuery<PaginatedAuditLogs>({
    queryKey,
    queryFn: () =>
      run(async () => {
        if (!organizationId) throw new Error('No organization selected')
        const response = await auditApi.getOrganizationAuditLogs(
          organizationId,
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
      }),
    enabled: !!organizationId && options?.enabled !== false && !waiting,
    placeholderData: (previousData, previousQuery) =>
      isSameAuditLogScope(queryKey, previousQuery?.queryKey) ? previousData : undefined,
  })
  return { ...query, waiting }
}
