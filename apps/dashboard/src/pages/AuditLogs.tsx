/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { AuditLogTable } from '@/components/AuditLogTable'
import { PageContent, PageHeader, PageLayout, PageTitle } from '@/components/PageLayout'
import { Button } from '@/components/ui/button'
import { DateRangePicker, QuickRangesConfig } from '@/components/ui/date-range-picker'
import { RefreshCw } from '@/components/ui/icon'
import { Input } from '@/components/ui/input'
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '@/components/ui/select'
import { DEFAULT_PAGE_SIZE } from '@/constants/Pagination'
import { useAuditLogsQuery, type AuditLogsQueryParams } from '@/hooks/queries/useAuditLogsQuery'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { singleLineFilter } from '@/hooks/useResourceFilter'
import { handleApiError } from '@/lib/error-handling'
import { OrganizationRolePermissionsEnum, PaginatedAuditLogs } from '@boxlite-ai/api-client'
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { createParser, type inferParserType, parseAsString, parseAsStringLiteral, useQueryStates } from 'nuqs'
import { CONSOLE_AUDIT_EVENTS, type ConsoleAuditTarget } from '../../../shared/audit-events'

const EMPTY_AUDIT_LOGS: PaginatedAuditLogs = {
  items: [],
  total: 0,
  page: 1,
  totalPages: 0,
  nextToken: undefined,
}

const AUDIT_LOG_QUICK_RANGES: QuickRangesConfig = {
  minutes: [5, 15, 30],
  hours: [1, 3, 6, 12],
  days: [1, 2, 7, 30, 90],
  months: [6],
  years: [1],
}

const ALL = 'all'
const TARGET_ID_DEBOUNCE_MS = 300
const MAX_OFFSET_PAGINATION_LIMIT = 10_000

/** Matches the OpenSearch adapter's offset window, including its +1 lookahead hit. */
function isWithinOffsetWindow(pageIndex: number, pageSize: number): boolean {
  return pageIndex * pageSize + pageSize + 1 <= MAX_OFFSET_PAGINATION_LIMIT
}

function getTargetFilterInput(type: ConsoleAuditTarget) {
  const kind = type === 'api_key' ? 'name' : 'ID'
  return {
    ariaLabel: `Resource ${kind}`,
    placeholder: `${CONSOLE_AUDIT_EVENTS[type].label} ${kind}`,
  }
}

interface AuditLogsPaginationState {
  pageIndex: number
  pageSize: number
  cursors: Record<number, string>
}

function useAuditLogsPagination(scope: string) {
  const [previousScope, setPreviousScope] = useState(scope)
  const [pagination, setPagination] = useState<AuditLogsPaginationState>({
    pageIndex: 0,
    pageSize: DEFAULT_PAGE_SIZE,
    cursors: {},
  })

  // Back and Forward change scope without firing the controls' change handlers.
  if (scope !== previousScope) {
    setPreviousScope(scope)
    setPagination({ pageIndex: 0, pageSize: DEFAULT_PAGE_SIZE, cursors: {} })
  }

  const currentCursor = pagination.cursors[pagination.pageIndex]

  const setOffsetPage = useCallback((pageIndex: number, pageSize: number) => {
    setPagination({
      pageIndex,
      pageSize,
      cursors: {},
    })
  }, [])

  const goNextWithCursor = useCallback((nextCursor: string) => {
    setPagination((prev) => {
      const nextPageIndex = prev.pageIndex + 1
      return {
        ...prev,
        pageIndex: nextPageIndex,
        cursors: {
          ...prev.cursors,
          [nextPageIndex]: nextCursor,
        },
      }
    })
  }, [])

  const goPreviousPage = useCallback(() => {
    setPagination((prev) => {
      if (prev.pageIndex === 0) {
        return prev
      }

      const nextPageIndex = prev.pageIndex - 1
      const nextCursors = { ...prev.cursors }
      delete nextCursors[prev.pageIndex]

      return {
        ...prev,
        pageIndex: nextPageIndex,
        cursors: nextCursors,
      }
    })
  }, [])

  return {
    pagination,
    currentCursor,
    setOffsetPage,
    goNextWithCursor,
    goPreviousPage,
  }
}

