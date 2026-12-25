/*
 * Copyright Daytona Platforms Inc.
 * Modified by BoxLite AI, 2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import React, { useState, useCallback, useMemo } from 'react'
import { useBoxMetrics, MetricsQueryParams } from '@/hooks/useBoxMetrics'
import { Button } from '@/components/ui/button'
import { ChartContainer, ChartTooltip, ChartConfig } from '@/components/ui/chart'
import { Skeleton } from '@/components/ui/skeleton'
import { AreaChart, Area, XAxis, YAxis, CartesianGrid, ReferenceLine } from 'recharts'
import { Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle } from '@/components/ui/empty'
import { RefreshCw, BarChart3 } from '@/components/ui/icon'
import { ToggleGroup, ToggleGroupItem } from '@/components/ui/toggle-group'
import { format, subMinutes, subHours, subDays } from 'date-fns'
import type { MetricSeries } from '@/types/telemetry'

const BYTES_TO_GIB = 1024 * 1024 * 1024
const SYNC_ID = 'box-metrics-sync'
const EMPTY_CONFIG: ChartConfig = {}

const COLOR = {
  cpu: 'hsl(var(--chart-1))',
  cpuPeak: 'hsl(var(--chart-5))',
  memory: 'hsl(var(--chart-2))',
  disk: 'hsl(var(--chart-3))',
  rx: 'hsl(var(--chart-1))',
  tx: 'hsl(var(--chart-3))',
  limit: 'hsl(var(--muted-foreground))',
} as const

type PresetKey = '15m' | '1h' | '6h' | '24h' | '7d'
type UnitMode = '%' | 'GiB'
type MetricKey = 'cpu' | 'memory' | 'network' | 'disk'

const PRESETS: readonly { key: PresetKey; label: string; computeFrom: (now: Date) => Date; spanMs: number }[] = [
  { key: '15m', label: '15m', computeFrom: (n) => subMinutes(n, 15), spanMs: 15 * 60_000 },
  { key: '1h', label: '1h', computeFrom: (n) => subHours(n, 1), spanMs: 3_600_000 },
  { key: '6h', label: '6h', computeFrom: (n) => subHours(n, 6), spanMs: 6 * 3_600_000 },
  { key: '24h', label: '24h', computeFrom: (n) => subHours(n, 24), spanMs: 24 * 3_600_000 },
  { key: '7d', label: '7d', computeFrom: (n) => subDays(n, 7), spanMs: 7 * 86_400_000 },
]

interface UnifiedPoint {
  timestamp: string
  cpu: number | null
  cpuPeak: number | null
  memPct: number | null
  memUsed: number | null
  memTotal: number | null
  memUsedGiB: number | null
  memTotalGiB: number | null
  diskPct: number | null
  diskUsed: number | null
  diskTotal: number | null
  diskUsedGiB: number | null
  diskTotalGiB: number | null
  rx: number | null
  tx: number | null
}

function fmtPct(v: number | null): string {
  if (v == null) return '—'
  return `${v >= 100 ? v.toFixed(0) : v.toFixed(1)}%`
}

function fmtGiB(bytes: number | null): string {
  if (bytes == null) return '—'
  const gib = bytes / BYTES_TO_GIB
  return `${gib >= 10 ? gib.toFixed(1) : gib.toFixed(2)} GiB`
}

function fmtRate(bytesPerSec: number | null): string {
  if (bytesPerSec == null) return '—'
  if (bytesPerSec >= 1024 * 1024 * 1024) return `${(bytesPerSec / (1024 * 1024 * 1024)).toFixed(1)} GB/s`
  if (bytesPerSec >= 1024 * 1024) return `${(bytesPerSec / (1024 * 1024)).toFixed(1)} MB/s`
  if (bytesPerSec >= 1024) return `${(bytesPerSec / 1024).toFixed(1)} KB/s`
  return `${Math.round(bytesPerSec)} B/s`
}

function fmtRateAxis(bytesPerSec: number): string {
  if (bytesPerSec >= 1024 * 1024 * 1024) return `${(bytesPerSec / (1024 * 1024 * 1024)).toFixed(1)}G/s`
  if (bytesPerSec >= 1024 * 1024) return `${(bytesPerSec / (1024 * 1024)).toFixed(1)}M/s`
  if (bytesPerSec >= 1024) return `${Math.round(bytesPerSec / 1024)}K/s`
  return `${Math.round(bytesPerSec)}B/s`
}

function fmtTime(timestamp: string, multiDay: boolean): string {
  try {
    return format(new Date(timestamp), multiDay ? 'MM-dd HH:mm' : 'HH:mm')
  } catch {
    return timestamp
  }
}

function fmtTooltipTime(label: unknown): string {
  try {
    return format(new Date(String(label)), 'yyyy-MM-dd HH:mm:ss')
  } catch {
    return String(label)
  }
}

function meterColor(pct: number | null, fallback: string): string {
  if (pct == null) return fallback
  if (pct >= 90) return 'hsl(var(--destructive))'
  if (pct >= 80) return 'hsl(var(--warning))'
  return fallback
}

function toGiB(bytes: number | null): number | null {
  return bytes != null ? Number((bytes / BYTES_TO_GIB).toFixed(3)) : null
}

function buildUnifiedData(series: MetricSeries[]): UnifiedPoint[] {
  const byName = new Map<string, Map<string, number | null>>()
  const tsSet = new Set<string>()
  for (const s of series) {
    const map = new Map<string, number | null>()
    for (const p of s.dataPoints) {
      tsSet.add(p.timestamp)
      map.set(p.timestamp, p.value ?? null)
    }
    byName.set(s.metricName, map)
  }
  const read = (key: string, ts: string) => byName.get(`boxlite.box.${key}`)?.get(ts) ?? null
  return Array.from(tsSet)
    .sort()
    .map((timestamp) => {
      const memUsed = read('memory.usage', timestamp)
      const memTotal = read('memory.limit', timestamp)
      const diskUsed = read('filesystem.usage', timestamp)
      const diskTotal = read('filesystem.total', timestamp)
      return {
        timestamp,
        cpu: read('cpu.utilization', timestamp),
        cpuPeak: read('cpu.peak', timestamp),
        memPct: read('memory.utilization', timestamp),
        memUsed,
        memTotal,
        memUsedGiB: toGiB(memUsed),
        memTotalGiB: toGiB(memTotal),
        diskPct: read('filesystem.utilization', timestamp),
        diskUsed,
        diskTotal,
        diskUsedGiB: toGiB(diskUsed),
        diskTotalGiB: toGiB(diskTotal),
        rx: read('network.rx', timestamp),
        tx: read('network.tx', timestamp),
      }
    })
}

function summarize(points: UnifiedPoint[]) {
  const last = <K extends keyof UnifiedPoint>(k: K): number | null => {
    for (let i = points.length - 1; i >= 0; i--) {
      const v = points[i][k]
      if (typeof v === 'number') return v
    }
    return null
  }
  const avg = <K extends keyof UnifiedPoint>(k: K): number | null => {
    let sum = 0
    let count = 0
    for (const p of points) {
      const v = p[k]
      if (typeof v === 'number') {
        sum += v
        count++
      }
    }
    return count ? sum / count : null
  }
  const peak = <K extends keyof UnifiedPoint>(k: K): number | null => {
    let max: number | null = null
    for (const p of points) {
      const v = p[k]
      if (typeof v === 'number' && (max === null || v > max)) max = v
    }
    return max
  }
  return {
    cpuCur: last('cpu'),
    cpuAvg: avg('cpu'),
    cpuPeak: peak('cpuPeak') ?? peak('cpu'),
    memPctCur: last('memPct'),
    memUsedCur: last('memUsed'),
    memTotalCur: last('memTotal'),
    diskPctCur: last('diskPct'),
    diskUsedCur: last('diskUsed'),
    diskTotalCur: last('diskTotal'),
    rxCur: last('rx'),
    txCur: last('tx'),
  }
}

function RichTooltip({
  active,
  label,
  payload,
  rows,
}: {
  active?: boolean
  label?: unknown
  payload?: Array<{ payload?: UnifiedPoint }>
  rows: (pt: UnifiedPoint) => Array<{ label: string; value: string; color?: string }>
}) {
  if (!active || !payload?.length || !payload[0]?.payload) return null
  const pt = payload[0].payload
  return (
    <div className="border border-border bg-background px-2.5 py-2 text-meta">
      <div className="mb-1.5 font-mono text-muted-foreground">{fmtTooltipTime(label)}</div>
      <div className="flex flex-col gap-1">
        {rows(pt).map((r) => (
          <div key={r.label} className="flex items-center justify-between gap-4">
            <span className="inline-flex items-center gap-1.5 text-muted-foreground">
              {r.color && <span className="inline-block size-2" style={{ backgroundColor: r.color }} />}
              {r.label}
            </span>
            <span className="font-mono font-medium tabular-nums text-foreground">{r.value}</span>
          </div>
        ))}
      </div>
    </div>
  )
}

function HeaderMeterDivider({ pct, color }: { pct: number | null; color: string }) {
  const width = pct == null ? 0 : Math.min(100, Math.max(0, pct))
  return (
    <div className="h-[2px] w-full bg-border/50">
      <div className="h-full" style={{ width: `${width}%`, backgroundColor: meterColor(pct, color) }} />
    </div>
  )
}

function UnitToggle({ value, onChange }: { value: UnitMode; onChange: (mode: UnitMode) => void }) {
  return (
    <ToggleGroup
      type="single"
      value={value}
      onValueChange={(v) => {
        if (v) onChange(v as UnitMode)
      }}
      variant="outline"
      size="sm"
    >
      <ToggleGroupItem value="%" className="h-5 px-1.5 font-mono text-meta">
        %
      </ToggleGroupItem>
      <ToggleGroupItem value="GiB" className="h-5 px-1.5 font-mono text-meta">
        GiB
      </ToggleGroupItem>
    </ToggleGroup>
  )
}

function MetricsSkeleton({ compact = false }: { compact?: boolean }) {
  if (compact) {
    return (
      <div className="overflow-hidden rounded-surface border border-border/70">
        <div className="grid grid-cols-2 border-b border-border/60">
          {[0, 1, 2, 3].map((i) => (
            <div key={i} className="flex items-center justify-between px-3 py-2">
              <Skeleton className="h-3.5 w-12" />
              <Skeleton className="h-3.5 w-10" />
            </div>
          ))}
        </div>
        <div className="p-3">
          <Skeleton className="h-[172px] w-full" />
        </div>
      </div>
    )
  }
  return (
    <div className="grid grid-cols-1 gap-3 lg:grid-cols-2">
      {[0, 1, 2, 3].map((i) => (
        <div key={i} className="border border-border/50 p-3">
          <div className="mb-3 flex items-center justify-between">
            <Skeleton className="h-4 w-24" />
            <Skeleton className="h-4 w-32" />
          </div>
          <Skeleton className="h-[164px] w-full" />
        </div>
      ))}
    </div>
  )
}

export function BoxMetricsTab({ boxId, compact = false }: { boxId: string; compact?: boolean }) {
  const [preset, setPreset] = useState<PresetKey>('1h')
  const [memUnit, setMemUnit] = useState<UnitMode>('%')
  const [diskUnit, setDiskUnit] = useState<UnitMode>('%')
  const [selectedMetric, setSelectedMetric] = useState<MetricKey>('cpu')
  const [now, setNow] = useState(() => new Date())

  React.useEffect(() => {
    const timer = setInterval(() => setNow(new Date()), 30_000)
    return () => clearInterval(timer)
  }, [])

  const activePreset = PRESETS.find((p) => p.key === preset) ?? PRESETS[1]
  const resolvedFrom = useMemo(() => activePreset.computeFrom(now), [activePreset, now])
  const resolvedTo = now
  const multiDay = activePreset.spanMs > 86_400_000
  const showPeak = activePreset.spanMs > 21_600_000
  const granularityLabel =
    activePreset.spanMs <= 21_600_000 ? '30s samples' : activePreset.spanMs <= 86_400_000 ? '5m buckets' : '30m buckets'

  const queryParams: MetricsQueryParams = { from: resolvedFrom, to: resolvedTo }
  const { data, isLoading, isError, refetch } = useBoxMetrics(boxId, queryParams)

  const points = useMemo(() => (data?.series?.length ? buildUnifiedData(data.series) : []), [data])
  const stats = useMemo(() => summarize(points), [points])
  const xFmt = useCallback((ts: string) => fmtTime(ts, multiDay), [multiDay])

  const hasCpu = points.some((p) => p.cpu != null)
  const hasMemory = points.some((p) => p.memPct != null || p.memUsed != null)
  const hasNetwork = points.some((p) => p.rx != null || p.tx != null)
  const hasDisk = points.some((p) => p.diskPct != null || p.diskUsed != null)

  const compactMetrics = useMemo(() => {
    const items: Array<{ key: MetricKey; label: string; value?: string; color: string }> = []
    if (hasCpu) items.push({ key: 'cpu', label: 'CPU', value: fmtPct(stats.cpuCur), color: COLOR.cpu })
    if (hasMemory) items.push({ key: 'memory', label: 'Memory', value: fmtPct(stats.memPctCur), color: COLOR.memory })
    if (hasNetwork) items.push({ key: 'network', label: 'Network', color: COLOR.rx })
    if (hasDisk) items.push({ key: 'disk', label: 'Disk', value: fmtPct(stats.diskPctCur), color: COLOR.disk })
    return items
  }, [hasCpu, hasMemory, hasNetwork, hasDisk, stats.cpuCur, stats.memPctCur, stats.diskPctCur])

  const activeMetric: MetricKey = compactMetrics.some((item) => item.key === selectedMetric)
    ? selectedMetric
    : (compactMetrics[0]?.key ?? 'cpu')
  const showPanel = (key: MetricKey, hasData: boolean) => hasData && (!compact || activeMetric === key)

  return (
    <div className="flex h-full min-w-0 flex-col gap-3 pt-1">
      <div className="flex shrink-0 flex-wrap items-center gap-2">
        <ToggleGroup
          type="single"
          value={preset}
          onValueChange={(v) => {
            if (v) {
              setPreset(v as PresetKey)
              setNow(new Date())
            }
          }}
          variant={compact ? 'default' : 'outline'}
          size="sm"
          className={compact ? 'rounded-control bg-muted/60 p-0.5' : undefined}
        >
          {PRESETS.map((p) => (
            <ToggleGroupItem
              key={p.key}
              value={p.key}
              className={
                compact
                  ? 'h-6 rounded-inset px-2 font-mono text-meta data-[state=on]:bg-background data-[state=on]:text-foreground'
                  : 'h-7 px-2.5 font-mono text-meta'
              }
            >
              {p.label}
            </ToggleGroupItem>
          ))}
        </ToggleGroup>

        {!compact && (
          <span className="inline-flex items-center gap-1.5 font-mono text-meta text-muted-foreground">
            <span className="inline-block size-1.5 rounded-full bg-success" />
            Live · {granularityLabel}
          </span>
        )}

        <Button
          variant="ghost"
          size="icon-sm"
          onClick={() => setNow(new Date())}
          className="ml-auto"
          aria-label="Refresh metrics"
        >
          <RefreshCw className="size-3.5" />
        </Button>
      </div>

      {isLoading ? (
        <MetricsSkeleton compact={compact} />
      ) : isError ? (
        <div className="flex min-h-0 flex-1 border border-border/50">
          <Empty className="flex-1 border-0">
            <EmptyHeader>
              <EmptyTitle>Failed to load metrics</EmptyTitle>
              <EmptyDescription>Something went wrong while fetching metrics.</EmptyDescription>
            </EmptyHeader>
            <Button variant="outline" size="sm" onClick={() => refetch()}>
              <RefreshCw className="size-4" />
              Retry
            </Button>
          </Empty>
        </div>
      ) : !points.length ? (
        <div className="flex min-h-0 flex-1 border border-border/50">
          <Empty className="flex-1 border-0">
            <EmptyHeader>
              <EmptyMedia variant="icon">
                <BarChart3 className="size-4" />
              </EmptyMedia>
              <EmptyTitle>No metrics available</EmptyTitle>
              <EmptyDescription>Metrics may take a moment to appear after the box starts.</EmptyDescription>
            </EmptyHeader>
          </Empty>
        </div>
      ) : (
        <div className="min-h-0 flex-1 overflow-y-auto">
          <div
            className={
              compact
                ? 'overflow-hidden rounded-surface border border-border/70 bg-background'
                : 'grid grid-cols-1 gap-3 pb-2 lg:grid-cols-2'
            }
          >
            {compact && compactMetrics.length > 1 && (
              <div
                className="grid grid-cols-2 border-b border-border/60 bg-muted/20"
                role="group"
                aria-label="Metric chart"
              >
                {compactMetrics.map((item, idx) => {
                  const active = item.key === activeMetric
                  return (
                    <button
                      key={item.key}
                      type="button"
                      aria-pressed={active}
                      onClick={() => setSelectedMetric(item.key)}
                      className={[
                        'relative flex items-center justify-between gap-2 px-3 py-2 text-left text-meta transition-colors',
                        idx % 2 === 0 ? 'border-r border-border/50' : '',
                        idx < 2 ? 'border-b border-border/50' : '',
                        active
                          ? 'bg-background text-foreground'
                          : 'text-muted-foreground hover:bg-background/60 hover:text-foreground',
                      ].join(' ')}
                    >
                      {active && (
                        <span
                          className="absolute inset-x-0 bottom-0 h-[2px]"
                          style={{ backgroundColor: item.color }}
                          aria-hidden="true"
                        />
                      )}
                      <span className="inline-flex items-center gap-1.5 font-medium">
                        <span className="inline-block size-1.5 shrink-0" style={{ backgroundColor: item.color }} />
                        {item.label}
                      </span>
                      {item.value != null && (
                        <span className="whitespace-nowrap font-mono font-medium tabular-nums text-foreground">
                          {item.value}
                        </span>
                      )}
                    </button>
                  )
                })}
              </div>
            )}
            {/* 1. CPU */}
            {showPanel('cpu', hasCpu) && (
              <section className={compact ? 'min-w-0 bg-background' : 'min-w-0 border border-border/50 bg-background'}>
                {!compact && (
                  <>
                    <div className="flex flex-wrap items-center gap-2 px-3.5 py-2">
                      <span className="inline-flex items-center gap-1.5 text-body font-medium text-foreground">
                        <span className="inline-block size-2" style={{ backgroundColor: COLOR.cpu }} />
                        CPU
                      </span>
                      <div className="ml-auto flex items-baseline gap-2.5 font-mono tabular-nums">
                        <span className="text-em font-medium text-foreground">{fmtPct(stats.cpuCur)}</span>
                        <span className="text-meta text-muted-foreground">
                          Avg {fmtPct(stats.cpuAvg)} · Peak {fmtPct(stats.cpuPeak)}
                        </span>
                      </div>
                    </div>
                    <HeaderMeterDivider pct={stats.cpuCur} color={COLOR.cpu} />
                  </>
                )}
                <div className="px-2.5 py-2.5">
                  <ChartContainer config={EMPTY_CONFIG} className="aspect-auto h-[164px] w-full">
                    <AreaChart data={points} syncId={SYNC_ID} margin={{ top: 6, right: 8, left: 0, bottom: 0 }}>
                      <defs>
                        <linearGradient id="bm-cpu" x1="0" y1="0" x2="0" y2="1">
                          <stop offset="0%" stopColor={COLOR.cpu} stopOpacity={0.22} />
                          <stop offset="100%" stopColor={COLOR.cpu} stopOpacity={0.01} />
                        </linearGradient>
                      </defs>
                      <CartesianGrid vertical={false} strokeDasharray="3 3" className="stroke-border/40" />
                      <XAxis
                        dataKey="timestamp"
                        tickFormatter={xFmt}
                        minTickGap={40}
                        tickLine={false}
                        axisLine={false}
                        className="text-meta"
                      />
                      <YAxis
                        width={38}
                        domain={[0, 100]}
                        tickFormatter={(v) => `${v}%`}
                        tickLine={false}
                        axisLine={false}
                        className="font-mono text-meta"
                      />
                      <ReferenceLine y={80} stroke="hsl(var(--warning))" strokeOpacity={0.35} strokeDasharray="3 3" />
                      <ChartTooltip
                        content={(props) => (
                          <RichTooltip
                            {...props}
                            rows={(pt) => [
                              { label: showPeak ? 'CPU Avg' : 'CPU', value: fmtPct(pt.cpu), color: COLOR.cpu },
                              ...(showPeak && pt.cpuPeak != null
                                ? [{ label: 'CPU Peak', value: fmtPct(pt.cpuPeak), color: COLOR.cpuPeak }]
                                : []),
                            ]}
                          />
                        )}
                      />
                      {showPeak && (
                        <Area
                          type="linear"
                          dataKey="cpuPeak"
                          stroke={COLOR.cpuPeak}
                          strokeWidth={1.25}
                          strokeDasharray="4 3"
                          fill="none"
                          dot={false}
                          connectNulls={false}
                          isAnimationActive={false}
                        />
                      )}
                      <Area
                        type="linear"
                        dataKey="cpu"
                        stroke={COLOR.cpu}
                        strokeWidth={1.75}
                        fill="url(#bm-cpu)"
                        dot={false}
                        activeDot={{ r: 3 }}
                        connectNulls={false}
                        isAnimationActive={false}
                      />
                    </AreaChart>
                  </ChartContainer>
                </div>
              </section>
            )}

            {/* 2. Memory */}
            {showPanel('memory', hasMemory) && (
              <section className={compact ? 'min-w-0 bg-background' : 'min-w-0 border border-border/50 bg-background'}>
                <div className="flex flex-wrap items-center gap-2 px-3.5 py-2">
                  {compact ? (
                    <>
                      <span className="font-mono text-meta text-muted-foreground">
                        {fmtGiB(stats.memUsedCur)} / {fmtGiB(stats.memTotalCur)}
                      </span>
                      <div className="ml-auto">
                        <UnitToggle value={memUnit} onChange={setMemUnit} />
                      </div>
                    </>
                  ) : (
                    <>
                      <span className="inline-flex items-center gap-1.5 text-body font-medium text-foreground">
                        <span className="inline-block size-2" style={{ backgroundColor: COLOR.memory }} />
                        Memory
                      </span>
                      <UnitToggle value={memUnit} onChange={setMemUnit} />
                      <div className="ml-auto flex items-baseline gap-2.5 font-mono tabular-nums">
                        <span className="text-em font-medium text-foreground">{fmtPct(stats.memPctCur)}</span>
                        <span className="text-meta text-muted-foreground">
                          {fmtGiB(stats.memUsedCur)} / {fmtGiB(stats.memTotalCur)}
                        </span>
                      </div>
                    </>
                  )}
                </div>
                {!compact && <HeaderMeterDivider pct={stats.memPctCur} color={COLOR.memory} />}
                <div className="px-2.5 py-2.5">
                  <ChartContainer config={EMPTY_CONFIG} className="aspect-auto h-[164px] w-full">
                    <AreaChart data={points} syncId={SYNC_ID} margin={{ top: 6, right: 8, left: 0, bottom: 0 }}>
                      <defs>
                        <linearGradient id="bm-mem" x1="0" y1="0" x2="0" y2="1">
                          <stop offset="0%" stopColor={COLOR.memory} stopOpacity={0.22} />
                          <stop offset="100%" stopColor={COLOR.memory} stopOpacity={0.01} />
                        </linearGradient>
                      </defs>
                      <CartesianGrid vertical={false} strokeDasharray="3 3" className="stroke-border/40" />
                      <XAxis
                        dataKey="timestamp"
                        tickFormatter={xFmt}
                        minTickGap={40}
                        tickLine={false}
                        axisLine={false}
                        className="text-meta"
                      />
                      <YAxis
                        width={memUnit === '%' ? 38 : 42}
                        domain={
                          memUnit === '%'
                            ? [0, 100]
                            : [0, stats.memTotalCur ? Number((stats.memTotalCur / BYTES_TO_GIB).toFixed(2)) : 'auto']
                        }
                        tickFormatter={(v) => (memUnit === '%' ? `${v}%` : `${Number(v).toFixed(1)}`)}
                        tickLine={false}
                        axisLine={false}
                        className="font-mono text-meta"
                      />
                      {memUnit === '%' && (
                        <ReferenceLine y={80} stroke="hsl(var(--warning))" strokeOpacity={0.35} strokeDasharray="3 3" />
                      )}
                      <ChartTooltip
                        content={(props) => (
                          <RichTooltip
                            {...props}
                            rows={(pt) => [
                              { label: 'Utilization', value: fmtPct(pt.memPct), color: COLOR.memory },
                              { label: 'Used / Limit', value: `${fmtGiB(pt.memUsed)} / ${fmtGiB(pt.memTotal)}` },
                            ]}
                          />
                        )}
                      />
                      {memUnit === 'GiB' && (
                        <Area
                          type="linear"
                          dataKey="memTotalGiB"
                          stroke={COLOR.limit}
                          strokeWidth={1.25}
                          strokeDasharray="4 3"
                          fill="none"
                          dot={false}
                          connectNulls={false}
                          isAnimationActive={false}
                        />
                      )}
                      <Area
                        type="linear"
                        dataKey={memUnit === '%' ? 'memPct' : 'memUsedGiB'}
                        stroke={COLOR.memory}
                        strokeWidth={1.75}
                        fill="url(#bm-mem)"
                        dot={false}
                        activeDot={{ r: 3 }}
                        connectNulls={false}
                        isAnimationActive={false}
                      />
                    </AreaChart>
                  </ChartContainer>
                </div>
              </section>
            )}

            {/* 3. Network */}
            {showPanel('network', hasNetwork) && (
              <section className={compact ? 'min-w-0 bg-background' : 'min-w-0 border border-border/50 bg-background'}>
                <div
                  className={
                    compact
                      ? 'flex items-center gap-3 px-3.5 pt-2 font-mono text-meta tabular-nums text-muted-foreground'
                      : 'flex flex-wrap items-center gap-2 border-b border-border/50 px-3.5 py-2'
                  }
                >
                  {compact ? (
                    <>
                      <span className="inline-flex items-center gap-1.5">
                        <span className="inline-block size-1.5" style={{ backgroundColor: COLOR.rx }} />↓{' '}
                        {fmtRate(stats.rxCur)}
                      </span>
                      <span className="inline-flex items-center gap-1.5">
                        <span className="inline-block size-1.5" style={{ backgroundColor: COLOR.tx }} />↑{' '}
                        {fmtRate(stats.txCur)}
                      </span>
                    </>
                  ) : (
                    <>
                      <span className="inline-flex items-center gap-1.5 text-body font-medium text-foreground">
                        <span className="inline-block size-2" style={{ backgroundColor: COLOR.rx }} />
                        Network
                      </span>
                      <div className="ml-auto flex items-center gap-3 font-mono text-meta tabular-nums">
                        <span className="inline-flex items-center gap-1.5 text-foreground">
                          <span className="inline-block size-1.5" style={{ backgroundColor: COLOR.rx }} />↓{' '}
                          {fmtRate(stats.rxCur)}
                        </span>
                        <span className="inline-flex items-center gap-1.5 text-muted-foreground">
                          <span className="inline-block size-1.5" style={{ backgroundColor: COLOR.tx }} />↑{' '}
                          {fmtRate(stats.txCur)}
                        </span>
                      </div>
                    </>
                  )}
                </div>
                <div className="px-2.5 py-2.5">
                  <ChartContainer config={EMPTY_CONFIG} className="aspect-auto h-[164px] w-full">
                    <AreaChart data={points} syncId={SYNC_ID} margin={{ top: 6, right: 8, left: 0, bottom: 0 }}>
                      <defs>
                        <linearGradient id="bm-rx" x1="0" y1="0" x2="0" y2="1">
                          <stop offset="0%" stopColor={COLOR.rx} stopOpacity={0.22} />
                          <stop offset="100%" stopColor={COLOR.rx} stopOpacity={0.01} />
                        </linearGradient>
                      </defs>
                      <CartesianGrid vertical={false} strokeDasharray="3 3" className="stroke-border/40" />
                      <XAxis
                        dataKey="timestamp"
                        tickFormatter={xFmt}
                        minTickGap={40}
                        tickLine={false}
                        axisLine={false}
                        className="text-meta"
                      />
                      <YAxis
                        width={54}
                        tickFormatter={(v) => fmtRateAxis(Number(v))}
                        tickLine={false}
                        axisLine={false}
                        className="font-mono text-meta"
                      />
                      <ChartTooltip
                        content={(props) => (
                          <RichTooltip
                            {...props}
                            rows={(pt) => [
                              { label: 'Download (RX)', value: fmtRate(pt.rx), color: COLOR.rx },
                              { label: 'Upload (TX)', value: fmtRate(pt.tx), color: COLOR.tx },
                            ]}
                          />
                        )}
                      />
                      <Area
                        type="linear"
                        dataKey="rx"
                        stroke={COLOR.rx}
                        strokeWidth={1.75}
                        fill="url(#bm-rx)"
                        dot={false}
                        activeDot={{ r: 3 }}
                        connectNulls={false}
                        isAnimationActive={false}
                      />
                      <Area
                        type="linear"
                        dataKey="tx"
                        stroke={COLOR.tx}
                        strokeWidth={1.5}
                        fill="none"
                        dot={false}
                        activeDot={{ r: 3 }}
                        connectNulls={false}
                        isAnimationActive={false}
                      />
                    </AreaChart>
                  </ChartContainer>
                </div>
              </section>
            )}

            {/* 4. Filesystem */}
            {showPanel('disk', hasDisk) && (
              <section className={compact ? 'min-w-0 bg-background' : 'min-w-0 border border-border/50 bg-background'}>
                <div className="flex flex-wrap items-center gap-2 px-3.5 py-2">
                  {compact ? (
                    <>
                      <span className="font-mono text-meta text-muted-foreground">
                        {fmtGiB(stats.diskUsedCur)} / {fmtGiB(stats.diskTotalCur)}
                      </span>
                      <div className="ml-auto">
                        <UnitToggle value={diskUnit} onChange={setDiskUnit} />
                      </div>
                    </>
                  ) : (
                    <>
                      <span className="inline-flex items-center gap-1.5 text-body font-medium text-foreground">
                        <span className="inline-block size-2" style={{ backgroundColor: COLOR.disk }} />
                        Filesystem
                      </span>
                      <UnitToggle value={diskUnit} onChange={setDiskUnit} />
                      <div className="ml-auto flex items-baseline gap-2.5 font-mono tabular-nums">
                        <span className="text-em font-medium text-foreground">{fmtPct(stats.diskPctCur)}</span>
                        <span className="text-meta text-muted-foreground">
                          {fmtGiB(stats.diskUsedCur)} / {fmtGiB(stats.diskTotalCur)}
                        </span>
                      </div>
                    </>
                  )}
                </div>
                {!compact && <HeaderMeterDivider pct={stats.diskPctCur} color={COLOR.disk} />}
                <div className="px-2.5 py-2.5">
                  <ChartContainer config={EMPTY_CONFIG} className="aspect-auto h-[164px] w-full">
                    <AreaChart data={points} syncId={SYNC_ID} margin={{ top: 6, right: 8, left: 0, bottom: 0 }}>
                      <defs>
                        <linearGradient id="bm-disk" x1="0" y1="0" x2="0" y2="1">
                          <stop offset="0%" stopColor={COLOR.disk} stopOpacity={0.22} />
                          <stop offset="100%" stopColor={COLOR.disk} stopOpacity={0.01} />
                        </linearGradient>
                      </defs>
                      <CartesianGrid vertical={false} strokeDasharray="3 3" className="stroke-border/40" />
                      <XAxis
                        dataKey="timestamp"
                        tickFormatter={xFmt}
                        minTickGap={40}
                        tickLine={false}
                        axisLine={false}
                        className="text-meta"
                      />
                      <YAxis
                        width={diskUnit === '%' ? 38 : 42}
                        domain={
                          diskUnit === '%'
                            ? [0, 100]
                            : [0, stats.diskTotalCur ? Number((stats.diskTotalCur / BYTES_TO_GIB).toFixed(2)) : 'auto']
                        }
                        tickFormatter={(v) => (diskUnit === '%' ? `${v}%` : `${Number(v).toFixed(1)}`)}
                        tickLine={false}
                        axisLine={false}
                        className="font-mono text-meta"
                      />
                      {diskUnit === '%' && (
                        <ReferenceLine y={85} stroke="hsl(var(--warning))" strokeOpacity={0.35} strokeDasharray="3 3" />
                      )}
                      <ChartTooltip
                        content={(props) => (
                          <RichTooltip
                            {...props}
                            rows={(pt) => [
                              { label: 'Disk Used', value: fmtPct(pt.diskPct), color: COLOR.disk },
                              { label: 'Used / Total', value: `${fmtGiB(pt.diskUsed)} / ${fmtGiB(pt.diskTotal)}` },
                            ]}
                          />
                        )}
                      />
                      {diskUnit === 'GiB' && (
                        <Area
                          type="linear"
                          dataKey="diskTotalGiB"
                          stroke={COLOR.limit}
                          strokeWidth={1.25}
                          strokeDasharray="4 3"
                          fill="none"
                          dot={false}
                          connectNulls={false}
                          isAnimationActive={false}
                        />
                      )}
                      <Area
                        type="linear"
                        dataKey={diskUnit === '%' ? 'diskPct' : 'diskUsedGiB'}
                        stroke={COLOR.disk}
                        strokeWidth={1.75}
                        fill="url(#bm-disk)"
                        dot={false}
                        activeDot={{ r: 3 }}
                        connectNulls={false}
                        isAnimationActive={false}
                      />
                    </AreaChart>
                  </ChartContainer>
                </div>
              </section>
            )}
          </div>
        </div>
      )}
    </div>
  )
}
