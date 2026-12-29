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
import { UsageFundingBucket } from '@/billing-api'
import { formatMoney } from '@/lib/utils'
import { subDays, subHours } from 'date-fns'
import { useMemo, useState } from 'react'
import { Area, AreaChart, CartesianGrid, XAxis, YAxis } from 'recharts'

/**
 * Cost over time, split by who funded it: the plan's quota first, the wallet
 * after — the billing service's own settlement record, so a bucket here is
 * money that actually moved (or an honest zero), never an estimate. Chart is
 * the last 30 days by day; list is the last 24 hours by hour, fetched only
 * when opened.
 */

const chartConfig = {
  quota: { label: 'Quota-covered', color: 'hsl(var(--brand))' },
  // Drawing on the wallet is ordinary paid usage, not a caution: the warning
  // hue is what a volume being reclaimed or a plan alert uses.
  wallet: { label: 'From wallet', color: 'hsl(var(--chart-4))' },
} satisfies ChartConfig

type Point = { time: string; quota: number; wallet: number; total: number }

function toPoints(buckets: UsageFundingBucket[] | undefined): Point[] {
  return (buckets ?? []).map((bucket) => {
    const quota = bucket.quotaCoveredCents / 100
    const wallet = bucket.fromWalletCents / 100
    return { time: bucket.from.toISOString(), quota, wallet, total: quota + wallet }
  })
}

const shortDay = (value: string) => {
  const date = new Date(value)
  return Number.isNaN(date.getTime()) ? value : date.toLocaleDateString('en-US', { month: 'short', day: 'numeric' })
}

const shortHour = (value: string) => {
  const date = new Date(value)
  return Number.isNaN(date.getTime())
    ? value
    : date.toLocaleTimeString('en-US', { hour: '2-digit', minute: '2-digit', hour12: false })
}

const hourlyAmount = (amount: number) => formatMoney(amount, { minimumFractionDigits: 3, maximumFractionDigits: 3 })

/** Displays daily or hourly usage costs, with totals calculated for the active time window. */
export function CostOverTime() {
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

  const points = useMemo(() => toPoints(daily.data), [daily.data])
  const hours = useMemo(() => toPoints(hourly.data), [hourly.data])
  const active = view === 'chart' ? daily : hourly
  // The header total describes what is on screen: 30 days in chart view, the
  // last 24 hours in list view.
  const activePoints = view === 'chart' ? points : hours
  const total = activePoints.reduce((sum, point) => sum + point.total, 0)
  const period = view === 'chart' ? 'Last 30 days' : 'Last 24 hours'

  return (
    <section>
      <SectionTitle
        title="Settled cost"
        count={total > 0 && !active.isError ? `${formatMoney(total)} · ${period}` : period}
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
        ) : !activePoints.length || (view === 'chart' && total === 0) ? (
          <ResourceEmptyState
            title="No cost yet"
            icon={<BarChart3 className="size-6" />}
            description="No settled usage in this period."
          />
        ) : view === 'chart' ? (
          <div className="px-[22px] py-5">
            <div className="mb-3 flex flex-wrap items-center gap-x-6 gap-y-2">
              {(['quota', 'wallet'] as const).map((key) => (
                <span key={key} className="inline-flex items-center gap-1.5 font-sans text-meta">
                  <span className="size-2.5 shrink-0 rounded-sm" style={{ background: chartConfig[key].color }} />
                  <span className="text-muted-foreground">{chartConfig[key].label}</span>
                  <span className="font-mono tabular-nums">
                    {formatMoney(points.reduce((sum, p) => sum + p[key], 0))}
                  </span>
                </span>
              ))}
            </div>
            <ChartContainer
              config={chartConfig}
              className="aspect-auto h-[180px] w-full rounded-inset focus-within:ring-2 focus-within:ring-ring"
            >
              <AreaChart data={points} accessibilityLayer title="Daily settled cost by funding source">
                <defs>
                  {Object.keys(chartConfig).map((key) => (
                    <linearGradient key={key} id={`cost-${key}`} x1="0" y1="0" x2="0" y2="1">
                      <stop offset="5%" stopColor={`var(--color-${key})`} stopOpacity={0.7} />
                      <stop offset="95%" stopColor={`var(--color-${key})`} stopOpacity={0.05} />
                    </linearGradient>
                  ))}
                </defs>
                <CartesianGrid vertical={false} />
                <XAxis
                  dataKey="time"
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
                  tickFormatter={(value) => formatMoney(value)}
                  tick={{ fontSize: 10 }}
                />
                <ChartTooltip
                  cursor={false}
                  payloadUniqBy={true}
                  content={
                    <ChartTooltipContent
                      indicator="dot"
                      valueFormatter={(amount) => formatMoney(Number(amount))}
                      labelFormatter={(label, payload) =>
                        `${shortDay(String(label))}: ${formatMoney(
                          payload.reduce((acc, curr) => acc + (curr.value as number), 0),
                        )}`
                      }
                    />
                  }
                />
                <Area
                  dataKey="quota"
                  type="monotoneX"
                  isAnimationActive={false}
                  stackId="a"
                  stroke="var(--color-quota)"
                  fill="url(#cost-quota)"
                />
                <Area
                  dataKey="wallet"
                  type="monotoneX"
                  isAnimationActive={false}
                  stackId="a"
                  activeDot={false}
                  stroke="var(--color-wallet)"
                  fill="url(#cost-wallet)"
                />
                {/* Preserve the stacked total while drawing the wallet's active
                    dot at its raw value instead of the cumulative stack value. */}
                <Area
                  dataKey="wallet"
                  type="monotoneX"
                  isAnimationActive={false}
                  stroke="transparent"
                  fill="transparent"
                  tooltipType="none"
                  activeDot={{ fill: 'var(--color-wallet)' }}
                />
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
            <table className="w-full whitespace-nowrap text-right text-meta">
              <caption className="sr-only">Hourly settled cost for the last 24 hours</caption>
              <thead className="sticky top-0 bg-card text-muted-foreground">
                <tr className="[&>th]:px-4 [&>th]:py-3 [&>th]:font-medium">
                  <th scope="col" className="text-left">
                    Hour
                  </th>
                  <th scope="col">Quota</th>
                  <th scope="col">Wallet</th>
                  <th scope="col">Total</th>
                </tr>
              </thead>
              <tbody className="font-mono tabular-nums">
                {hours.map((p) => (
                  <tr key={p.time} className="border-t border-border hover:bg-muted/30 [&>*]:px-4 [&>*]:py-2.5">
                    <th scope="row" className="text-left font-normal">
                      {shortHour(p.time)}
                    </th>
                    <td>{p.quota > 0 ? hourlyAmount(p.quota) : '—'}</td>
                    <td>{p.wallet > 0 ? hourlyAmount(p.wallet) : '—'}</td>
                    <td className="font-semibold">{hourlyAmount(p.total)}</td>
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
