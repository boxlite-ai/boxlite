/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { AsciiButton } from '@/components/ascii'
import { Pagination } from '@/components/Pagination'
import { TableEmptyState } from '@/components/TableEmptyState'
import { ResourceLoadingState } from '@/components/ResourceLayout'
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from '@/components/ui/table'
import { Tooltip, TooltipContent, TooltipTrigger } from '@/components/ui/tooltip'
import { cn, getRelativeTimeString } from '@/lib/utils'
import { AuditLog } from '@boxlite-ai/api-client'
import { ColumnDef, flexRender, getCoreRowModel, useReactTable } from '@tanstack/react-table'
import { ChevronRight, TextSearch } from '@/components/ui/icon'
import { type CSSProperties, useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { AuditLogDetailsSheet, getActionLabel, getTargetLabel, ResultLabel } from './AuditLogDetailsSheet'

const columnWidth = 'md:min-w-[var(--audit-width)] md:max-w-[var(--audit-width)]'

interface Props {
  data: AuditLog[]
  loading: boolean
  isRefetching?: boolean
  pagination: {
    pageIndex: number
    pageSize: number
  }
  pageCount: number
  totalItems: number
  onPaginationChange: (pagination: { pageIndex: number; pageSize: number }) => void
  /** Hide the Target column when every row belongs to one resource. */
  showTarget?: boolean
  timestampLocale?: string
  /** Scroll the table back to its first row whenever this changes, such as on a new page or filter. */
  resetScrollKey?: string
  /** Clear any open event details whenever the filter scope changes. */
  filterScopeKey?: string
  /** Disable jumping directly to the last page when it lies past the offset pagination window. */
  canGoLast?: boolean
}

export function AuditLogTable({
  data,
  loading,
  isRefetching = false,
  pagination,
  pageCount,
  onPaginationChange,
  totalItems,
  showTarget = true,
  timestampLocale,
  resetScrollKey,
  filterScopeKey,
  canGoLast,
}: Props) {
  const [selectedLog, setSelectedLog] = useState<AuditLog | null>(null)
  const opener = useRef<HTMLButtonElement | null>(null)
  const openDetails = useCallback((log: AuditLog, button: HTMLButtonElement | null) => {
    opener.current = button
    setSelectedLog(log)
  }, [])
  // TanStack renders cell functions as components. Keep the opener mounted while the sheet is open.
  const columns = useMemo(
    () => getColumns(showTarget, openDetails, timestampLocale),
    [showTarget, openDetails, timestampLocale],
  )
  useEffect(() => {
    setSelectedLog(null)
  }, [filterScopeKey])
  // The table scrolls inside its frame, not the window; Table renders that scroller as the frame's child.
  const frameRef = useRef<HTMLDivElement>(null)
  useEffect(() => {
    const scroller = frameRef.current?.firstElementChild
    if (scroller) scroller.scrollTop = 0
  }, [resetScrollKey])

  const table = useReactTable({
    data,
    columns,
    getCoreRowModel: getCoreRowModel(),
    manualPagination: true,
    pageCount: pageCount || 1,
    onPaginationChange: pagination
      ? (updater) => {
          const newPagination = typeof updater === 'function' ? updater(table.getState().pagination) : updater
          onPaginationChange(newPagination)
        }
      : undefined,
    state: {
      pagination: {
        pageIndex: pagination?.pageIndex || 0,
        pageSize: pagination?.pageSize || 10,
      },
    },
    getRowId: (row) => row.id,
  })

  return (
    <div className={cn('flex flex-1 flex-col', showTarget ? 'min-h-0' : 'min-h-64 [container-type:inline-size]')}>
      <div
        ref={frameRef}
        className={cn(
          'flex min-h-0 flex-col [&>div]:min-h-0',
          showTarget
            ? 'flex-1 rounded-md border'
            : 'overflow-hidden [&>div]:flex-auto [@container(min-width:980px)]:rounded-surface [@container(min-width:980px)]:border',
        )}
      >
        <Table className="record-table" aria-label={showTarget ? 'Organization audit events' : 'Box audit events'}>
          <TableHeader className="sticky top-0 z-10 bg-background">
            {table.getHeaderGroups().map((headerGroup) => (
              <TableRow key={headerGroup.id} className={showTarget ? undefined : 'bg-muted hover:bg-muted'}>
                {headerGroup.headers.map((header) => {
                  return (
                    <TableHead
                      key={header.id}
                      scope="col"
                      className={columnWidth}
                      style={{ '--audit-width': `${header.getSize()}px` } as CSSProperties}
                    >
                      {header.isPlaceholder ? null : flexRender(header.column.columnDef.header, header.getContext())}
                    </TableHead>
                  )
                })}
              </TableRow>
            ))}
          </TableHeader>
          <TableBody>
            {loading ? (
              <TableRow>
                <TableCell colSpan={columns.length}>
                  <ResourceLoadingState title="Loading audit events…" />
                </TableCell>
              </TableRow>
            ) : table.getRowModel().rows?.length ? (
              table.getRowModel().rows.map((row) => (
                <TableRow
                  key={row.id}
                  className={cn('record-row cursor-pointer', isRefetching && 'opacity-70 transition-opacity')}
                  onClick={(event) => openDetails(row.original, event.currentTarget.querySelector('button'))}
                >
                  {row.getVisibleCells().map((cell, index) => {
                    const actions = cell.column.id === 'details'
                    return (
                      <TableCell
                        key={cell.id}
                        className={cn(columnWidth, actions && 'record-actions', !showTarget && 'py-2')}
                        data-field={index === 0 || actions ? undefined : cell.column.id}
                        style={{ '--audit-width': `${cell.column.getSize()}px` } as CSSProperties}
                      >
                        {flexRender(cell.column.columnDef.cell, cell.getContext())}
                      </TableCell>
                    )
                  })}
                </TableRow>
              ))
            ) : (
              <TableEmptyState
                colSpan={columns.length}
                message="No events yet."
                icon={<TextSearch className="w-8 h-8" />}
                description={
                  <div className="space-y-2">
                    <p>Audit logs are detailed records of all actions taken by users in the organization.</p>
                  </div>
                }
              />
            )}
          </TableBody>
        </Table>
      </div>
      <Pagination
        table={table}
        className="shrink-0"
        entityName="Events"
        totalItems={totalItems}
        showPageSizeSelector={false}
        canGoLast={canGoLast}
      />
      <AuditLogDetailsSheet
        log={selectedLog}
        timestampLocale={timestampLocale}
        onOpenChange={(open) => !open && setSelectedLog(null)}
        onCloseAutoFocus={(event) => {
          if (!opener.current?.isConnected) return
          event.preventDefault()
          opener.current.focus()
        }}
      />
    </div>
  )
}

function TargetCell({ log }: { log: AuditLog }) {
  if (!log.targetType && !log.targetId) return <>-</>
  const typeLabel = getTargetLabel(log)

  return (
    <div className="space-y-1">
      {typeLabel && <div className="font-medium truncate">{typeLabel}</div>}
      {log.targetId && <div className="text-body text-muted-foreground truncate font-mono">{log.targetId}</div>}
    </div>
  )
}

const getColumns = (
  showTarget: boolean,
  onViewDetails: (log: AuditLog, button: HTMLButtonElement) => void,
  timestampLocale?: string,
): ColumnDef<AuditLog>[] => {
  const columns: ColumnDef<AuditLog>[] = [
    {
      header: 'Time',
      size: 180,
      cell: ({ row }) => {
        const createdAt = new Date(row.original.createdAt)
        const localeString = createdAt.toLocaleString(timestampLocale)
        const relativeTimeString = getRelativeTimeString(row.original.createdAt).relativeTimeString

        return (
          <div className={showTarget ? 'space-y-1' : 'space-y-0.5'}>
            <div className="font-medium truncate">{relativeTimeString}</div>
            <div className={cn('text-muted-foreground truncate', showTarget ? 'text-body' : 'text-meta tabular-nums')}>
              {localeString}
            </div>
          </div>
        )
      },
    },
    {
      header: 'Actor',
      size: 220,
      cell: ({ row }) => {
        const label = row.original.actorEmail || row.original.actorId

        return (
          <Tooltip>
            <TooltipTrigger asChild>
              <div className="font-medium truncate w-fit max-w-full">{label}</div>
            </TooltipTrigger>
            <TooltipContent>
              <p>{label}</p>
            </TooltipContent>
          </Tooltip>
        )
      },
    },
    {
      header: 'Action',
      size: 140,
      cell: ({ row }) => <div className="font-medium truncate">{getActionLabel(row.original)}</div>,
    },
    ...(showTarget
      ? [
          {
            header: 'Target',
            size: 220,
            cell: ({ row }) => <TargetCell log={row.original} />,
          } satisfies ColumnDef<AuditLog>,
        ]
      : []),
    {
      header: 'Result',
      size: 110,
      cell: ({ row }) => (
        <ResultLabel
          log={row.original}
          className={showTarget ? 'font-medium' : 'resource-status before:size-2 before:rounded-full before:bg-current'}
        />
      ),
    },
    {
      id: 'details',
      header: () => <span className="sr-only">Actions</span>,
      size: showTarget ? 108 : 152,
      cell: ({ row }) => (
        <div className="flex justify-end">
          <AsciiButton
            type="button"
            variant="quiet"
            size="sm"
            aria-label={`View details for ${getActionLabel(row.original)} at ${new Date(row.original.createdAt).toLocaleString(timestampLocale)}`}
            onClick={(event) => {
              event.stopPropagation()
              onViewDetails(row.original, event.currentTarget)
            }}
          >
            View details
            {!showTarget && <ChevronRight className="size-3.5" aria-hidden />}
          </AsciiButton>
        </div>
      ),
    },
  ]

  return columns
}
