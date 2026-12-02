/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { AuditLogTable } from '@/components/AuditLogTable'
import { PageContent, PageHeader, PageLayout, PageTitle } from '@/components/PageLayout'
import { DateRangePicker, QuickRangesConfig } from '@/components/ui/date-range-picker'
import { DEFAULT_PAGE_SIZE } from '@/constants/Pagination'
import { useAuditLogsQuery, type AuditLogsQueryParams } from '@/hooks/queries/useAuditLogsQuery'
import { handleApiError } from '@/lib/error-handling'
import { PaginatedAuditLogs } from '@boxlite-ai/api-client'
import React, { useCallback, useEffect, useMemo, useState } from 'react'
import { DateRange } from 'react-day-picker'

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

/** Audit log toolbar and table; `target` narrows them to one resource. */
export function AuditLogsView({ target }: { target?: AuditLogsQueryParams['target'] }) {
  const [dateRange, setDateRange] = useState<DateRange>({ from: undefined, to: undefined })
  const { pagination, currentCursor, resetPagination, setOffsetPage, goNextWithCursor, goPreviousPage } =
    useAuditLogsPagination(DEFAULT_PAGE_SIZE)
  const scrollToTableTop = useCallback(() => {
    window.scrollTo({ top: 0, behavior: 'smooth' })
  }, [])

  const queryParams = useMemo<AuditLogsQueryParams>(
    () => ({
      page: pagination.pageIndex + 1,
      pageSize: pagination.pageSize,
      from: dateRange.from,
      to: dateRange.to,
      cursor: currentCursor,
      target,
    }),
    [pagination.pageIndex, pagination.pageSize, dateRange.from, dateRange.to, currentCursor, target],
  )

  const { data = EMPTY_AUDIT_LOGS, isLoading, isRefetching, isPlaceholderData, error } = useAuditLogsQuery(queryParams)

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
        scrollToTableTop()
        setOffsetPage(pageIndex, pageSize)
        return
      }

      if (pageDelta > 0) {
        scrollToTableTop()
        if (data.nextToken) {
          goNextWithCursor(data.nextToken)
        } else {
          setOffsetPage(pageIndex, pageSize)
        }
        return
      }

      scrollToTableTop()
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
      scrollToTableTop,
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

  const handleDateRangeChange = useCallback(
    (range: DateRange) => {
      setDateRange(range)
      resetPagination()
    },
    [resetPagination],
  )

  return (
    <div className="flex min-h-0 flex-1 flex-col gap-4">
      <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
        <div className="flex gap-2 items-center">
          <DateRangePicker
            value={dateRange}
            onChange={handleDateRangeChange}
            quickRangesEnabled
            quickRanges={AUDIT_LOG_QUICK_RANGES}
            timeSelection
            disabled={isLoading}
          />
        </div>
      </div>

      <AuditLogTable
        data={data.items}
        loading={isLoading}
        isRefetching={isRefetching}
        pageCount={data.totalPages}
        totalItems={data.total}
        onPaginationChange={handlePaginationChange}
        pagination={{
          pageIndex: pagination.pageIndex,
          pageSize: pagination.pageSize,
        }}
        showTarget={!target}
      />
    </div>
  )
}

const AuditLogs: React.FC = () => (
  <PageLayout className="h-[var(--app-content-height,calc(100svh_-_60px))]">
    <PageHeader>
      <PageTitle>Audit Logs</PageTitle>
    </PageHeader>
    <PageContent className="min-h-0 flex-1 pb-0">
      <AuditLogsView />
    </PageContent>
  </PageLayout>
)

export default AuditLogs
