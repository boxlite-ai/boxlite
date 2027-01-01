/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { AuditLogTable } from '@/components/AuditLogTable'
import { PageContent, PageHeader, PageLayout, PageTitle } from '@/components/PageLayout'
import { ResourceEmptyState, ResourceErrorNotice } from '@/components/ResourceLayout'
import { Button } from '@/components/ui/button'
import { DateRangePicker, QuickRangesConfig } from '@/components/ui/date-range-picker'
import { AlertCircle, RefreshCw, TextSearch } from '@/components/ui/icon'
import { Input } from '@/components/ui/input'
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '@/components/ui/select'
import { DEFAULT_PAGE_SIZE } from '@/constants/Pagination'
import { useAuditLogsQuery, type AuditLogsQueryParams } from '@/hooks/queries/useAuditLogsQuery'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { OrganizationRolePermissionsEnum, PaginatedAuditLogs } from '@boxlite-ai/api-client'
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { DateRange } from 'react-day-picker'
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

function useAuditLogsPagination(initialPageSize: number) {
  const [pagination, setPagination] = useState<AuditLogsPaginationState>({
    pageIndex: 0,
    pageSize: initialPageSize,
    cursors: {},
  })

  const currentCursor = pagination.cursors[pagination.pageIndex]

  const resetPagination = useCallback(() => {
    setPagination({
      pageIndex: 0,
      pageSize: initialPageSize,
      cursors: {},
    })
  }, [initialPageSize])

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
    resetPagination,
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
  return <AuditLogsContent target={target} refreshSignal={refreshSignal} />
}

/**
 * Filters narrow from resource type to that type's actions and one resource ID. A `target`
 * fixes the type and ID, leaving only its actions.
 */
