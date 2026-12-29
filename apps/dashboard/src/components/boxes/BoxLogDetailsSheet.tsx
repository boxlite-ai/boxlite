/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { CopyButton } from '@/components/CopyButton'
import { Button } from '@/components/ui/button'
import { X } from '@/components/ui/icon'
import { ScrollArea } from '@/components/ui/scroll-area'
import { Separator } from '@/components/ui/separator'
import { Sheet, SheetContent, SheetHeader, SheetTitle } from '@/components/ui/sheet'
import { type BoxLogEntry } from '@/hooks/useBoxLogs'
import { cn } from '@/lib/utils'
import type { ReactNode } from 'react'

function Field({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="flex items-start justify-between gap-4">
      <span className="shrink-0 text-body text-muted-foreground">{label}</span>
      <div className="min-w-0 break-all text-right text-body">{children}</div>
    </div>
  )
}

function CopyableValue({ value, label }: { value: string; label: string }) {
  return (
    <div className="group/copy-button flex items-center justify-end gap-1">
      <span className="font-mono">{value}</span>
      <CopyButton value={value} size="icon-xs" tooltipText={`Copy ${label}`} />
    </div>
  )
}

export function BoxLogDetailsSheet({
  log,
  onOpenChange,
  onFilterExecution,
}: {
  log: BoxLogEntry | null
  onOpenChange: (open: boolean) => void
  onFilterExecution?: (executionId: string) => void
}) {
  if (!log) return null

  const sourceLabel = log.source === 'main' ? 'Main process' : 'Exec command'
  const isNotice = log.body.startsWith('[boxlite] logs rate-limited')
  const isErr = log.stream === 'stderr' && !isNotice

  return (
    <Sheet open onOpenChange={onOpenChange}>
      <SheetContent className="flex w-dvw flex-col gap-0 p-0 sm:w-[520px] [&>button]:hidden" side="right">
        <SheetHeader className="flex flex-row items-center justify-between space-y-0 p-4 px-5">
          <SheetTitle className="text-section font-medium">Log entry</SheetTitle>
          <Button variant="ghost" size="icon-sm" onClick={() => onOpenChange(false)}>
            <X className="size-4" />
            <span className="sr-only">Close</span>
          </Button>
        </SheetHeader>

        <Separator />

        <ScrollArea fade="mask" className="min-h-0 flex-1">
          <div className="flex flex-col gap-3 px-5 py-4">
            <Field label="Time">
              <CopyableValue value={log.timestamp} label="UTC timestamp" />
            </Field>
            <Field label="Local time">{new Date(log.timestamp).toLocaleString()}</Field>
            <Field label="Source">{sourceLabel}</Field>
            <Field label="Stream">
              <span className={cn('font-mono', isErr ? 'text-destructive-foreground' : 'text-foreground')}>
                {log.stream}
              </span>
            </Field>
            {log.executionId && (
              <Field label="Execution ID">
                <div className="flex flex-col items-end gap-1.5">
                  <CopyableValue value={log.executionId} label="execution ID" />
                  {onFilterExecution && (
                    <Button
                      variant="outline"
                      size="sm"
                      type="button"
                      className="h-7 text-meta"
                      onClick={() => {
                        onFilterExecution(log.executionId)
                        onOpenChange(false)
                      }}
                    >
                      Filter this execution
                    </Button>
                  )}
                </div>
              </Field>
            )}

            <Separator className="my-1" />

            <div className="space-y-2">
              <div className="flex items-center justify-between">
                <span className="text-body text-muted-foreground">Output</span>
                <CopyButton value={log.body} size="icon-xs" tooltipText="Copy output" />
              </div>
              <pre
                className={cn(
                  'overflow-x-auto whitespace-pre-wrap break-words rounded-control border border-border bg-secondary/40 p-3 font-mono text-meta leading-5',
                  isErr ? 'text-destructive-foreground' : isNotice ? 'text-warning-foreground' : 'text-foreground',
                )}
              >
                {log.body}
              </pre>
            </div>
          </div>
        </ScrollArea>
      </SheetContent>
    </Sheet>
  )
}
