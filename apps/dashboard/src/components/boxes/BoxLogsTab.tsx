/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Button } from '@/components/ui/button'
import { Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle } from '@/components/ui/empty'
import { ArrowDown, ArrowDownToLine, FileText, RefreshCw, X } from '@/components/ui/icon'
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from '@/components/ui/table'
import { ToggleGroup, ToggleGroupItem } from '@/components/ui/toggle-group'
import { type BoxLogEntry, type BoxLogSource, type BoxLogStream, getHttpStatus, useBoxLogs } from '@/hooks/useBoxLogs'
import { cn } from '@/lib/utils'
import { type Box } from '@boxlite-ai/api-client'
import { subHours, subMinutes } from 'date-fns'
import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { BoxLogDetailsSheet } from './BoxLogDetailsSheet'

type RangeKey = '15m' | '1h' | '6h' | '24h' | '3d'
type SourceFilter = 'all' | BoxLogSource
type StreamFilter = 'all' | BoxLogStream

const PRESETS: readonly { key: RangeKey; label: string; computeFrom: (now: Date) => Date }[] = [
  { key: '15m', label: '15m', computeFrom: (n) => subMinutes(n, 15) },
  { key: '1h', label: '1h', computeFrom: (n) => subHours(n, 1) },
  { key: '6h', label: '6h', computeFrom: (n) => subHours(n, 6) },
  { key: '24h', label: '24h', computeFrom: (n) => subHours(n, 24) },
  { key: '3d', label: '3d', computeFrom: (n) => subHours(n, 72) },
]

const CHOICES = 'rounded-control border border-border bg-background p-0.5'
const CHOICE =
  'h-7 min-w-9 rounded-inset px-2 font-semibold text-muted-foreground data-[state=on]:bg-selection data-[state=on]:text-primary focus-visible:outline focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring'

function pad2(n: number) {
  return String(n).padStart(2, '0')
}

function pad3(n: number) {
  return String(n).padStart(3, '0')
}

function formatLineTimeUtc(timestamp: string, multiDay: boolean) {
  const date = new Date(timestamp)
  if (Number.isNaN(date.getTime())) return timestamp
  const time = `${pad2(date.getUTCHours())}:${pad2(date.getUTCMinutes())}:${pad2(date.getUTCSeconds())}.${pad3(date.getUTCMilliseconds())}`
  if (!multiDay) return time
  return `${pad2(date.getUTCMonth() + 1)}-${pad2(date.getUTCDate())} ${time}`
}

function shortExecLabel(executionId: string) {
  if (!executionId) return 'exec'
  return `exec · ${executionId.slice(-4)}`
}

export function isRateLimitNotice(entry: BoxLogEntry) {
  return entry.body.startsWith('[boxlite] logs rate-limited')
}

function nextRefreshDate(prev: Date) {
  const now = Date.now()
  return now > prev.getTime() ? new Date(now) : new Date(prev.getTime() + 1)
}

function LogsSkeleton() {
  return (
    <div className="divide-y divide-border/60" role="status" aria-label="Loading logs">
      {Array.from({ length: 10 }, (_, i) => (
        <div key={i} className="flex items-center gap-4 px-4 py-2.5">
          <Skeleton className="h-4 w-24 shrink-0 rounded-inset" />
          <Skeleton className="h-4 w-20 shrink-0 rounded-inset" />
          <Skeleton className="h-4 w-12 shrink-0 rounded-inset" />
          <Skeleton className="h-4 rounded-inset" style={{ width: `${38 + (i % 5) * 11}%` }} />
        </div>
      ))}
    </div>
  )
}

