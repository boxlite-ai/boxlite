/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { TabIcon } from '@/components/ui/TabIcon'
import { SEGMENTED_LIST, SEGMENTED_TRIGGER } from '@/components/ui/tabs'
import { ResourceEmptyState, ResourceErrorState, ResourceLoadingState } from '@/components/ResourceLayout'
import { Panel, SectionTitle } from '@/components/ascii'
import { ChartConfig, ChartContainer, ChartTooltip, ChartTooltipContent } from '@/components/ui/chart'
import { BarChart3 } from '@/components/ui/icon'
import { useOwnerUsageSeriesQuery } from '@/hooks/queries/billingQueries'
import type { UsageFundingBucket } from '@/billing-api'
import { formatAmount, formatMoney } from '@/lib/utils'
import { subDays, subHours } from 'date-fns'
import { useId, useState } from 'react'
import { Area, AreaChart, CartesianGrid, XAxis, YAxis } from 'recharts'

function creditSeries(label: string, color: string) {
  function Swatch() {
    return (
      <span className="size-2.5 shrink-0 rounded-sm ring-1 ring-muted-foreground/50" style={{ background: color }} />
    )
  }

  return { label, color, icon: Swatch }
}

const chartConfig = {
  creditFromSubscription: creditSeries('Plan', '#98e2fc'),
  creditFromGrant: creditSeries('Grant', '#8c919b'),
  creditFromPurchase: creditSeries('Purchase', '#081725'),
} satisfies ChartConfig

const sources = Object.keys(chartConfig) as (keyof typeof chartConfig)[]

function totalCredit(bucket: UsageFundingBucket) {
  return sources.reduce((sum, source) => sum + bucket[source], 0)
}

const shortDay = (value: string) => {
  const date = new Date(value)
  return Number.isNaN(date.getTime()) ? value : date.toLocaleDateString('en-US', { month: 'short', day: 'numeric' })
}

const shortHour = (date: Date) =>
  date.toLocaleTimeString('en-US', { hour: '2-digit', minute: '2-digit', hour12: false })

const hourlyAmount = (cents: number) => formatMoney(cents / 100, { minimumFractionDigits: 3, maximumFractionDigits: 3 })

