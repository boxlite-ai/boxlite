/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */
import { generatePath } from 'react-router-dom'
import { DEFAULT_PAGE_SIZE } from '@/constants/Pagination'
import { RoutePath } from '@/enums/RoutePath'
import { Button } from '@/components/ui/button'
import { TechnicalText } from '@/components/TechnicalText'
import { BoxResourceIcon } from '@/components/ResourceStateIcon'

import { ResourceFilterEmptyState } from '@/components/ResourceLayout'
import { isCheckpointBoxIdle } from '@/lib/checkpoints'
import { AsciiButton } from '@/components/ascii'
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from '@/components/ui/dropdown-menu'
import { getBoxDisplayName, getBoxPublicIdLabel, getBoxRouteId } from '@/lib/box-identity'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { cn, getRelativeTimeString } from '@/lib/utils'
import { isRecoverable, isStartable, isStoppable, isTransitioning } from '@/lib/utils/box'
import { OrganizationRolePermissionsEnum, Box } from '@boxlite-ai/api-client'
import {
  Check,
  Copy,
  Layers,
  Loader2,
  MoreHorizontal,
  Square,
  Plus,
  Play,
  RotateCcw,
  Terminal,
  Trash2,
} from '@/components/ui/icon'
import { useCopyToClipboard } from '@/hooks/useCopyToClipboard'
import { BoxStatusIndicator } from '@/components/boxes/box-presentation'
import { BoxTableProps } from './types'
import { ResourcePagination } from '@/components/ResourcePagination'

// Releasing a drag-selection (e.g. selecting a box name to copy it) fires a
// click on the row; navigating away then would discard the selection mid-copy.
function isSelectingText(): boolean {
  const selection = window.getSelection()
  return selection != null && !selection.isCollapsed
}

/** Copies a box name without triggering navigation from its parent row. */
function CopyNameButton({ name, className }: { name: string; className?: string }) {
  const [copied, copy] = useCopyToClipboard({ timeout: 1300 })

  return (
    <button
      type="button"
      title="Copy name"
      aria-label={copied === name ? 'Copied name' : 'Copy name'}
      onClick={(e) => {
        e.stopPropagation()
        void copy(name)
      }}
      className={`inline-flex size-6 shrink-0 items-center justify-center text-muted-foreground transition-opacity hover:text-foreground focus-visible:opacity-100 focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 ${className ?? ''}`}
    >
      {copied === name ? <Check className="size-[13px] text-success" /> : <Copy className="size-[13px]" />}
    </button>
  )
}

/**
 * Renders comparison rows and responsive cards with the same permission- and state-gated actions.
 * Callers own mutations and pagination; action clicks stay separate from row navigation.
 */
