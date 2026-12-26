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
import { RefreshCw, BarChart3, Cpu, Globe, HardDrive, MemoryStick, type LucideIcon } from '@/components/ui/icon'
import { ToggleGroup, ToggleGroupItem } from '@/components/ui/toggle-group'
import { format, subMinutes, subHours, subDays } from 'date-fns'
import { cn } from '@/lib/utils'
import type { MetricSeries } from '@/types/telemetry'

const BYTES_TO_GIB = 1024 * 1024 * 1024
const SYNC_ID = 'box-metrics-sync'
const EMPTY_CONFIG: ChartConfig = {}

const BLUE = 'color-mix(in srgb, hsl(var(--chart-1)), hsl(var(--foreground)) 26%)'
const COLOR = {
  cpu: BLUE,
  cpuPeak: 'hsl(var(--primary))',
  memory: 'hsl(var(--success))',
  disk: 'hsl(var(--warning-foreground))',
  rx: BLUE,
  tx: 'hsl(var(--warning-foreground))',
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
  memPeak: number | null
  memPeakGiB: number | null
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

function readingColor(pct: number | null) {
  if (pct != null && pct >= 90) return 'text-destructive-foreground'
  if (pct != null && pct >= 80) return 'text-warning-foreground'
  return 'text-foreground'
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
      const memPeak = read('memory.peak', timestamp)
      const diskUsed = read('filesystem.usage', timestamp)
      const diskTotal = read('filesystem.total', timestamp)
      return {
        timestamp,
        cpu: read('cpu.utilization', timestamp),
        cpuPeak: read('cpu.peak', timestamp),
        memPct: read('memory.utilization', timestamp),
        memUsed,
        memTotal,
        memPeak,
        memPeakGiB: toGiB(memPeak),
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
    memPeak: peak('memPeak'),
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
    <div className="max-w-[13rem] whitespace-normal rounded-control border border-border bg-popover px-2.5 py-2 text-meta">
      <div className="mb-1.5 font-mono text-muted-foreground">{fmtTooltipTime(label)}</div>
      <div className="flex flex-col gap-1">
        {rows(pt).map((r) => (
          <div key={r.label} className="flex items-center justify-between gap-2">
            <span className="inline-flex items-center gap-1.5 text-muted-foreground">
              {r.color && <span className="inline-block size-2 rounded-full" style={{ backgroundColor: r.color }} />}
              {r.label}
            </span>
            <span className="text-right font-mono font-medium tabular-nums text-foreground">{r.value}</span>
          </div>
        ))}
      </div>
    </div>
  )
}

const PANEL = 'min-w-0 rounded-surface border border-border bg-card'
const GRID = 'grid grid-cols-1 md:grid-cols-2 gap-4'
const CHOICES = 'rounded-control border border-border bg-background p-0.5'
const CHOICE =
  'h-7 min-w-8 rounded-inset px-2 font-semibold text-muted-foreground data-[state=on]:bg-selection data-[state=on]:text-primary focus-visible:outline focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring [@media(pointer:coarse)]:size-11'

function UnitToggle({
  label,
  value,
  onChange,
}: {
  label: string
  value: UnitMode
  onChange: (mode: UnitMode) => void
}) {
  return (
    <ToggleGroup
      type="single"
      aria-label={`${label} unit`}
      value={value}
      spacing={0.5}
      size="sm"
      className={CHOICES}
      onValueChange={(v) => {
        if (v === '%' || v === 'GiB') onChange(v)
      }}
    >
      <ToggleGroupItem value="%" className={CHOICE}>
        %
      </ToggleGroupItem>
      <ToggleGroupItem value="GiB" className={CHOICE}>
        GiB
      </ToggleGroupItem>
    </ToggleGroup>
  )
}

function MetricsSkeleton({ compact }: { compact: boolean }) {
  return (
    <div className={compact ? PANEL : GRID} role="status" aria-label="Loading metrics">
      {Array.from({ length: compact ? 1 : 4 }, (_, i) => (
        <div key={i} className={cn('space-y-3 p-4', !compact && PANEL)}>
          <Skeleton className="h-5 w-24 rounded-inset" />
          <Skeleton className="h-6 w-40 rounded-inset" />
          <Skeleton className="h-44 rounded-control" />
        </div>
      ))}
    </div>
  )
}

type SeriesKey = Exclude<keyof UnifiedPoint, 'timestamp'>
interface MetricPanel {
  key: MetricKey
  title: string
  icon: LucideIcon
  color: string
  percent?: number | null
  summary: React.ReactNode
  controls?: React.ReactNode
  series: SeriesKey
  overlay?: { series: SeriesKey; color: string }
  axis: UnitMode | 'rate'
  capacity?: number | null
  threshold?: number
  rows: React.ComponentProps<typeof RichTooltip>['rows']
}

function peakPanel(key: 'cpu' | 'memory', peak: number): MetricPanel {
  const cpu = key === 'cpu'
  const title = cpu ? 'CPU peak' : 'Memory peak'
  const color = COLOR[key]
  return {
    key,
    title,
    icon: cpu ? Cpu : MemoryStick,
    color,
    summary: (
      <span className="font-mono text-section font-medium text-foreground">{cpu ? fmtPct(peak) : fmtGiB(peak)}</span>
    ),
    series: cpu ? 'cpuPeak' : 'memPeakGiB',
    axis: cpu ? '%' : 'GiB',
    threshold: cpu ? 80 : undefined,
    rows: (pt) => [{ label: title, value: cpu ? fmtPct(pt.cpuPeak) : fmtGiB(pt.memPeak), color }],
  }
}

function capacityPanel(
  key: 'memory' | 'disk',
  stats: ReturnType<typeof summarize>,
  unit: UnitMode,
  setUnit: (value: UnitMode) => void,
): MetricPanel {
  const memory = key === 'memory'
  const title = memory ? 'Memory' : 'Disk'
  const used = memory ? stats.memUsedCur : stats.diskUsedCur
  const total = memory ? stats.memTotalCur : stats.diskTotalCur
  return {
    key,
    title,
    icon: memory ? MemoryStick : HardDrive,
    color: COLOR[key],
    percent: memory ? stats.memPctCur : stats.diskPctCur,
    summary: `${fmtGiB(used)} / ${fmtGiB(total)}`,
    controls: <UnitToggle label={title} value={unit} onChange={setUnit} />,
    series: memory ? (unit === '%' ? 'memPct' : 'memUsedGiB') : unit === '%' ? 'diskPct' : 'diskUsedGiB',
    overlay: unit === 'GiB' ? { series: memory ? 'memTotalGiB' : 'diskTotalGiB', color: COLOR.limit } : undefined,
    axis: unit,
    capacity: total,
    threshold: memory ? 80 : 85,
    rows: (pt) => [
      {
        label: memory ? 'Utilization' : 'Disk used',
        value: fmtPct(memory ? pt.memPct : pt.diskPct),
        color: COLOR[key],
      },
      { label: 'Used', value: fmtGiB(memory ? pt.memUsed : pt.diskUsed) },
      { label: memory ? 'Limit' : 'Total', value: fmtGiB(memory ? pt.memTotal : pt.diskTotal) },
    ],
  }
}

function NetworkRates({ stats }: { stats: ReturnType<typeof summarize> }) {
  return (
    <span className="flex flex-wrap gap-x-4 gap-y-1">
      {(['rx', 'tx'] as const).map((direction) => (
        <span key={direction} className="inline-flex items-center gap-1.5">
          <span
            aria-hidden
            className={cn('w-4 border-t-2', direction === 'tx' && 'border-dashed')}
            style={{ borderColor: COLOR[direction] }}
          />
          {direction === 'rx' ? 'Down' : 'Up'}
          <span className="font-mono text-body font-medium text-foreground">
            {fmtRate(direction === 'rx' ? stats.rxCur : stats.txCur)}
          </span>
        </span>
      ))}
    </span>
  )
}

/** Every panel uses the same points, including nulls. Recharts synchronizes hover by array index. */
function HistoryChart({
  metric,
  points,
  formatTime,
  compact,
}: {
  metric: MetricPanel
  points: UnifiedPoint[]
  formatTime: (time: string) => string
  compact: boolean
}) {
  const gradient = React.useId()
  const { color, overlay, axis, capacity, series } = metric
  const max = axis === '%' ? 100 : capacity ? Number((capacity / BYTES_TO_GIB).toFixed(2)) : 'auto'
  const peakOnly = series === 'cpuPeak' || series === 'memPeakGiB'

  function isolatedPeak({ index, cx, cy }: { index: number; cx: number; cy: number | null }) {
    if (cy == null || points[index - 1]?.[series] != null || points[index + 1]?.[series] != null) {
      return <React.Fragment key={index} />
    }
    return <circle key={index} cx={cx} cy={cy} r={3} fill={color} />
  }

  return (
    <ChartContainer
      config={EMPTY_CONFIG}
      className={cn('aspect-auto w-full', compact ? 'h-40' : 'h-44 md:h-[clamp(9rem,50svh_-_14.5rem,14rem)]')}
    >
      <AreaChart data={points} syncId={SYNC_ID} margin={{ top: 8, right: 12, left: 0, bottom: 0 }}>
        <defs>
          <linearGradient id={gradient} x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stopColor={color} stopOpacity={0.18} />
            <stop offset="100%" stopColor={color} stopOpacity={0.01} />
          </linearGradient>
        </defs>
        <CartesianGrid vertical={false} strokeDasharray="3 3" className="stroke-border" />
        <XAxis
          dataKey="timestamp"
          tickFormatter={formatTime}
          minTickGap={24}
          tickLine={false}
          axisLine={false}
          tickMargin={8}
          className="text-meta"
        />
        <YAxis
          width={56}
          domain={[0, max]}
          tickFormatter={(v: number) => (axis === 'rate' ? fmtRateAxis(v) : axis === '%' ? `${v}%` : v.toFixed(1))}
          tickLine={false}
          axisLine={false}
          className="font-mono text-meta"
        />
        {axis === '%' && (
          <ReferenceLine y={metric.threshold} stroke="hsl(var(--warning))" strokeOpacity={0.45} strokeDasharray="3 3" />
        )}
        <ChartTooltip isAnimationActive={false} content={(props) => <RichTooltip {...props} rows={metric.rows} />} />
        <Area
          type="linear"
          dataKey={series}
          stroke={color}
          strokeWidth={2}
          fill={`url(#${gradient})`}
          dot={peakOnly ? isolatedPeak : false}
          activeDot={{ r: 3 }}
          connectNulls={false}
          isAnimationActive={false}
        />
        {overlay && (
          <Area
            type="linear"
            dataKey={overlay.series}
            stroke={overlay.color}
            strokeWidth={1.75}
            strokeDasharray="5 3"
            fill="none"
            dot={false}
            connectNulls={false}
            isAnimationActive={false}
          />
        )}
      </AreaChart>
    </ChartContainer>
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

  const hasMemory = points.some((p) => p.memPct != null || p.memUsed != null)
  const hasNetwork = points.some((p) => p.rx != null || p.tx != null)
  const hasDisk = points.some((p) => p.diskPct != null || p.diskUsed != null)

  const panels: MetricPanel[] = []
  if (stats.cpuCur != null)
    panels.push({
      key: 'cpu',
      title: 'CPU',
      icon: Cpu,
      color: COLOR.cpu,
      percent: stats.cpuCur,
      summary: `Avg ${fmtPct(stats.cpuAvg)} · Peak ${fmtPct(stats.cpuPeak)}`,
      series: 'cpu',
      axis: '%',
      threshold: 80,
      overlay: showPeak ? { series: 'cpuPeak', color: COLOR.cpuPeak } : undefined,
      rows: (pt) => [
        { label: showPeak ? 'CPU Avg' : 'CPU', value: fmtPct(pt.cpu), color: COLOR.cpu },
        ...(showPeak && pt.cpuPeak != null
          ? [{ label: 'CPU Peak', value: fmtPct(pt.cpuPeak), color: COLOR.cpuPeak }]
          : []),
      ],
    })
  else if (stats.cpuPeak != null) panels.push(peakPanel('cpu', stats.cpuPeak))
  if (hasMemory) panels.push(capacityPanel('memory', stats, memUnit, setMemUnit))
  else if (stats.memPeak != null) panels.push(peakPanel('memory', stats.memPeak))
  if (hasNetwork)
    panels.push({
      key: 'network',
      title: 'Network',
      icon: Globe,
      color: COLOR.rx,
      summary: <NetworkRates stats={stats} />,
      series: 'rx',
      axis: 'rate',
      overlay: { series: 'tx', color: COLOR.tx },
      rows: (pt) => [
        { label: 'Download (RX)', value: fmtRate(pt.rx), color: COLOR.rx },
        { label: 'Upload (TX)', value: fmtRate(pt.tx), color: COLOR.tx },
      ],
    })
  if (hasDisk) panels.push(capacityPanel('disk', stats, diskUnit, setDiskUnit))

  const active = panels.find((panel) => panel.key === selectedMetric) ?? panels[0]
  const switcher = compact && panels.length > 1
  const Heading = compact ? 'h3' : 'h2'

  return (
    <div className="min-w-0 space-y-4 pt-1">
      <div className="flex flex-wrap items-center gap-2">
        <ToggleGroup
          type="single"
          aria-label="Time range"
          value={preset}
          onValueChange={(v) => {
            if (v) {
              setPreset(v as PresetKey)
              setNow(new Date())
            }
          }}
          spacing={0.5}
          size="sm"
          className={CHOICES}
        >
          {PRESETS.map((p) => (
            <ToggleGroupItem key={p.key} value={p.key} className={cn(CHOICE, 'min-w-10')}>
              {p.label}
            </ToggleGroupItem>
          ))}
        </ToggleGroup>
        <div className="ml-auto flex items-center gap-3 max-sm:contents">
          {!compact && !isLoading && !isError && panels.length > 0 && (
            <span className="inline-flex items-center gap-1.5 text-meta text-muted-foreground max-sm:order-last max-sm:w-full">
              <span className="size-1.5 rounded-full bg-success" />
              Live · {granularityLabel}
            </span>
          )}
          <Button
            variant="outline"
            size="icon"
            onClick={() => setNow(new Date())}
            className="max-sm:ml-auto [@media(pointer:coarse)]:size-11"
            aria-label="Refresh metrics"
            title="Refresh metrics"
          >
            <RefreshCw className="size-4" />
          </Button>
        </div>
      </div>

      {isLoading ? (
        <MetricsSkeleton compact={compact} />
      ) : isError ? (
        <Empty role="alert" className="border border-solid border-border">
          <EmptyHeader>
            <EmptyTitle>Failed to load metrics</EmptyTitle>
          </EmptyHeader>
          <Button variant="outline" size="sm" className="[@media(pointer:coarse)]:min-h-11" onClick={() => refetch()}>
            <RefreshCw className="size-4" />
            Retry
          </Button>
        </Empty>
      ) : !panels.length ? (
        <Empty role="status" className="border border-solid border-border">
          <EmptyHeader>
            <EmptyMedia variant="icon">
              <BarChart3 className="size-4" />
            </EmptyMedia>
            <EmptyTitle>No metrics available</EmptyTitle>
            <EmptyDescription>Metrics may take a moment to appear after the Box starts.</EmptyDescription>
          </EmptyHeader>
        </Empty>
      ) : (
        <div className={compact ? PANEL : GRID}>
          {switcher && (
            <div className="grid grid-cols-2 gap-1 border-b border-border p-1.5" role="group" aria-label="Metric chart">
              {panels.map(({ key, title, icon: Icon, percent }) => (
                <button
                  key={key}
                  type="button"
                  aria-pressed={active.key === key}
                  onClick={() => setSelectedMetric(key)}
                  className="flex min-h-9 flex-wrap items-center gap-x-1.5 rounded-control px-2 py-1.5 text-meta font-semibold text-muted-foreground hover:bg-control-hover aria-pressed:bg-selection aria-pressed:text-primary [&:nth-child(odd):last-child]:col-span-2"
                >
                  <Icon className="size-4 shrink-0" aria-hidden />
                  {title}
                  {percent !== undefined && (
                    <span className="ml-auto font-mono font-medium tabular-nums">{fmtPct(percent)}</span>
                  )}
                </button>
              ))}
            </div>
          )}
          {(compact && active ? [active] : panels).map((metric) => {
            const Icon = metric.icon
            return (
              <section key={metric.key} aria-label={metric.title} className={cn('min-w-0 pb-2', !compact && PANEL)}>
                <div className={cn('flex flex-wrap items-center gap-x-3 gap-y-1 px-4 pb-3 pt-3', switcher && 'px-3')}>
                  <Heading
                    className={switcher ? 'sr-only' : 'mr-auto flex min-h-9 items-center gap-2 text-em font-semibold'}
                  >
                    <Icon aria-hidden className="size-5" style={{ color: metric.color }} />
                    {metric.title}
                  </Heading>
                  {metric.controls}
                  <div
                    className={cn(
                      'flex min-h-7 flex-wrap items-baseline gap-x-3 gap-y-1 text-meta tabular-nums text-muted-foreground',
                      switcher ? 'order-first mr-auto' : 'w-full',
                    )}
                  >
                    {!switcher && metric.percent !== undefined && (
                      <span className={cn('font-mono text-section font-medium', readingColor(metric.percent))}>
                        {fmtPct(metric.percent)}
                      </span>
                    )}
                    {metric.summary}
                  </div>
                </div>
                <div className="px-2">
                  <HistoryChart metric={metric} points={points} formatTime={xFmt} compact={compact} />
                </div>
              </section>
            )
          })}
        </div>
      )}
    </div>
  )
}