/** Displays daily or hourly usage costs, with totals calculated for the active time window. */
export function CostOverTime() {
  const gradientId = useId()
  const [view, setView] = useState<'chart' | 'list'>('chart')
  // Pinned once per mount: a window recomputed every render would churn the
  // query key. The windows are the PRD's own — daily for the chart, the last
  // 24 hours for the list.
  const [windows] = useState(() => {
    const now = new Date()
    return { chartFrom: subDays(now, 30), listFrom: subHours(now, 24), to: now }
  })

  const daily = useOwnerUsageSeriesQuery('day', windows.chartFrom, windows.to)
  const hourly = useOwnerUsageSeriesQuery('hour', windows.listFrom, windows.to, view === 'list')

  const active = view === 'chart' ? daily : hourly
  const buckets = active.data ?? []
  const total = buckets.reduce((sum, bucket) => sum + totalCredit(bucket), 0)
  const period = view === 'chart' ? 'Last 30 days' : 'Last 24 hours'

  return (
    <section>
      <SectionTitle
        title="Settled cost"
        count={buckets.length > 0 && !active.isError ? `${formatAmount(total)} · ${period}` : period}
        right={
          <div role="group" aria-label="Cost view" className={SEGMENTED_LIST}>
            {(['chart', 'list'] as const).map((mode) => (
              <button
                key={mode}
                onClick={() => setView(mode)}
                type="button"
                aria-pressed={view === mode}
                data-state={view === mode ? 'active' : 'inactive'}
                className={SEGMENTED_TRIGGER}
              >
                <TabIcon name={mode === 'chart' ? 'chart' : 'list'} />
                {mode === 'chart' ? 'Chart' : 'List'}
              </button>
            ))}
          </div>
        }
      />
      <Panel>
        {active.isError ? (
          <ResourceErrorState title="Cost unavailable" retrying={active.isFetching} onRetry={() => active.refetch()} />
        ) : active.isLoading ? (
          <div className="flex h-[180px] items-center justify-center">
            <ResourceLoadingState title="Loading cost history…" />
          </div>
        ) : !buckets.length ? (
          <ResourceEmptyState
            title="No cost yet"
            icon={<BarChart3 className="size-6" />}
            description="No settled usage in this period."
          />
        ) : view === 'chart' && total === 0 ? (
          <ResourceEmptyState title="No credit used" icon={<BarChart3 className="size-6" />} />
        ) : view === 'chart' ? (
          <div className="px-[22px] py-5">
            <div className="mb-3 flex flex-wrap justify-between gap-x-3 gap-y-2 sm:justify-start sm:gap-x-6">
              {sources.map((key) => {
                const { icon: Swatch, label } = chartConfig[key]
                return (
                  <span
                    key={key}
                    className="grid grid-cols-[auto_1fr] items-center gap-x-1.5 gap-y-1 font-sans text-meta sm:flex"
                  >
                    <Swatch />
                    <span className="text-muted-foreground">{label}</span>
                    <span className="col-start-2 font-mono tabular-nums">
                      {formatAmount(buckets.reduce((sum, bucket) => sum + bucket[key], 0))}
                    </span>
                  </span>
                )
              })}
            </div>
            <ChartContainer
              config={chartConfig}
              className="aspect-auto h-[180px] w-full rounded-inset focus-within:ring-2 focus-within:ring-ring"
            >
              <AreaChart data={buckets} accessibilityLayer title="Daily settled cost by credit source">
                <defs>
                  {sources.map((key) => (
                    <linearGradient key={key} id={`${gradientId}-${key}`} x1="0" y1="0" x2="0" y2="1">
                      <stop offset="5%" stopColor={chartConfig[key].color} stopOpacity={0.7} />
                      <stop offset="95%" stopColor={chartConfig[key].color} stopOpacity={0.05} />
                    </linearGradient>
                  ))}
                </defs>
                <CartesianGrid vertical={false} strokeDasharray="3 3" />
                <XAxis
                  dataKey={(bucket: UsageFundingBucket) => bucket.from.toISOString()}
                  tickLine={false}
                  axisLine={false}
                  tickMargin={8}
                  minTickGap={32}
                  tickFormatter={shortDay}
                  tick={{ fontSize: 10 }}
                />
                <YAxis
                  tickLine={false}
                  axisLine={false}
                  tickMargin={4}
                  tickCount={4}
                  width={52}
                  allowDecimals={false}
                  tickFormatter={formatAmount}
                  tick={{ fontSize: 10 }}
                />
                <ChartTooltip
                  cursor={{ stroke: 'hsl(var(--border))', strokeDasharray: '3 3' }}
                  content={
                    <ChartTooltipContent
                      indicator="dot"
                      valueFormatter={(cents) => formatAmount(Number(cents))}
                      labelFormatter={(label, payload) =>
                        `${shortDay(String(label))}: ${formatAmount(totalCredit(payload[0].payload))}`
                      }
                    />
                  }
                />
                {sources.map((key) => (
                  <Area
                    key={key}
                    dataKey={key}
                    type="monotoneX"
                    stroke={chartConfig[key].color}
                    fill={`url(#${gradientId}-${key})`}
                    className={
                      key === 'creditFromPurchase'
                        ? 'dark:[&_.recharts-area-curve]:drop-shadow-[0_-1px_0_hsl(var(--muted-foreground)/0.8)]'
                        : undefined
                    }
                    strokeWidth={2}
                    dot={buckets.length === 1}
                    activeDot={{ stroke: 'hsl(var(--muted-foreground))', strokeWidth: 1 }}
                    isAnimationActive={false}
                  />
                ))}
              </AreaChart>
            </ChartContainer>
          </div>
        ) : (
          <div
            className="max-h-60 overflow-auto rounded-surface focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
            role="region"
            aria-label="Hourly costs"
            tabIndex={0}
          >
            <table className="w-full whitespace-nowrap text-right text-meta [&_tr>*]:px-1.5 sm:[&_tr>*]:px-4">
              <caption className="sr-only">Hourly settled cost for the last 24 hours</caption>
              <thead className="sticky top-0 bg-card text-muted-foreground">
                <tr className="[&>th]:py-3 [&>th]:font-medium">
                  <th scope="col" className="text-left">
                    Hour
                  </th>
                  {sources.map((key) => (
                    <th key={key} scope="col">
                      {chartConfig[key].label}
                    </th>
                  ))}
                  <th scope="col">Total</th>
                </tr>
              </thead>
              <tbody className="font-mono tabular-nums">
                {buckets.map((bucket) => (
                  <tr key={bucket.from.getTime()} className="border-t border-border hover:bg-muted/30 [&>*]:py-2.5">
                    <th scope="row" className="text-left font-normal">
                      {shortHour(bucket.from)}
                    </th>
                    {sources.map((key) => (
                      <td key={key}>{hourlyAmount(bucket[key])}</td>
                    ))}
                    <td className="font-semibold">{hourlyAmount(totalCredit(bucket))}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </Panel>
    </section>
  )
}
