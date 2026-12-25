/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { useEffect, useRef, useState, useMemo, type ReactNode } from 'react'
import type { Box } from '@boxlite-ai/api-client'
import { BoxTable } from './index'
import { BoxInspector } from './BoxInspector'
import type { BoxTableProps } from './types'

interface BrowserProps extends BoxTableProps {
  listFallback: ReactNode
  onSelectionChange: (id?: string, replace?: boolean) => void
}

type Tab = 'Overview' | 'Metrics' | 'Audit' | 'Terminal'

/** Selection belongs to one organization. Only the initial desktop visit selects automatically. */
export function BoxBrowser({ listFallback, onSelectionChange, ...props }: BrowserProps) {
  const { data: rows, view, isPageLocked, capacitySort, selectedId } = props
  // The service only sorts identity, state and timestamps. Never sort a partial page by capacity.
  const complete = rows.length === props.totalItems && props.pageCount <= 1 && props.pagination.pageIndex === 0
  const data = useMemo(() => {
    if (!complete || !capacitySort) return rows
    const { field, direction } = capacitySort
    return [...rows].sort((a, b) => (a[field] - b[field]) * (direction === 'asc' ? 1 : -1))
  }, [capacitySort, complete, rows])
  const root = useRef<HTMLDivElement>(null)
  // Keep only the inspector on the last confirmed page during an unknown result.
  const [confirmed, setConfirmed] = useState<Box[]>([])
  useEffect(() => {
    if (!isPageLocked) setConfirmed(data)
  }, [data, isPageLocked])
  const inspectorRows = isPageLocked ? confirmed : data
  const selection = selectedId ?? (window.innerWidth >= 665 ? inspectorRows[0]?.id : undefined)
  const index = inspectorRows.findIndex((box) => box.id === selection)
  const box = inspectorRows[index]
  const [expanded, setExpanded] = useState(false)
  const [detail, setDetail] = useState<{ tab: Tab; id?: string }>({ tab: 'Overview' })
  // History navigation must never start a shell on a different Box.
  const tab = detail.tab === 'Terminal' && detail.id !== box?.id ? 'Overview' : detail.tab

  function select(next?: Box, terminal = false) {
    onSelectionChange(next?.id)
    setDetail({ id: next?.id, tab: terminal ? 'Terminal' : 'Overview' })
    if (!next) setExpanded(false)
  }
  function move(delta: number) {
    const next = data[index + delta]
    if (!next || isPageLocked) return
    onSelectionChange(next.id)
  }
  function close() {
    const trigger = root.current?.querySelector<HTMLElement>('[aria-current="true"]')
    select()
    requestAnimationFrame(() => {
      trigger?.focus({ preventScroll: true })
      trigger?.scrollIntoView?.({ block: 'nearest' })
    })
  }
  useEffect(() => {
    if (isPageLocked) return
    if (selectedId === undefined || (selectedId !== 'none' && !box)) {
      onSelectionChange(box?.id, true)
    }
    if (!box && confirmed.some((row) => row.id === selectedId) && document.activeElement === document.body) {
      root.current?.closest('main')?.querySelector<HTMLInputElement>('.box-tools input')?.focus({ preventScroll: true })
    }
  }, [selectedId, box, confirmed, isPageLocked, onSelectionChange])
  useEffect(() => {
    if (!box) setExpanded(false)
    if (detail.tab === 'Terminal' && (detail.id !== box?.id || box?.state !== 'started')) {
      setDetail({ tab: 'Overview' })
    }
  }, [detail, box])
  useEffect(() => {
    if (!box?.id) return
    const trigger = root.current?.querySelector<HTMLElement>('[aria-current="true"]')
    if (trigger?.offsetWidth) {
      trigger.scrollIntoView({ block: 'nearest' })
      if (document.activeElement?.matches('.box-name')) trigger.focus({ preventScroll: true })
    } else if (window.innerWidth < 665) root.current?.querySelector<HTMLElement>('h2')?.focus({ preventScroll: true })
  }, [box?.id, view, expanded])
  useEffect(() => {
    if (!box) return
    function onKey(event: KeyboardEvent) {
      if (
        event.defaultPrevented ||
        event.altKey ||
        event.metaKey ||
        event.ctrlKey ||
        event.shiftKey ||
        document.querySelector('[role="dialog"],[role="alertdialog"],[role="menu"]') ||
        (event.target instanceof Element &&
          event.target.closest('input,textarea,select,[role="checkbox"],[contenteditable],[aria-label="Box terminal"]'))
      )
        return
      if (event.target !== document.body && !root.current?.contains(event.target as Node)) return
      if (event.key === 'Escape') close()
      else if (event.key === 'ArrowUp' || event.key === 'ArrowDown') {
        event.preventDefault()
        move(event.key === 'ArrowUp' ? -1 : 1)
      }
    }
    document.addEventListener('keydown', onKey)
    return () => document.removeEventListener('keydown', onKey)
  })
  return (
    <div ref={root} className="box-split" data-expanded={expanded && !!box}>
      {listFallback || (
        <BoxTable
          {...props}
          data={data}
          capacitySort={complete ? capacitySort : undefined}
          onCapacitySort={complete ? props.onCapacitySort : undefined}
          selectedId={box?.id}
          onRowClick={(next) => (next.id === selection ? close() : select(next))}
          onTerminal={(next) => select(next, true)}
        />
      )}
      {box && (
        <BoxInspector
          box={box}
          index={index}
          total={inspectorRows.length}
          expanded={expanded}
          isPageLocked={!!isPageLocked}
          busy={!!(props.boxIsLoading[box.id] || props.boxStateIsTransitioning[box.id])}
          onMove={move}
          onExpand={() => setExpanded(!expanded)}
          onClose={close}
          tab={tab}
          setTab={(tab) => setDetail({ tab, id: box.id })}
          handleStart={props.handleStart}
          handleStop={props.handleStop}
          handleRecover={props.handleRecover}
        />
      )}
    </div>
  )
}
