/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BRAND, Metric, Panel, SectionTitle } from '@/components/ascii'
import { ResourcePagination } from '@/components/ResourcePagination'
import { SortOrderIcon } from '@/components/SortIcon'
import { Button } from '@/components/ui/button'
import { ChartConfig, ChartContainer, ChartTooltip, ChartTooltipContent } from '@/components/ui/chart'
import { DateRangePicker, QuickRangesConfig } from '@/components/ui/date-range-picker'
import { Empty, EmptyContent, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle } from '@/components/ui/empty'
import { AlertCircle, RefreshCw } from '@/components/ui/icon'
import { Separator } from '@/components/ui/separator'
import { Spinner } from '@/components/ui/spinner'
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from '@/components/ui/table'
import { useOwnerBoxUsageQuery } from '@/hooks/queries/billingQueries'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { formatMoney } from '@/lib/utils'
import { GetOrganizationBoxUsageGranularityEnum, OrganizationUserRoleEnum } from '@boxlite-ai/api-client'
import { subDays } from 'date-fns'
import { useState } from 'react'
import { DateRange } from 'react-day-picker'
import { Bar, BarChart, CartesianGrid, XAxis, YAxis } from 'recharts'

const QUICK_RANGES: QuickRangesConfig = { hours: [24], days: [7, 30, 90] }
const DAY_MS = 24 * 60 * 60 * 1000
// The API answers day buckets for up to 92 days, counted in hours, so the cap ignores daylight saving shifts.
const MAX_RANGE_MS = 92 * DAY_MS
// Hour buckets keep short ranges readable.
const HOURLY_UP_TO_MS = 2 * DAY_MS

const RESOURCES = [
  { key: 'cpu', label: 'CPU', unit: 'vCPU·h', hours: 'cpuHours', color: 'hsl(var(--chart-1))' },
  { key: 'memory', label: 'Memory', unit: 'GiB·h', hours: 'memoryGibHours', color: 'hsl(var(--chart-2))' },
  { key: 'disk', label: 'Disk', unit: 'GiB·h', hours: 'diskGibHours', color: 'hsl(var(--chart-3))' },
] as const

const chartConfig = Object.fromEntries(
  RESOURCES.map((resource) => [resource.key, { label: resource.label, color: resource.color }]),
) satisfies ChartConfig

const SORT_COLUMNS = [
  ['cost', 'Cost'],
  ['cpuHours', 'CPU (vCPU·h)'],
  ['memoryGibHours', 'Memory (GiB·h)'],
  ['diskGibHours', 'Disk (GiB·h)'],
] as const
type SortField = (typeof SORT_COLUMNS)[number][0]

const hours = (value: number) => value.toLocaleString('en-US', { maximumFractionDigits: value < 10 ? 2 : 1 })
const dollars = (cents: number) =>
  formatMoney(cents / 100, { minimumFractionDigits: 2, maximumFractionDigits: cents < 100 ? 4 : 2 })
const share = (part: number, whole: number) => (whole ? (part / whole) * 100 : 0)