type AuditLogsTarget = { type: string; id: string }

interface AuditLogsViewProps {
  target?: AuditLogsTarget
  /** Refetch the current page whenever this changes, such as from a page-level Refresh button. */
  refreshSignal?: number
}

/** Audit log toolbar and table for members who can read audit logs; `target` narrows them to one resource. */
export function AuditLogsView({ target, refreshSignal }: AuditLogsViewProps) {
  const { authenticatedUserHasPermission, organizationMembersStatus } = useSelectedOrganization()
  if (organizationMembersStatus === 'loading') return null
  if (organizationMembersStatus === 'error')
    return (
      <p role="alert" className="p-6">
        Unable to load audit log permissions. Refresh the page to try again.
      </p>
    )
  if (!authenticatedUserHasPermission(OrganizationRolePermissionsEnum.READ_AUDIT_LOGS))
    return (
      <p role="alert" className="p-6">
        Ask your organization administrator for audit log read permission to view Audit.
      </p>
    )
  return target ? (
    <BoxAudit target={target} refreshSignal={refreshSignal} />
  ) : (
    <OrganizationAudit refreshSignal={refreshSignal} />
  )
}

// Date accepts inputs such as "1" and rolls February 30 into March. Only accept UTC instants that round-trip.
const instant = createParser({
  parse: (value) => {
    const date = new Date(value)
    return Number.isFinite(date.getTime()) && date.toISOString() === value.replace(/(T\d\d:\d\d:\d\d)Z$/, '$1.000Z')
      ? date
      : null
  },
  serialize: (date: Date) => date.toISOString(),
  eq: (a, b) => a.getTime() === b.getTime(),
})
const auditParams = {
  targetType: parseAsStringLiteral([
    ...(Object.keys(CONSOLE_AUDIT_EVENTS) as ConsoleAuditTarget[]),
    ALL,
  ] as const).withDefault(ALL),
  action: parseAsString.withDefault(ALL),
  targetId: singleLineFilter(),
  from: instant,
  to: instant,
}
type AuditFilters = inferParserType<typeof auditParams>
type FilterProps = {
  filters: AuditFilters
  update: (changes: Partial<AuditFilters>) => void
}

function OrganizationAudit({ refreshSignal }: AuditLogsViewProps) {
  const [filters, setFilters] = useQueryStates(auditParams)
  return (
    <AuditLogsContent
      filters={filters}
      refreshSignal={refreshSignal}
      update={(changes) =>
        void setFilters(changes, { history: 'targetId' in changes && !changes.targetType ? 'replace' : 'push' })
      }
    />
  )
}

// Embedded Audit never reads or writes the enclosing Box page's search parameters.
function BoxAudit(props: AuditLogsViewProps) {
  const [filters, setFilters] = useState<AuditFilters>({
    targetType: ALL,
    action: ALL,
    targetId: '',
    from: null,
    to: null,
  })
  return (
    <AuditLogsContent
      {...props}
      filters={filters}
      update={(changes) => setFilters((current) => ({ ...current, ...changes }))}
    />
  )
}