function AuditLogsContent({ target, refreshSignal = 0 }: AuditLogsViewProps) {
  const { selectedOrganization } = useSelectedOrganization()
  const [dateRange, setDateRange] = useState<DateRange>({ from: undefined, to: undefined })
  const [chosenType, setChosenType] = useState<ConsoleAuditTarget | typeof ALL>(ALL)
  const [action, setAction] = useState(ALL)
  const [targetIdInput, setTargetIdInput] = useState('')
  const [targetId, setTargetId] = useState('')
  const { pagination, currentCursor, resetPagination, setOffsetPage, goNextWithCursor, goPreviousPage } =
    useAuditLogsPagination(DEFAULT_PAGE_SIZE)

  const targetType = (target?.type as ConsoleAuditTarget | undefined) ?? chosenType
  const actions = targetType === ALL ? undefined : CONSOLE_AUDIT_EVENTS[targetType]?.actions

  useEffect(() => {
    const timer = setTimeout(() => {
      const next = targetIdInput.trim()
      if (next === targetId) return
      setTargetId(next)
      resetPagination()
    }, TARGET_ID_DEBOUNCE_MS)
    return () => clearTimeout(timer)
  }, [targetIdInput, targetId, resetPagination])

  const queryTarget = useMemo<AuditLogsQueryParams['target']>(
    () => target ?? (chosenType === ALL ? undefined : { type: chosenType, id: targetId || undefined }),
    [target, chosenType, targetId],
  )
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
  const targetFilterInput = chosenType === ALL ? undefined : getTargetFilterInput(chosenType)

  const {
    data = EMPTY_AUDIT_LOGS,
    isLoading,
    isRefetching,
    isPlaceholderData,
    error,
    waiting,
    refetch,
  } = useAuditLogsQuery(queryParams)
  const failed = !!error || waiting

  const refreshedSignal = useRef(refreshSignal)
  useEffect(() => {
    if (refreshedSignal.current === refreshSignal) return
    refreshedSignal.current = refreshSignal
    if (!waiting) void refetch()
  }, [refreshSignal, refetch, waiting])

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
    if (!failed && !isLoading && !isPlaceholderData && data.items.length === 0 && pagination.pageIndex > 0) {
      goPreviousPage()
    }
  }, [failed, isLoading, isPlaceholderData, data.items.length, pagination.pageIndex, goPreviousPage])

  const handleDateRangeChange = useCallback(
    (range: DateRange) => {
      setDateRange(range)
      resetPagination()
    },
    [resetPagination],
  )

  // Actions and IDs belong to one resource type, so a new type clears them.
  const handleTargetTypeChange = useCallback(
    (value: string) => {
      setChosenType(value as ConsoleAuditTarget | typeof ALL)
      setAction(ALL)
      setTargetIdInput('')
      setTargetId('')
      resetPagination()
    },
    [resetPagination],
  )

  const handleActionChange = useCallback(
    (value: string) => {
      setAction(value)
      resetPagination()
    },
    [resetPagination],
  )

  const hasMore = data.hasMore === true
  // While the server reports rows past the pinned total, extend the page count
  // so sequential Next keeps following real rows; jumps stay bounded by the
  // offset window.
  const pageCount = auditPageCount(hasMore, data.totalPages, pagination.pageIndex)
  const lastPageIndex = Math.max(0, data.totalPages - 1)
  const canGoLast =
    isWithinOffsetWindow(lastPageIndex, pagination.pageSize) ||
    (lastPageIndex === pagination.pageIndex + 1 && Boolean(data.nextToken))
  const filtered = Boolean(queryParams.action || dateRange.from || dateRange.to)
  const emptyBox = target && !isLoading && !data.items.length && pagination.pageIndex === 0

  return (
    <div className={target ? 'flex min-h-0 flex-1 flex-col gap-3 pt-1' : 'flex min-h-0 flex-1 flex-col gap-4'}>
      <div className="flex shrink-0 items-end gap-2 sm:items-center">
        <div className="flex min-w-0 flex-1 flex-wrap items-center gap-2">
          <DateRangePicker
            className={
              target
                ? 'console-input-surface h-auto min-h-11 max-w-full whitespace-normal py-1.5 sm:min-h-9 sm:w-auto sm:min-w-48'
                : 'h-auto min-h-10 w-[300px] max-w-full shrink-0 whitespace-normal'
            }
            value={dateRange}
            onChange={handleDateRangeChange}
            quickRangesEnabled
            allowAllTime
            quickRanges={AUDIT_LOG_QUICK_RANGES}
            timeSelection
            disabled={isLoading}
          />
          {!target && (
            <Select value={chosenType} onValueChange={handleTargetTypeChange}>
              <SelectTrigger aria-label="Resource type" className="w-full sm:w-[160px]">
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
            <Select value={action} onValueChange={handleActionChange}>
              <SelectTrigger aria-label="Action" className={target ? 'h-11 sm:h-9 sm:w-40' : 'w-full sm:w-[160px]'}>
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
              onChange={(event) => setTargetIdInput(event.target.value)}
              className="w-full font-mono sm:w-[200px]"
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
            disabled={isLoading || isRefetching || waiting}
            aria-busy={isRefetching}
          >
            <RefreshCw className={isRefetching ? 'size-4 animate-spin' : 'size-4'} />
          </Button>
        )}
      </div>

      {failed && data.items.length > 0 && (
        <ResourceErrorNotice
          title="Could not refresh audit events"
          onRetry={() => void refetch()}
          retrying={isRefetching}
          waiting={waiting}
        />
      )}
      {emptyBox || (failed && !data.items.length) ? (
        <div className="rounded-surface border bg-card">
          {failed ? (
            <ResourceEmptyState role="alert" title="Could not load audit events" icon={<AlertCircle />}>
              {pagination.pageIndex > 0 && (
                <Button variant="outline" size="sm" onClick={goPreviousPage}>
                  Previous
                </Button>
              )}
              <Button variant="outline" size="sm" disabled={isRefetching || waiting} onClick={() => void refetch()}>
                {waiting ? 'Retry later' : isRefetching ? 'Retrying…' : 'Retry'}
              </Button>
            </ResourceEmptyState>
          ) : (
            <ResourceEmptyState
              title={filtered ? 'No matching events' : 'No events for this Box'}
              description={filtered ? 'Try another date range or action.' : undefined}
              icon={<TextSearch />}
              role="status"
            />
          )}
        </div>
      ) : (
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
          timestampLocale={target?.type === 'box' ? 'en-US' : undefined}
          resetScrollKey={JSON.stringify(queryParams)}
          filterScopeKey={filterScopeKey}
          canGoLast={canGoLast}
        />
      )}
    </div>
  )
}

const AuditLogs: React.FC = () => {
  usePageTitle('Audit')
  return (
    <PageLayout className="h-[var(--app-content-height,calc(100dvh_-_64px))]">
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