/** List-price usage per Box for a chosen range, from archived usage periods. */
export function UsageCostCard() {
  const { authenticatedUserOrganizationMember } = useSelectedOrganization()
  const [range, setRange] = useState<{ from: Date; to: Date }>(() => {
    const to = new Date()
    return { from: subDays(to, 30), to }
  })
  const [sort, setSort] = useState<{ field: SortField; descending: boolean }>({ field: 'cost', descending: true })
  const [pagination, setPagination] = useState({ pageIndex: 0, pageSize: 10 })

  const granularity =
    range.to.getTime() - range.from.getTime() <= HOURLY_UP_TO_MS
      ? GetOrganizationBoxUsageGranularityEnum.HOUR
      : GetOrganizationBoxUsageGranularityEnum.DAY
  const query = useOwnerBoxUsageQuery(granularity, range.from, range.to)

  if (authenticatedUserOrganizationMember?.role !== OrganizationUserRoleEnum.OWNER) return null

  const onRangeChange = (picked: DateRange) => {
    if (!picked.from) return
    const to = picked.to ?? new Date()
    const earliest = new Date(to.getTime() - MAX_RANGE_MS)
    setRange({ from: picked.from < earliest ? earliest : picked.from, to })
    setPagination((previous) => ({ ...previous, pageIndex: 0 }))
  }
  const onSort = (field: SortField) => {
    setSort((previous) => ({ field, descending: previous.field === field ? !previous.descending : true }))
    setPagination((previous) => ({ ...previous, pageIndex: 0 }))
  }

  const usage = query.data
  const total = usage?.total
  const boxes = [...(usage?.boxes ?? [])].sort((a, b) => {
    const value = (box: typeof a) => (sort.field === 'cost' ? box.costCents.total : box[sort.field])
    return sort.descending ? value(b) - value(a) : value(a) - value(b)
  })
  const { pageIndex, pageSize } = pagination
  const pageBoxes = boxes.slice(pageIndex * pageSize, (pageIndex + 1) * pageSize)
  const points = (usage?.buckets ?? []).map((bucket) => ({
    time: new Date(bucket.from).toISOString(),
    cpu: bucket.costCents.cpu / 100,
    memory: bucket.costCents.memory / 100,
    disk: bucket.costCents.disk / 100,
  }))
  const tick = (value: string) =>
    granularity === GetOrganizationBoxUsageGranularityEnum.HOUR
      ? new Date(value).toLocaleTimeString('en-US', { hour: '2-digit', minute: '2-digit', hour12: false })
      : new Date(value).toLocaleDateString('en-US', { month: 'short', day: 'numeric' })

  return (
    <section>
      <SectionTitle
        title="Usage & Cost"
        right={
          <DateRangePicker
            value={range}
            onChange={onRangeChange}
            quickRangesEnabled
            quickRanges={QUICK_RANGES}
            timeSelection
            defaultSelectedQuickRange="Last 30 days"
            className="w-auto"
            contentAlign="end"
          />
        }
      />
      <Panel>
        {query.isError ? (
          <Empty className="py-12">
            <EmptyHeader>
              <EmptyMedia variant="icon" className="bg-destructive-background text-destructive">
                <AlertCircle />
              </EmptyMedia>
              <EmptyTitle className="text-destructive">Failed to load usage</EmptyTitle>
              <EmptyDescription>Usage and cost could not be read for this range.</EmptyDescription>
            </EmptyHeader>
            <EmptyContent>
              <Button variant="secondary" size="sm" onClick={() => query.refetch()}>
                <RefreshCw />
                Retry
              </Button>
            </EmptyContent>
          </Empty>
        ) : !total ? (
          <div className="flex h-[180px] items-center justify-center">
            <Spinner className="size-6" />
          </div>
        ) : (
          <>
            <div className="flex flex-col gap-6 px-[22px] py-5 sm:flex-row sm:gap-14">
              <Metric label="Total Cost" value={dollars(total.costCents.total)} />
              <Metric label="Boxes" value={boxes.length} />
            </div>
            <Separator />

            <div className="-mb-px -mr-px grid grid-cols-1 sm:grid-cols-3">
              {RESOURCES.map((resource) => (
                <div key={resource.key} className="border-b border-r border-border px-[22px] py-4">
                  <p className="font-sans text-label uppercase tracking-[1px] text-muted-foreground">
                    {resource.label}
                  </p>
                  <p className="font-mono text-section font-semibold leading-none tabular-nums">
                    {hours(total[resource.hours])}
                    <span className="ml-1 text-label font-normal tracking-[0.5px] text-muted-foreground">
                      {resource.unit}
                    </span>
                  </p>
                </div>
              ))}
            </div>

            <div className="flex flex-col gap-3 px-[22px] py-5">
              <p className="font-sans text-meta uppercase tracking-[1.5px] text-foreground">
                <span style={{ color: BRAND }}>▸</span> Cost Breakdown
              </p>
              <div className="flex h-1.5 w-full overflow-clip bg-brand/15">
                {RESOURCES.map((resource) => (
                  <div
                    key={resource.key}
                    className="h-full"
                    style={{
                      width: `${share(total.costCents[resource.key], total.costCents.total)}%`,
                      background: resource.color,
                    }}
                  />
                ))}
              </div>
              <div className="flex flex-wrap items-center gap-5">
                {RESOURCES.map((resource) => (
                  <span key={resource.key} className="flex items-center gap-1.5 font-mono text-meta tabular-nums">
                    <span className="size-2" style={{ background: resource.color }} />
                    <span className="uppercase tracking-[0.5px] text-muted-foreground">{resource.label}</span>
                    <span>{dollars(total.costCents[resource.key])}</span>
                    <span className="text-muted-foreground">
                      {Math.round(share(total.costCents[resource.key], total.costCents.total))}%
                    </span>
                  </span>
                ))}
              </div>
            </div>
            <Separator />

            <div className="flex flex-col gap-3 px-[22px] py-5">
              <p className="font-sans text-meta uppercase tracking-[1.5px] text-foreground">
                <span style={{ color: BRAND }}>▸</span> Cost Timeline
              </p>
              <ChartContainer config={chartConfig} className="aspect-auto h-[200px] w-full">
                <BarChart data={points}>
                  <CartesianGrid vertical={false} />
                  <XAxis
                    dataKey="time"
                    tickLine={false}
                    axisLine={false}
                    tickMargin={8}
                    minTickGap={32}
                    tickFormatter={tick}
                    tick={{ fontSize: 10 }}
                  />
                  <YAxis
                    tickLine={false}
                    axisLine={false}
                    width={56}
                    tickCount={4}
                    tick={{ fontSize: 10 }}
                    tickFormatter={(value) => formatMoney(value)}
                  />
                  <ChartTooltip
                    cursor={false}
                    content={<ChartTooltipContent indicator="dot" labelFormatter={(label) => tick(String(label))} />}
                  />
                  {RESOURCES.map((resource) => (
                    <Bar
                      key={resource.key}
                      dataKey={resource.key}
                      stackId="cost"
                      fill={`var(--color-${resource.key})`}
                    />
                  ))}
                </BarChart>
              </ChartContainer>
            </div>
            <Separator />

            <div className="px-4 pb-2 pt-4">
              <p className="px-[6px] pb-2 font-sans text-meta uppercase tracking-[1.5px] text-foreground">
                <span style={{ color: BRAND }}>▸</span> Per-Box Usage
              </p>
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead>Box</TableHead>
                    {SORT_COLUMNS.map(([field, label]) => (
                      <TableHead key={field} className="cursor-pointer hover:bg-muted">
                        <button
                          type="button"
                          className="group/sort-header flex w-full items-center justify-end gap-2"
                          onClick={() => onSort(field)}
                        >
                          {label}
                          <SortOrderIcon sort={sort.field === field ? (sort.descending ? 'desc' : 'asc') : null} />
                        </button>
                      </TableHead>
                    ))}
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {pageBoxes.map((box) => (
                    <TableRow key={box.boxId}>
                      <TableCell className="font-mono text-meta">{box.boxId}</TableCell>
                      <TableCell className="text-right font-mono tabular-nums">
                        {dollars(box.costCents.total)}
                      </TableCell>
                      <TableCell className="text-right font-mono tabular-nums">{hours(box.cpuHours)}</TableCell>
                      <TableCell className="text-right font-mono tabular-nums">{hours(box.memoryGibHours)}</TableCell>
                      <TableCell className="text-right font-mono tabular-nums">{hours(box.diskGibHours)}</TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
              <ResourcePagination
                pageIndex={pageIndex}
                pageSize={pageSize}
                pageCount={Math.max(1, Math.ceil(boxes.length / pageSize))}
                totalItems={boxes.length}
                itemRangeLabel={`${boxes.length ? pageIndex * pageSize + 1 : 0}–${Math.min(
                  boxes.length,
                  (pageIndex + 1) * pageSize,
                )} of ${boxes.length} boxes`}
                onPaginationChange={setPagination}
              />
            </div>
          </>
        )}
      </Panel>
    </section>
  )
}
