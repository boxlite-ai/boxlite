/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */
import { useLayoutEffect, useRef } from 'react'
import { generatePath } from 'react-router-dom'
import { DEFAULT_PAGE_SIZE } from '@/constants/Pagination'
import { RoutePath } from '@/enums/RoutePath'
import { Button } from '@/components/ui/button'
import { ListBoxesPaginatedSortEnum as Field } from '@boxlite-ai/api-client'

import { ResourceFilterEmptyState } from '@/components/ResourceLayout'
import { isCheckpointBoxIdle } from '@/lib/checkpoints'
import { AsciiButton } from '@/components/ascii'
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from '@/components/ui/dropdown-menu'
import { getBoxDisplayName, getBoxRouteId } from '@/lib/box-identity'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { cn, getRelativeTimeString } from '@/lib/utils'
import { isRecoverable, isStartable, isStoppable, isTransitioning } from '@/lib/utils/box'
import { OrganizationRolePermissionsEnum, Box } from '@boxlite-ai/api-client'
import {
  Check,
  Copy,
  ArrowUp,
  ArrowDown,
  Loader2,
  MoreHorizontal,
  Square,
  Plus,
  Play,
  RotateCcw,
  SquareTerminal,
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
  isPageFetching = false,
  isPageLocked = isPageFetching,
  handleStart,
  handleStop,
  handleDelete,
  onCreateCheckpoint,
  onRowClick,
  onTerminal,
  selectedId,
  sorting,
  onSortingChange,
  capacitySort,
  onCapacitySort,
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

  // Chromium can blur a disabled control during the DOM update, before layout effects run.
  const focusedControl = useRef<HTMLElement | null>(null)
  useLayoutEffect(() => {
    if (isPageLocked) {
      if (!focusedControl.current) return
      // Moving to search and then blurring it also leaves the body active.
      const cancelRestore = (event: FocusEvent) => {
        if (event.target !== document.body) focusedControl.current = null
      }
      document.addEventListener('focusin', cancelRestore, true)
      return () => document.removeEventListener('focusin', cancelRestore, true)
    }
    const target = focusedControl.current
    focusedControl.current = null
    if (target?.isConnected && document.activeElement === document.body) target.focus({ preventScroll: true })
  }, [isPageLocked])

  const hasFilter = Boolean(filters.idOrName || filters.states?.length)
  const pageIndex = pagination.pageIndex
  const pageSize = pagination.pageSize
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
              aria-label={`Open terminal for ${getBoxDisplayName(box)}${onTerminal ? '' : ' in a new tab'}`}
              title={onTerminal ? 'Terminal' : 'Open terminal in a new tab'}
              onClick={(event) => {
                if (onTerminal && !(event.metaKey || event.ctrlKey || event.shiftKey || event.altKey)) {
                  event.preventDefault()
                  onTerminal(box)
                }
              }}
              target="_blank"
              rel="noreferrer"
            >
              <SquareTerminal className={iconClassName} strokeWidth={1.8} />
              {showLabels && 'Terminal'}
            </a>
          </Button>
        )}
        {writePermitted && recoverable && (
          <AsciiButton
            variant="quiet"
            size="icon"
            title="Recover"
            disabled={!!boxIsLoading[box.id] || !!boxStateIsTransitioning[box.id]}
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
            disabled={!!boxIsLoading[box.id] || !!boxStateIsTransitioning[box.id]}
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
            <DropdownMenuTrigger asChild disabled={isPageLocked}>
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
                <DropdownMenuItem disabled={isPageLocked} onSelect={() => handleStop(box.id)}>
                  <Square className="size-4" /> Stop
                </DropdownMenuItem>
              )}
              {canCheckpoint && (
                <DropdownMenuItem disabled={isPageLocked} onSelect={() => onCreateCheckpoint?.(box)}>
                  <Plus className="size-4" /> Checkpoint
                </DropdownMenuItem>
              )}
              {deletePermitted && (
                <DropdownMenuItem
                  className="cursor-pointer text-destructive focus:text-destructive"
                  disabled={isPageLocked || !!boxIsLoading[box.id]}
                  onSelect={() => handleDelete(box.id)}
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

  function column(label: string, field: Field | 'cpu' | 'memory') {
    const capacity = field === 'cpu' || field === 'memory'
    if (capacity && !onCapacitySort) return <th scope="col">{label}</th>
    const sort = capacitySort ?? sorting
    const active = sort.field === field
    const ascending = sort.direction === 'asc'
    const direction = active && ascending ? 'desc' : 'asc'
    const Arrow = ascending ? ArrowUp : ArrowDown
    return (
      <th scope="col" aria-sort={active ? (ascending ? 'ascending' : 'descending') : undefined}>
        <button
          type="button"
          onClick={() => (capacity ? onCapacitySort?.({ field, direction }) : onSortingChange({ field, direction }))}
        >
          {label}
          {active && <Arrow className="size-3" />}
        </button>
      </th>
    )
  }

  const detailLink = (box: Box) =>
    generatePath(RoutePath.BOX_DETAILS, { boxId: encodeURIComponent(getBoxRouteId(box)) })
  return (
    <div
      className="box-collection"
      onFocusCapture={({ target }) => {
        if (!isPageLocked) focusedControl.current = target
      }}
      onBlurCapture={() => {
        if (!isPageLocked) focusedControl.current = null
      }}
    >
      <div className="box-scroll" inert={isPageLocked || undefined} hidden={view !== 'list'} aria-busy={isPageFetching}>
        {!data.length ? (
          emptyState
        ) : (
          <table aria-label="Boxes" className="boxes-table">
            <thead>
              <tr>
                {column('Box', Field.NAME)}
                {column('Status', Field.STATE)}
                <th scope="col">Image</th>
                {column('CPU', 'cpu')}
                {column('Memory', 'memory')}
                {column('Last event', Field.UPDATED_AT)}
                <th scope="col">
                  <span className="sr-only">Actions</span>
                </th>
              </tr>
            </thead>
            <tbody>
              {data.map((box) => {
                const name = getBoxDisplayName(box)
                const selected = box.id === selectedId
                return (
                  <tr
                    key={box.id}
                    onClick={() => {
                      if (!isSelectingText()) onRowClick?.(box)
                    }}
                    className={cn('group', onRowClick && 'cursor-pointer', selected && 'is-selected')}
                  >
                    <td>
                      <div className="box-identity">
                        <Cube />
                        <div className="min-w-0">
                          <a
                            className="box-name"
                            title={name}
                            href={detailLink(box)}
                            aria-current={(selected && view === 'list') || undefined}
                            onClick={(event) => {
                              event.stopPropagation()
                              if (!onRowClick || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey)
                                return
                              event.preventDefault()
                              if (!isSelectingText()) onRowClick(box)
                            }}
                          >
                            {name}
                          </a>
                          <span className="box-sub truncate" title={box.image}>
                            {box.image ?? '—'}
                          </span>
                        </div>
                        <CopyNameButton name={name} className="box-copy" />
                      </div>
                    </td>
                    <td>
                      <BoxStatusIndicator box={box} />
                    </td>
                    <td>
                      <span className="block truncate" title={box.image}>
                        {box.image ?? '—'}
                      </span>
                    </td>
                    <td>{box.cpu ?? '—'} vCPU</td>
                    <td>{box.memory ?? '—'} GiB</td>
                    <td title={box.updatedAt}>{getRelativeTimeString(box.updatedAt, '—').relativeTimeString}</td>
                    <td onClick={(event) => event.stopPropagation()}>
                      <div className="box-actions">{renderActions(box)}</div>
                    </td>
                  </tr>
                )
              })}
            </tbody>
          </table>
        )}
      </div>
      <div
        inert={isPageLocked || undefined}
        hidden={view !== 'cards'}
        className="box-scroll box-grid"
        role="region"
        aria-label="Box cards"
        aria-busy={isPageFetching}
      >
        {!data.length
          ? emptyState
          : data.map((box) => {
              const name = getBoxDisplayName(box)
              const selected = box.id === selectedId
              return (
                <div
                  key={box.id}
                  role="group"
                  aria-label={name}
                  onClick={() => {
                    if (!isSelectingText()) onRowClick?.(box)
                  }}
                  className={cn('box-card group', onRowClick && 'cursor-pointer', selected && 'is-selected')}
                >
                  <div className="flex min-w-0 items-center justify-between gap-2">
                    <div className="box-identity">
                      <Cube />
                      <button
                        className="box-name"
                        type="button"
                        title={name}
                        disabled={!onRowClick}
                        aria-current={(selected && view === 'cards') || undefined}
                      >
                        {name}
                      </button>
                      <CopyNameButton name={name} className="box-copy" />
                    </div>
                    <BoxStatusIndicator box={box} />
                  </div>
                  <span className="truncate font-mono text-meta text-muted-foreground" title={box.image}>
                    {box.image ?? '—'}
                  </span>
                  <div className="flex items-center justify-between gap-1 border-t pt-2 text-meta text-muted-foreground">
                    <span title={box.updatedAt}>{getRelativeTimeString(box.updatedAt, '—').relativeTimeString}</span>
                    <div className="box-actions" onClick={(e) => e.stopPropagation()}>
                      {renderActions(box, undefined, 'size-4', true)}
                    </div>
                  </div>
                </div>
              )
            })}
      </div>
      {pageCount > 1 || pageIndex > 0 || pageSize !== DEFAULT_PAGE_SIZE ? (
        <ResourcePagination
          pageIndex={pageIndex}
          pageSize={pageSize}
          pageCount={pageCount}
          totalItems={totalItems}
          isPagingLocked={isPageLocked}
          isPageFetching={isPageFetching}
          itemRangeLabel={itemRangeLabel}
          onPaginationChange={onPaginationChange}
        />
      ) : (
        <div className="box-count" role="status">
          {isPageFetching
            ? 'Loading Boxes…'
            : totalItems.toLocaleString('en-US') + (totalItems === 1 ? ' Box' : ' Boxes')}
        </div>
      )}
    </div>
  )
}

function Cube() {
  return (
    <svg
      className="box-cube"
      viewBox="0 0 26 28"
      fill="none"
      stroke="currentColor"
      strokeLinejoin="round"
      strokeWidth="1.1"
      aria-hidden="true"
    >
      <path d="M13 1 24 7.3v13L13 27 2 20.3v-13Z" fill="hsl(var(--background))" />
      <path d="m2 7.3 11 6.5 11-6.5v13L13 27 2 20.3Z" fill="currentColor" fillOpacity=".08" />
      <path d="M13 13.8v13L24 20.3v-13Z" fill="currentColor" fillOpacity=".13" />
    </svg>
  )
}
