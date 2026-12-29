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
import { TextSearch } from '@/components/ui/icon'
import { type CSSProperties, useEffect, useRef, useState } from 'react'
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
  const columns = getColumns(showTarget, setSelectedLog, timestampLocale)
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
    <div className="flex min-h-0 flex-1 flex-col">
      <div ref={frameRef} className="flex min-h-0 flex-1 flex-col rounded-md border [&>div]:min-h-0">
        <Table className="record-table">
          <TableHeader className="sticky top-0 z-10 bg-background">
            {table.getHeaderGroups().map((headerGroup) => (
              <TableRow key={headerGroup.id}>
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
                  onClick={() => setSelectedLog(row.original)}
                >
                  {row.getVisibleCells().map((cell, index) => {
                    const actions = cell.column.id === 'details'
                    return (
                      <TableCell
                        key={cell.id}
                        className={cn(columnWidth, actions && 'record-actions')}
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
  onViewDetails: (log: AuditLog) => void,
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
          <div className="space-y-1">
            <div className="font-medium truncate">{relativeTimeString}</div>
            <div className="text-body text-muted-foreground truncate">{localeString}</div>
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
      cell: ({ row }) => <ResultLabel log={row.original} className="font-medium" />,
    },
    {
      id: 'details',
      header: () => <span className="sr-only">Actions</span>,
      size: 108,
      cell: ({ row }) => (
        <div className="flex justify-end">
          <AsciiButton
            type="button"
            variant="quiet"
            size="sm"
            aria-label={`View details for ${getActionLabel(row.original)} at ${new Date(row.original.createdAt).toLocaleString(timestampLocale)}`}
            onClick={(event) => {
              event.stopPropagation()
              onViewDetails(row.original)
            }}
          >
            View details
          </AsciiButton>
        </div>
      ),
    },
  ]

  return columns
}
