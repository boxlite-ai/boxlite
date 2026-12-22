/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { useEffect, useRef, useState, useMemo } from 'react'
import type { Box } from '@boxlite-ai/api-client'
import { BoxTable } from './index'
import { BoxInspector } from './BoxInspector'
import type { BoxTableProps, CapacitySort } from './types'

/** Selection belongs to one organization. Only the initial desktop visit selects automatically. */
export function BoxBrowser(props: BoxTableProps) {
  const { data: rows, view, isPageFetching } = props
  // The service only sorts identity, state and timestamps. Never sort a partial page by capacity.
  const complete = rows.length === props.totalItems && props.pageCount <= 1 && props.pagination.pageIndex === 0
  const [capacitySort, setCapacitySort] = useState<CapacitySort>()
  const data = useMemo(() => {
    if (!complete || !capacitySort) return rows
    const { field, direction } = capacitySort
    return [...rows].sort((a, b) => (a[field] - b[field]) * (direction === 'asc' ? 1 : -1))
  }, [capacitySort, complete, rows])
  useEffect(() => {
    if (!complete) setCapacitySort(undefined)
  }, [complete])
  const root = useRef<HTMLDivElement>(null)
  const [selection, setSelection] = useState(() => (window.innerWidth >= 665 ? data[0]?.id : undefined))
  const [expanded, setExpanded] = useState(false)
  const [tab, setTab] = useState<'Overview' | 'Audit' | 'Terminal'>('Overview')
  const index = data.findIndex((box) => box.id === selection)
  const box = data[index]

  function select(next?: Box, terminal = false) {
    setSelection(next?.id)
    setTab(terminal ? 'Terminal' : 'Overview')
    if (!next) setExpanded(false)
  }
  function move(delta: number) {
    const next = data[index + delta]
    if (!next || isPageFetching) return
    setSelection(next.id)
    // An open shell belongs to exactly one Box. Switching rows never starts a new one.
    if (tab === 'Terminal') setTab('Overview')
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
    if (!isPageFetching && selection && !box) {
      setSelection(undefined)
      setExpanded(false)
      setTab('Overview')
    }
    if (tab === 'Terminal' && box?.state !== 'started') setTab('Overview')
  }, [selection, box, isPageFetching, tab])
  useEffect(() => {
    if (!selection) return
    const trigger = root.current?.querySelector<HTMLElement>('[aria-current="true"]')
    if (trigger?.offsetWidth) {
      trigger.scrollIntoView({ block: 'nearest' })
      if (document.activeElement?.matches('.box-name')) trigger.focus({ preventScroll: true })
    } else if (window.innerWidth < 665) root.current?.querySelector<HTMLElement>('h2')?.focus({ preventScroll: true })
  }, [selection, view, expanded])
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
          event.target.closest('input,textarea,select,[contenteditable],[aria-label="Box terminal"]'))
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
      <BoxTable
        {...props}
        data={data}
        capacitySort={complete ? capacitySort : undefined}
        onCapacitySort={complete ? setCapacitySort : undefined}
        onSortingChange={(sort) => {
          setCapacitySort(undefined)
          props.onSortingChange(sort)
        }}
        selectedId={box?.id}
        onRowClick={(next) => (next.id === selection ? close() : select(next))}
        onTerminal={(next) => select(next, true)}
      />
      {box && (
        <BoxInspector
          box={box}
          index={index}
          total={data.length}
          expanded={expanded}
          busy={!!(isPageFetching || props.boxIsLoading[box.id] || props.boxStateIsTransitioning[box.id])}
          onMove={move}
          onExpand={() => setExpanded(!expanded)}
          onClose={close}
          tab={tab}
          setTab={setTab}
          handleStart={props.handleStart}
          handleStop={props.handleStop}
          handleRecover={props.handleRecover}
        />
      )}
    </div>
  )
}
