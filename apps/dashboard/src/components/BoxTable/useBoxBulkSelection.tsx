/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { useState } from 'react'
import type { Box } from '@boxlite-ai/api-client'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogTrigger,
} from '@/components/ui/alert-dialog'
import { getBoxDisplayName } from '@/lib/box-identity'
import { pluralize } from '@/lib/utils'
import { supportsBulkAction } from '@/lib/utils/box'
import type { BoxTableProps } from './types'

export function useBoxBulkSelection(props: BoxTableProps, write: boolean, remove: boolean) {
  const { data, boxIsLoading, boxStateIsTransitioning, isPageLocked = props.isPageFetching } = props
  const locked = isPageLocked || props.bulkRunning
  const [checked, setChecked] = useState(new Set<string>())
  const page = JSON.stringify([props.pagination, props.filters])
  const [previousPage, setPreviousPage] = useState(page)
  const eligible = data.filter(
    (box) =>
      !boxIsLoading[box.id] &&
      !boxStateIsTransitioning[box.id] &&
      ((write && (supportsBulkAction(box, 'Start') || supportsBulkAction(box, 'Stop'))) ||
        (remove && supportsBulkAction(box, 'Delete'))),
  )
  const eligibleIds = new Set(eligible.map((box) => box.id))
  const selected = eligible.filter((box) => checked.has(box.id))
  // Permanently drop a confirmed removal so a later poll cannot re-arm it.
  if (page !== previousPage) {
    setPreviousPage(page)
    setChecked(new Set())
  } else if ((!isPageLocked || !(write || remove)) && selected.length < checked.size) {
    setChecked(new Set(selected.map((box) => box.id)))
  }
  const start = write ? selected.filter((box) => supportsBulkAction(box, 'Start')) : []
  const stop = write ? selected.filter((box) => supportsBulkAction(box, 'Stop')) : []
  const deletions = remove ? selected.filter((box) => supportsBulkAction(box, 'Delete')) : []
  const all = selected.length > 0 && selected.length === eligible.length

  function submit(targets: Box[], run: (ids: string[]) => void) {
    if (locked || !targets.length) return
    const ids = new Set(targets.map((box) => box.id))
    setChecked(new Set([...checked].filter((id) => !ids.has(id))))
    run([...ids])
  }

  function checkbox(box: Box) {
    return (
      (write || remove) && (
        <label className="box-check" onClick={(event) => event.stopPropagation()}>
          <Checkbox
            className="border-muted-foreground"
            aria-label={`Select ${getBoxDisplayName(box)}`}
            disabled={locked || !eligibleIds.has(box.id)}
            checked={checked.has(box.id)}
            onCheckedChange={(value) => {
              const next = new Set(checked)
              if (value) next.add(box.id)
              else next.delete(box.id)
              setChecked(next)
            }}
          />
        </label>
      )
    )
  }

  const toolbar = (write || remove) && data.length > 0 && (
    <div className="box-bulk" role="group" aria-label="Bulk actions">
      <Button
        size="sm"
        variant="quiet"
        disabled={locked || !eligible.length || all}
        onClick={() => setChecked(eligibleIds)}
      >
        Select page
      </Button>
      {selected.length > 0 && (
        <>
          <span role="status">{selected.length} selected</span>
          <Button size="sm" variant="quiet" onClick={() => setChecked(new Set())}>
            Clear
          </Button>
          <div className="box-bulk-buttons">
            {start.length > 0 && (
              <Button
                size="sm"
                variant="outline"
                disabled={locked}
                onClick={() => submit(start, props.handleBulkStart)}
              >
                Start {start.length}
              </Button>
            )}
            {stop.length > 0 && (
              <Button size="sm" variant="outline" disabled={locked} onClick={() => submit(stop, props.handleBulkStop)}>
                Stop {stop.length}
              </Button>
            )}
            {deletions.length > 0 && (
              <AlertDialog key={JSON.stringify(deletions.map((box) => [box.id, getBoxDisplayName(box)]))}>
                <AlertDialogTrigger asChild>
                  <Button size="sm" variant="danger" disabled={locked}>
                    Delete {deletions.length}
                  </Button>
                </AlertDialogTrigger>
                <AlertDialogContent>
                  <AlertDialogHeader>
                    <AlertDialogTitle>Delete {pluralize(deletions.length, 'Box', 'Boxes')}?</AlertDialogTitle>
                    <AlertDialogDescription>
                      This permanently removes each listed Box and everything on its disk. This cannot be undone.
                    </AlertDialogDescription>
                  </AlertDialogHeader>
                  <ul
                    className="max-h-[40svh] overflow-y-auto break-all text-body"
                    tabIndex={0}
                    aria-label="Boxes to delete"
                  >
                    {deletions.map((box) => (
                      <li key={box.id}>{getBoxDisplayName(box)}</li>
                    ))}
                  </ul>
                  <AlertDialogFooter>
                    <AlertDialogCancel>Cancel</AlertDialogCancel>
                    <AlertDialogAction
                      variant="destructive"
                      disabled={locked}
                      onClick={() => submit(deletions, props.handleBulkDelete)}
                    >
                      Delete
                    </AlertDialogAction>
                  </AlertDialogFooter>
                </AlertDialogContent>
              </AlertDialog>
            )}
          </div>
        </>
      )}
    </div>
  )
  return { checkbox, toolbar }
}