function AuditLogsContent({ target, refreshSignal = 0, filters, update }: AuditLogsViewProps & FilterProps) {
  const { selectedOrganization } = useSelectedOrganization()
  const { from, to, targetType: chosenType } = filters
  const dateRange = useMemo(
    () => (from && to && from <= to ? { from, to } : { from: undefined, to: undefined }),
    [from, to],
  )
  const targetType = (target?.type as ConsoleAuditTarget | undefined) ?? chosenType
  const actions = targetType === ALL ? undefined : CONSOLE_AUDIT_EVENTS[targetType]?.actions
  const action = actions && Object.hasOwn(actions, filters.action) ? filters.action : ALL
  const targetIdInput = chosenType === ALL ? '' : filters.targetId
  const targetId = targetIdInput.trim()
  const [settledId, setSettledId] = useState(targetId)
  useEffect(() => {
    if (targetId === settledId) return
    const timer = setTimeout(() => setSettledId(targetId), TARGET_ID_DEBOUNCE_MS)
    return () => clearTimeout(timer)
  }, [targetId, settledId])

  const queryTarget = useMemo<AuditLogsQueryParams['target']>(
    () => target ?? (chosenType === ALL ? undefined : { type: chosenType, id: targetId || undefined }),
    [target, chosenType, targetId],
  )
  const filterScopeKey = useMemo(
    () =>
      JSON.stringify({
        organizationId: selectedOrganization?.id,
        from: dateRange.from?.toISOString(),
        to: dateRange.to?.toISOString(),
        target: queryTarget,
        action: action === ALL ? undefined : action,
      }),
    [selectedOrganization?.id, dateRange.from, dateRange.to, queryTarget, action],
  )
  const { pagination, currentCursor, setOffsetPage, goNextWithCursor, goPreviousPage } =
    useAuditLogsPagination(filterScopeKey)
  const queryParams = useMemo<AuditLogsQueryParams>(
    () => ({
      page: pagination.pageIndex + 1,
      pageSize: pagination.pageSize,
      from: dateRange.from,
      to: dateRange.to,
      cursor: currentCursor,
      target: queryTarget,
      action: action === ALL ? undefined : action,
    }),
    [pagination.pageIndex, pagination.pageSize, dateRange.from, dateRange.to, currentCursor, queryTarget, action],
  )

  const targetFilterInput = chosenType === ALL ? undefined : getTargetFilterInput(chosenType)

  const {
    data = EMPTY_AUDIT_LOGS,
    isPending: isLoading,
    isRefetching,
    isPlaceholderData,
    error,
    refetch,
  } = useAuditLogsQuery(queryParams, { enabled: !targetId || targetId === settledId })

  const refreshedSignal = useRef(refreshSignal)
  useEffect(() => {
    if (refreshedSignal.current === refreshSignal) return
    refreshedSignal.current = refreshSignal
    void refetch()
  }, [refreshSignal, refetch])

  const handlePaginationChange = useCallback(
    ({ pageIndex, pageSize }: { pageIndex: number; pageSize: number }) => {
      if (isPlaceholderData) {
        return
      }

      const pageDelta = pageIndex - pagination.pageIndex

      if (pageDelta === 0) {
        return
      }

      if (Math.abs(pageDelta) > 1) {
        if (!isWithinOffsetWindow(pageIndex, pageSize)) {
          return
        }
        setOffsetPage(pageIndex, pageSize)
        return
      }

      if (pageDelta > 0) {
        if (data.nextToken) {
          goNextWithCursor(data.nextToken)
        } else {
          setOffsetPage(pageIndex, pageSize)
        }
        return
      }

      if (currentCursor !== undefined) {
        goPreviousPage()
      } else {
        setOffsetPage(pageIndex, pageSize)
      }
    },
    [
      isPlaceholderData,
      pagination.pageIndex,
      currentCursor,
      goNextWithCursor,
      goPreviousPage,
      setOffsetPage,
      data.nextToken,
    ],
  )

  useEffect(() => {
    if (error) {
      handleApiError(error, 'Failed to fetch audit logs', { toastId: 'audit-logs-fetch' })
    }
  }, [error])

  useEffect(() => {
    if (!isLoading && data.items.length === 0 && pagination.pageIndex > 0) {
      goPreviousPage()
    }
  }, [isLoading, data.items.length, pagination.pageIndex, goPreviousPage])

  const hasMore = data.hasMore === true
  // While the server reports rows past the pinned total, extend the page count
  // so sequential Next keeps following real rows; jumps stay bounded by the
  // offset window.
  const pageCount = auditPageCount(hasMore, data.totalPages, pagination.pageIndex)
  const lastPageIndex = Math.max(0, data.totalPages - 1)
  const canGoLast =
    isWithinOffsetWindow(lastPageIndex, pagination.pageSize) ||
    (lastPageIndex === pagination.pageIndex + 1 && Boolean(data.nextToken))

  return (
    <div className="flex min-h-0 flex-1 flex-col gap-4">
      <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
        <div className="flex flex-wrap gap-2 items-center">
          <DateRangePicker
            className="h-auto min-h-10 w-[300px] max-w-full shrink-0 whitespace-normal"
            key={JSON.stringify(dateRange)}
            value={dateRange}
            onChange={({ from, to }) => update({ from: from ?? null, to: to ?? null })}
            quickRangesEnabled
            quickRanges={AUDIT_LOG_QUICK_RANGES}
            timeSelection
            disabled={isLoading}
          />
          {!target && (
            <Select
              value={chosenType}
              onValueChange={(value) =>
                update({ targetType: value as AuditFilters['targetType'], action: ALL, targetId: '' })
              }
            >
              <SelectTrigger aria-label="Resource type" className="w-[160px] shrink-0">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={ALL}>All resources</SelectItem>
                {Object.entries(CONSOLE_AUDIT_EVENTS).map(([type, { label }]) => (
                  <SelectItem key={type} value={type}>
                    {label}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          )}
          {actions && (
            <Select value={action} onValueChange={(action) => update({ action })}>
              <SelectTrigger aria-label="Action" className="w-[160px] shrink-0">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={ALL}>All actions</SelectItem>
                {Object.entries(actions).map(([value, label]) => (
                  <SelectItem key={value} value={value}>
                    {label}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          )}
          {!target && targetFilterInput && (
            <Input
              aria-label={targetFilterInput.ariaLabel}
              placeholder={targetFilterInput.placeholder}
              value={targetIdInput}
              onChange={(event) => update({ targetId: event.target.value })}
              className="w-[200px] shrink-0 font-mono"
            />
          )}
        </div>
        {!target && (
          <Button
            variant="quiet"
            size="icon"
            type="button"
            className="sm:ml-auto shrink-0"
            onClick={() => void refetch()}
            title="Refresh"
            aria-label="Refresh"
            disabled={isLoading || isRefetching}
            aria-busy={isRefetching}
          >
            <RefreshCw className={isRefetching ? 'size-4 animate-spin' : 'size-4'} />
          </Button>
        )}
      </div>

      <AuditLogTable
        data={data.items}
        loading={isLoading}
        isRefetching={isRefetching}
        pageCount={pageCount}
        totalItems={data.total}
        onPaginationChange={handlePaginationChange}
        pagination={{
          pageIndex: pagination.pageIndex,
          pageSize: pagination.pageSize,
        }}
        showTarget={!target}
        resetScrollKey={JSON.stringify(queryParams)}
        filterScopeKey={filterScopeKey}
        canGoLast={canGoLast}
      />
    </div>
  )
}

const AuditLogs: React.FC = () => {
  usePageTitle('Audit')
  return (
    <PageLayout className="h-[var(--app-content-height,calc(100svh_-_64px))]">
      <PageHeader>
        <PageTitle>Audit</PageTitle>
      </PageHeader>
      <PageContent className="min-h-0 flex-1 pb-0">
        <AuditLogsView />
      </PageContent>
    </PageLayout>
  )
}

export default AuditLogs

/** One extra page while the server reports more rows past the pinned total; otherwise the exact page count. */
export const auditPageCount = (hasMore: boolean, totalPages: number, pageIndex: number): number =>
  hasMore ? Math.max(totalPages, pageIndex + 2) : totalPages
