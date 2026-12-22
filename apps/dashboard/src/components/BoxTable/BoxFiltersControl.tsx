/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { useContext, useEffect, useRef } from 'react'
import { BoxSearchShortcut } from '@/contexts/BoxSearchShortcut'
import { ListBoxesPaginatedStatesEnum as State } from '@boxlite-ai/api-client'
import { ListFilter, X, Check } from '@/components/ui/icon'
import { Popover, PopoverContent, PopoverTrigger } from '@/components/ui/popover'
import { ResourceFilter, StatusIndicator } from '@/components/ResourceLayout'
import type { BoxFilters } from '@/hooks/useBoxes'

const statuses = [
  { label: 'Running', states: [State.STARTED], color: 'success' },
  { label: 'Stopped', states: [State.STOPPED], color: 'muted-foreground' },
  { label: 'Error', states: [State.ERROR], color: 'destructive' },
  { label: 'Starting', states: [State.CREATING, State.STARTING, State.RESTORING], color: 'warning' },
  { label: 'Stopping', states: [State.STOPPING], color: 'warning' },
  { label: 'Resizing', states: [State.RESIZING], color: 'warning' },
  { label: 'Deleting', states: [State.DESTROYING], color: 'warning' },
]

export function BoxFiltersControl({
  filters,
  onChange,
  count,
}: {
  filters: BoxFilters
  onChange: (next: BoxFilters) => void
  count: string | number
}) {
  const tools = useRef<HTMLDivElement>(null)
  const shortcutEnabled = useContext(BoxSearchShortcut)
  const selected = statuses.filter((option) => filters.states?.includes(option.states[0]))
  function toggle(option: (typeof statuses)[number]) {
    const next = selected.includes(option) ? selected.filter((item) => item !== option) : [...selected, option]
    onChange({ ...filters, states: next.length ? next.flatMap((item) => item.states) : undefined })
  }
  useEffect(() => {
    if (!shortcutEnabled) return
    const focusSearch = (event: KeyboardEvent) => {
      if (
        event.key !== '/' ||
        event.defaultPrevented ||
        event.metaKey ||
        event.ctrlKey ||
        event.altKey ||
        document.querySelector('[role="dialog"],[role="alertdialog"],[role="menu"]') ||
        (event.target instanceof Element && event.target.closest('input,textarea,select,[contenteditable],.xterm'))
      )
        return
      const input = tools.current?.querySelector('input')
      if (input?.offsetWidth) {
        event.preventDefault()
        input.select()
      }
    }
    document.addEventListener('keydown', focusSearch)
    return () => document.removeEventListener('keydown', focusSearch)
  }, [shortcutEnabled])
  return (
    <>
      <div className="box-tools" ref={tools}>
        <ResourceFilter
          label="Search by name or ID"
          placeholder="Name or ID"
          value={filters.idOrName ?? ''}
          onChange={(value) => onChange({ ...filters, idOrName: value || undefined })}
          count={
            filters.idOrName ? (
              <span className="flex items-center gap-1">
                {count}
                <button
                  type="button"
                  aria-label="Clear search"
                  onClick={() => {
                    onChange({ ...filters, idOrName: undefined })
                    tools.current?.querySelector('input')?.focus()
                  }}
                >
                  <X className="size-3.5" />
                </button>
              </span>
            ) : null
          }
        />
        <Popover>
          <PopoverTrigger asChild>
            <button type="button" className="box-filter-toggle" aria-label="Filter by status">
              <ListFilter className="size-4" />
              Filter
            </button>
          </PopoverTrigger>
          <PopoverContent aria-label="Filter by status" align="end" className="w-[190px] p-1.5">
            <p className="px-2 py-1 text-meta font-semibold text-muted-foreground">Status</p>
            {statuses.map((option) => (
              <button
                key={option.label}
                type="button"
                aria-pressed={selected.includes(option)}
                title={option.label === 'Starting' ? 'Includes image pulls and restores' : undefined}
                onClick={() => toggle(option)}
                className="flex min-h-9 w-full items-center justify-between rounded-control px-2 hover:bg-muted"
              >
                <StatusIndicator label={option.label} color={`hsl(var(--${option.color}))`} />
                {selected.includes(option) && <Check className="size-4" />}
              </button>
            ))}
          </PopoverContent>
        </Popover>
      </div>
      {selected.length > 0 && (
        <div className="box-chips">
          {selected.map((option) => (
            <button
              key={option.label}
              type="button"
              aria-label={`Remove ${option.label} filter`}
              onClick={() => toggle(option)}
            >
              <StatusIndicator label={option.label} color={`hsl(var(--${option.color}))`} />
              <X className="size-3" />
            </button>
          ))}
        </div>
      )}
    </>
  )
}