export function BoxLogsTab({ box, refreshSignal }: { box: Box; refreshSignal?: number }) {
  const [range, setRange] = useState<RangeKey>('1h')
  const [source, setSource] = useState<SourceFilter>('all')
  const [stream, setStream] = useState<StreamFilter>('all')
  const [executionId, setExecutionId] = useState('')
  const [now, setNow] = useState(() => new Date())
  const [selectedLog, setSelectedLog] = useState<BoxLogEntry | null>(null)
  const [atBottom, setAtBottom] = useState(true)
  const frameRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    setSelectedLog(null)
  }, [box.id, range, source, stream, executionId])

  useEffect(() => {
    if (!refreshSignal) return
    setNow((prev) => nextRefreshDate(prev))
  }, [refreshSignal])

  const activePreset = PRESETS.find((p) => p.key === range) ?? PRESETS[1]
  const resolvedFrom = useMemo(() => activePreset.computeFrom(now), [activePreset, now])
  const multiDay = range === '3d'

  const { data, isLoading, isError, error, isFetching, isPlaceholderData } = useBoxLogs(box.id, {
    from: resolvedFrom,
    to: now,
    source: source === 'all' ? undefined : source,
    stream: stream === 'all' ? undefined : stream,
    executionId: executionId || undefined,
    limit: 500,
  })

  const allItems = useMemo(() => data?.items ?? [], [data?.items])

  const errorCount = useMemo(
    () => allItems.filter((item) => item.stream === 'stderr' && !isRateLimitNotice(item)).length,
    [allItems],
  )

  const getScroller = useCallback(() => frameRef.current?.firstElementChild as HTMLElement | null, [])

  const scrollToBottom = useCallback(() => {
    const scroller = getScroller()
    if (!scroller) return
    scroller.scrollTop = scroller.scrollHeight
    setAtBottom(true)
  }, [getScroller])

  useEffect(() => {
    if (atBottom) {
      scrollToBottom()
    }
  }, [allItems, atBottom, scrollToBottom])

  useEffect(() => {
    const scroller = getScroller()
    if (!scroller) return
    const syncBottom = () => {
      setAtBottom(scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight < 36)
    }
    syncBottom()
    scroller.addEventListener('scroll', syncBottom, { passive: true })
    return () => scroller.removeEventListener('scroll', syncBottom)
  }, [getScroller, allItems])

  const handleDownload = () => {
    const lines = allItems
      .map((entry) => {
        const meta = entry.executionId
          ? `${entry.source}/${entry.stream} ${entry.executionId}`
          : `${entry.source}/${entry.stream}`
        return `${entry.timestamp} [${meta}] ${entry.body}`
      })
      .join('\n')
    const blob = new Blob([lines], { type: 'text/plain;charset=utf-8' })
    const url = URL.createObjectURL(blob)
    const link = document.createElement('a')
    const safeName = (box.name || box.id).replace(/[^a-zA-Z0-9._-]+/g, '-')
    link.href = url
    link.download = `${safeName}-${range}.log`
    link.click()
    window.setTimeout(() => URL.revokeObjectURL(url), 1000)
  }

  const errorStatus = isError ? getHttpStatus(error) : undefined
  const isDisabledByOrg = errorStatus === 403
  const isUnavailable = errorStatus === 503
  const hasFilters = Boolean(executionId || source !== 'all' || stream !== 'all')

  return (
    <div className="flex min-h-0 flex-1 flex-col gap-3 pt-1">
      {/* Minimal toolbar: matches Metrics + Audit */}
      <div className="flex flex-none flex-wrap items-center gap-2">
        <ToggleGroup
          type="single"
          aria-label="Time range"
          value={range}
          onValueChange={(v) => {
            if (v) {
              setRange(v as RangeKey)
              setNow((prev) => nextRefreshDate(prev))
            }
          }}
          spacing={0.5}
          size="sm"
          className={CHOICES}
        >
          {PRESETS.map((p) => (
            <ToggleGroupItem key={p.key} value={p.key} className={CHOICE}>
              {p.label}
            </ToggleGroupItem>
          ))}
        </ToggleGroup>

        <Select
          value={source}
          onValueChange={(v) => {
            setSource(v as SourceFilter)
            setNow((prev) => nextRefreshDate(prev))
          }}
        >
          <SelectTrigger aria-label="Log source" className="h-9 w-[140px] rounded-control text-body">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="all">All sources</SelectItem>
            <SelectItem value="main">Main process</SelectItem>
            <SelectItem value="exec">Exec commands</SelectItem>
          </SelectContent>
        </Select>

        <Select
          value={stream}
          onValueChange={(v) => {
            setStream(v as StreamFilter)
            setNow((prev) => nextRefreshDate(prev))
          }}
        >
          <SelectTrigger aria-label="Output stream" className="h-9 w-[124px] rounded-control text-body">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="all">All output</SelectItem>
            <SelectItem value="stdout">stdout</SelectItem>
            <SelectItem value="stderr">stderr only</SelectItem>
          </SelectContent>
        </Select>

        {executionId && (
          <span className="inline-flex h-9 items-center gap-1 rounded-control border border-border bg-secondary pl-2.5 pr-1 font-mono text-meta text-foreground">
            <span>{executionId}</span>
            <button
              type="button"
              onClick={() => {
                setExecutionId('')
                setNow((prev) => nextRefreshDate(prev))
              }}
              aria-label="Clear execution filter"
              className="inline-flex size-6 items-center justify-center rounded-inset text-muted-foreground hover:bg-muted hover:text-foreground focus-visible:outline focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring [@media(pointer:coarse)]:size-8"
            >
              <X className="size-3.5" />
            </button>
          </span>
        )}

        <div className="ml-auto flex items-center gap-2">
          <Button
            variant="quiet"
            size="icon"
            type="button"
            disabled={!allItems.length || isPlaceholderData}
            onClick={handleDownload}
            aria-label="Download logs"
            title="Download logs (.log)"
          >
            <ArrowDownToLine className="size-4" />
          </Button>

          <Button
            variant="outline"
            size="icon"
            type="button"
            onClick={() => setNow((prev) => nextRefreshDate(prev))}
            disabled={isFetching}
            aria-label="Refresh logs"
            title="Refresh logs"
          >
            <RefreshCw className={cn('size-4', isFetching && 'animate-spin')} />
          </Button>
        </div>
      </div>

      {/* Native bordered Table frame (exact sibling of AuditLogTable) */}
      <div
        ref={frameRef}
        className="relative flex min-h-0 flex-1 flex-col overflow-hidden rounded-surface border border-border bg-background [&>div]:min-h-0"
      >
        {isLoading ? (
          <LogsSkeleton />
        ) : isDisabledByOrg ? (
          <Empty role="status" className="flex-1 border-0">
            <EmptyHeader>
              <EmptyMedia variant="icon">
                <FileText className="size-4" />
              </EmptyMedia>
              <EmptyTitle>Runtime logs are not enabled</EmptyTitle>
              <EmptyDescription>
                Runtime log collection is not enabled for this organization. Contact{' '}
                <a
                  href="mailto:support@boxlite.ai?subject=Enable%20runtime%20logs"
                  className="rounded-inset focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring"
                >
                  support@boxlite.ai
                </a>{' '}
                to enable it.
              </EmptyDescription>
            </EmptyHeader>
          </Empty>
        ) : isUnavailable ? (
          <Empty role="status" className="flex-1 border-0">
            <EmptyHeader>
              <EmptyMedia variant="icon">
                <FileText className="size-4" />
              </EmptyMedia>
              <EmptyTitle>Runtime logs are unavailable</EmptyTitle>
              <EmptyDescription>Runtime log storage is not configured in this environment.</EmptyDescription>
            </EmptyHeader>
          </Empty>
        ) : isError ? (
          <Empty role="alert" className="flex-1 border-0">
            <EmptyHeader>
              <EmptyTitle>Failed to load logs</EmptyTitle>
              <EmptyDescription>Something went wrong while fetching runtime logs.</EmptyDescription>
            </EmptyHeader>
            <Button variant="outline" size="sm" onClick={() => setNow((prev) => nextRefreshDate(prev))}>
              <RefreshCw className="size-4" />
              Retry
            </Button>
          </Empty>
        ) : allItems.length === 0 ? (
          <Empty role="status" className="flex-1 border-0">
            <EmptyHeader>
              <EmptyMedia variant="icon">
                <FileText className="size-4" />
              </EmptyMedia>
              <EmptyTitle>{hasFilters ? 'No matching logs' : 'No logs yet'}</EmptyTitle>
              <EmptyDescription>
                {hasFilters
                  ? 'Try adjusting the time range or clearing your filters.'
                  : 'Output from the main process and exec commands appears here. Interactive terminal sessions are not recorded.'}
              </EmptyDescription>
            </EmptyHeader>
          </Empty>
        ) : (
          <Table className="min-w-[560px] table-fixed">
            <TableHeader className="sticky top-0 z-10 bg-background [&_th]:relative [&_th]:after:absolute [&_th]:after:inset-x-0 [&_th]:after:bottom-0 [&_th]:after:h-px [&_th]:after:bg-border">
              <TableRow className="border-b-0 hover:bg-background">
                <TableHead className={multiDay ? 'w-[164px]' : 'w-[120px]'}>Time</TableHead>
                <TableHead className="w-[124px]">Source</TableHead>
                <TableHead className="w-[78px]">Stream</TableHead>
                <TableHead>Output</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody className="[&_tr]:h-10">
              {allItems.map((entry, index) => {
                const notice = isRateLimitNotice(entry)
                const isErr = entry.stream === 'stderr' && !notice
                const isSelected = selectedLog === entry
                return (
                  <TableRow
                    key={`${entry.timestamp}-${index}`}
                    tabIndex={0}
                    role="button"
                    aria-label={`Inspect log entry at ${formatLineTimeUtc(entry.timestamp, multiDay)} UTC`}
                    data-state={isSelected ? 'selected' : undefined}
                    onClick={() => setSelectedLog(entry)}
                    onKeyDown={(event) => {
                      if (event.key === 'Enter' || event.key === ' ') {
                        event.preventDefault()
                        setSelectedLog(entry)
                      }
                    }}
                    className="cursor-pointer border-border/60 focus-visible:outline focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring"
                  >
                    <TableCell
                      className="py-2 font-mono text-meta tabular-nums text-muted-foreground"
                      title={entry.timestamp}
                    >
                      {formatLineTimeUtc(entry.timestamp, multiDay)}
                    </TableCell>
                    <TableCell className="truncate py-2 font-mono text-meta">
                      {entry.source === 'exec' ? (
                        <span className="text-info-foreground">{shortExecLabel(entry.executionId)}</span>
                      ) : (
                        <span className="text-muted-foreground">main</span>
                      )}
                    </TableCell>
                    <TableCell className="py-2 font-mono text-meta">
                      <span className={isErr ? 'text-destructive-foreground' : 'text-muted-foreground'}>
                        {entry.stream}
                      </span>
                    </TableCell>
                    <TableCell
                      className={cn(
                        'max-w-0 truncate py-2 font-mono text-meta',
                        isErr ? 'text-destructive-foreground' : notice ? 'text-warning-foreground' : 'text-foreground',
                      )}
                    >
                      {entry.body}
                    </TableCell>
                  </TableRow>
                )
              })}
            </TableBody>
          </Table>
        )}

        {!atBottom && allItems.length > 0 && (
          <Button
            variant="outline"
            size="sm"
            type="button"
            onClick={scrollToBottom}
            className="absolute bottom-3 right-4 h-8 gap-1.5 rounded-full bg-popover text-meta"
          >
            <ArrowDown className="size-3.5" />
            Latest
          </Button>
        )}
      </div>

      {/* Footer matching AuditLogs */}
      {!isDisabledByOrg && !isUnavailable && (
        <div className="flex flex-none flex-wrap items-center justify-between gap-2 text-meta text-muted-foreground">
          <div className="flex items-center gap-2 tabular-nums">
            <span>{data?.hasMore ? `Latest ${allItems.length} lines` : `Lines: ${allItems.length}`}</span>
            {errorCount > 0 && (
              <>
                <span aria-hidden>·</span>
                <span className="text-destructive-foreground">{errorCount} stderr</span>
              </>
            )}
          </div>
          <span>UTC · Kept for 3 days</span>
        </div>
      )}

      <BoxLogDetailsSheet
        log={selectedLog}
        onOpenChange={(open) => {
          if (!open) setSelectedLog(null)
        }}
        onFilterExecution={(execId) => {
          setExecutionId(execId)
          setNow((prev) => nextRefreshDate(prev))
        }}
      />
    </div>
  )
}