export function BoxTable({
  view = 'cards',
  data,
  boxIsLoading,
  boxStateIsTransitioning,
  loading,
  isPageFetching = false,
  handleStart,
  handleStop,
  handleDelete,
  onCreateCheckpoint,
  onRowClick,
  pagination,
  pageCount,
  totalItems,
  onPaginationChange,
  handleRecover,
  filters,
  onFiltersChange,
}: BoxTableProps) {
  const { authenticatedUserHasPermission } = useSelectedOrganization()
  const writePermitted = authenticatedUserHasPermission(OrganizationRolePermissionsEnum.WRITE_BOXES)
  const deletePermitted = authenticatedUserHasPermission(OrganizationRolePermissionsEnum.DELETE_BOXES)

  const hasFilter = Boolean(filters.idOrName)
  const pageIndex = pagination.pageIndex
  const pageSize = pagination.pageSize
  const isPagingLocked = loading || isPageFetching
  const shownFirstItem = totalItems === 0 || data.length === 0 ? 0 : Math.min(pageIndex * pageSize + 1, totalItems)
  const shownLastItem =
    totalItems === 0 || data.length === 0 ? 0 : Math.min(pageIndex * pageSize + data.length, totalItems)
  const itemRangeLabel = isPageFetching
    ? 'Loading boxes...'
    : totalItems === 0
      ? 'Showing 0 boxes'
      : `Showing ${shownFirstItem.toLocaleString('en-US')}-${shownLastItem.toLocaleString('en-US')} of ${totalItems.toLocaleString('en-US')} boxes`

  const renderActions = (box: Box, buttonClassName?: string, iconClassName = 'size-4', showLabels = false) => {
    const startable = isStartable(box)
    const stoppable = isStoppable(box)
    const recoverable = isRecoverable(box)
    const transitioning = isTransitioning(box)
    const canStop = writePermitted && stoppable && !boxIsLoading[box.id] && !boxStateIsTransitioning[box.id]
    const canCheckpoint =
      writePermitted &&
      onCreateCheckpoint &&
      isCheckpointBoxIdle(box) &&
      !boxIsLoading[box.id] &&
      !boxStateIsTransitioning[box.id]

    return (
      <>
        {stoppable && !boxIsLoading[box.id] && !boxStateIsTransitioning[box.id] && (
          <Button asChild variant="quiet" size="icon-sm" className={cn('bg-muted text-foreground', buttonClassName)}>
            <a
              href={generatePath(RoutePath.BOX_TERMINAL, { boxId: encodeURIComponent(getBoxRouteId(box)) })}
              aria-label={`Open terminal for ${getBoxDisplayName(box)} in a new tab`}
              title="Open terminal in a new tab"
              target="_blank"
              rel="noreferrer"
            >
              <Terminal className={iconClassName} strokeWidth={1.8} />
              {showLabels && 'Terminal'}
            </a>
          </Button>
        )}
        {writePermitted && recoverable && (
          <AsciiButton
            variant="quiet"
            size="icon"
            title="Recover"
            aria-label="Recover"
            onClick={() => handleRecover(box.id)}
            className={buttonClassName}
          >
            <RotateCcw className={iconClassName} strokeWidth={1.3} />
            {showLabels && 'Recover'}
          </AsciiButton>
        )}
        {writePermitted && startable && (
          <AsciiButton
            variant="quiet"
            size="icon"
            title="Start"
            aria-label="Start"
            onClick={() => handleStart(box.id)}
            className={buttonClassName}
          >
            <Play className={iconClassName} strokeWidth={1.3} />
            {showLabels && 'Start'}
          </AsciiButton>
        )}
        {writePermitted && transitioning && !startable && !stoppable && !recoverable && (
          <AsciiButton
            variant="quiet"
            size="icon"
            title="Working…"
            aria-label="Working…"
            onClick={() => undefined}
            disabled
            className={buttonClassName}
          >
            <Loader2 className={`${iconClassName} animate-spin`} strokeWidth={1.3} />
          </AsciiButton>
        )}
        {(canStop || canCheckpoint || deletePermitted) && (
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <AsciiButton
                variant="quiet"
                size="icon"
                aria-label={`Actions for ${getBoxDisplayName(box)}`}
                className={buttonClassName}
                type="button"
                title="More"
              >
                <MoreHorizontal className={iconClassName} strokeWidth={1.3} />
              </AsciiButton>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end" className="min-w-[12rem]">
              {canStop && (
                <DropdownMenuItem onClick={() => handleStop(box.id)}>
                  <Square className="size-4" /> Stop
                </DropdownMenuItem>
              )}
              {canCheckpoint && (
                <DropdownMenuItem onClick={() => onCreateCheckpoint?.(box)}>
                  <Plus className="size-4" /> Checkpoint
                </DropdownMenuItem>
              )}
              {deletePermitted && (
                <DropdownMenuItem
                  className="cursor-pointer text-destructive focus:text-destructive"
                  onClick={() => handleDelete(box.id)}
                >
                  <Trash2 className="size-4" />
                  Delete
                </DropdownMenuItem>
              )}
            </DropdownMenuContent>
          </DropdownMenu>
        )}
      </>
    )
  }

  // An organization with no Boxes is sent to Quickstart, so only a filter can empty the table.
  const emptyState = hasFilter ? (
    <ResourceFilterEmptyState title="No matching Boxes" onClear={() => onFiltersChange({})} />
  ) : null

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div
        className={cn('scroll-edge hidden min-h-0 flex-1 scroll-pt-12 overflow-auto', view === 'list' && 'md:block')}
        aria-busy={loading || isPageFetching}
      >
        {!loading && !data.length ? (
          emptyState
        ) : (
          <table
            aria-label="Boxes"
            className="resource-table w-full min-w-[648px] table-fixed text-left max-lg:[&_td]:px-2 max-lg:[&_th]:px-2"
          >
            <thead className="sticky top-0 z-10 border-y border-border">
              <tr>
                <th className="w-[27%]">Box</th>
                <th className="w-28 lg:w-32">Status</th>
                <th>Image</th>
                <th className="w-[76px] lg:w-24">CPU</th>
                <th className="w-[76px] lg:w-24">Memory</th>
                <th className="w-28 text-right lg:w-32">Actions</th>
              </tr>
            </thead>
            <tbody className={cn(isPageFetching && 'opacity-60 transition-opacity')}>
              {loading
                ? Array.from({ length: 5 }, (_, i) => (
                    <tr key={i}>
                      <td colSpan={6}>
                        <div className="h-4 w-40 motion-safe:animate-pulse bg-card" />
                      </td>
                    </tr>
                  ))
                : data.map((box) => {
                    const name = getBoxDisplayName(box)
                    const id = getBoxPublicIdLabel(box)
                    return (
                      <tr
                        key={box.id}
                        onClick={() => {
                          if (!isSelectingText()) onRowClick?.(box)
                        }}
                        className={cn(
                          'group border-b transition-colors hover:bg-control-hover focus-within:bg-control-hover',
                          onRowClick && 'cursor-pointer',
                          boxIsLoading[box.id] && 'pointer-events-none',
                        )}
                      >
                        <td>
                          <div className="flex h-11 items-center gap-3">
                            <BoxResourceIcon box={box} className="size-7" />
                            <div className="min-w-0 flex-1">
                              <div className="flex items-center gap-1">
                                <a
                                  className="resource-link font-sans"
                                  title={name}
                                  href={`/dashboard/boxes/${encodeURIComponent(getBoxRouteId(box))}`}
                                  onClick={(event) => {
                                    event.stopPropagation()
                                    if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return
                                    if (onRowClick) {
                                      event.preventDefault()
                                      if (!isSelectingText()) onRowClick(box)
                                    }
                                  }}
                                >
                                  {name}
                                </a>
                                <CopyNameButton
                                  name={name}
                                  className="opacity-0 group-hover:opacity-100 group-focus-within:opacity-100"
                                />
                              </div>
                              {name !== id && (
                                <div className="truncate font-mono text-muted-foreground" title={id}>
                                  {id}
                                </div>
                              )}
                            </div>
                          </div>
                        </td>
                        <td>
                          <BoxStatusIndicator box={box} />
                        </td>
                        <td>
                          <TechnicalText
                            className="block truncate [&>[data-part=prefix]]:block [&>[data-part=prefix]]:truncate"
                            value={box.image ?? '—'}
                          />
                        </td>
                        <td className="whitespace-nowrap font-mono">{box.cpu ?? '—'} vCPU</td>
                        <td className="whitespace-nowrap font-mono">{box.memory ?? '—'} GiB</td>
                        <td onClick={(event) => event.stopPropagation()}>
                          <div className="flex justify-end gap-1">{renderActions(box)}</div>
                        </td>
                      </tr>
                    )
                  })}
            </tbody>
          </table>
        )}
      </div>

      <div
        className={cn(
          'box-grid min-h-0 flex-1 overflow-y-auto',
          view === 'list' && 'md:hidden',
          isPageFetching && 'opacity-60 transition-opacity',
        )}
        role="region"
        aria-label="Box cards"
        aria-busy={loading || isPageFetching}
      >
        {loading
          ? Array.from({ length: 4 }).map((_, i) => (
              <div key={i} className="border border-border bg-card p-4">
                <div className="h-4 w-36 animate-pulse bg-background" />
                <div className="mt-4 h-3 w-52 animate-pulse bg-background" />
              </div>
            ))
          : data.length === 0
            ? emptyState
            : data.map((box) => {
                const name = getBoxDisplayName(box)
                const created = getRelativeTimeString(box.createdAt).relativeTimeString
                const busy = boxIsLoading[box.id]

                return (
                  <div
                    key={box.id}
                    role="group"
                    aria-label={name}
                    onClick={() => {
                      if (isSelectingText()) return
                      onRowClick?.(box)
                    }}
                    className={`box-card group ${
                      onRowClick ? 'cursor-pointer' : ''
                    } ${busy ? 'pointer-events-none' : ''}`}
                  >
                    <div className="flex min-w-0 items-center gap-3">
                      <BoxResourceIcon box={box} className="size-9" />
                      <div className="min-w-0 flex-1">
                        <div className="flex min-w-0 items-center gap-1">
                          <button
                            type="button"
                            className="min-h-6 truncate text-em font-bold hover:underline"
                            title={name}
                            disabled={busy || !onRowClick}
                          >
                            {name}
                          </button>
                          <CopyNameButton name={name} className="opacity-70 hover:opacity-100" />
                        </div>
                      </div>
                      <BoxStatusIndicator box={box} className="shrink-0 text-muted-foreground" />
                    </div>
                    <div className="my-4 flex min-w-0 items-center gap-2 text-muted-foreground">
                      <Layers aria-hidden="true" className="size-4 shrink-0" />
                      <TechnicalText
                        className="relative truncate text-meta [&>[data-part=prefix]]:sr-only"
                        value={box.image ?? '—'}
                      />
                    </div>
                    <div className="flex flex-wrap items-center justify-between gap-1 border-t pt-3">
                      <span className="text-meta text-muted-foreground">{created}</span>
                      <span className="box-actions flex gap-1" onClick={(e) => e.stopPropagation()}>
                        {renderActions(box, 'h-9 w-auto min-w-9 rounded-[8px] px-2', 'size-4', true)}
                      </span>
                    </div>
                  </div>
                )
              })}
      </div>

      {(pageCount > 1 || pageIndex > 0 || pageSize !== DEFAULT_PAGE_SIZE) && (
        <ResourcePagination
          pageIndex={pageIndex}
          pageSize={pageSize}
          pageCount={pageCount}
          totalItems={totalItems}
          isPagingLocked={isPagingLocked}
          isPageFetching={isPageFetching}
          itemRangeLabel={itemRangeLabel}
          onPaginationChange={onPaginationChange}
        />
      )}
    </div>
  )
}
