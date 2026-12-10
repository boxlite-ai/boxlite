/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { UsagePrices } from '@/billing-api'
import { BRAND, Metric, Panel, SectionTitle } from '@/components/ascii'
import { ResourcePagination } from '@/components/ResourcePagination'
import { SortOrderIcon } from '@/components/SortIcon'
import { Button } from '@/components/ui/button'
import { DateRangePicker, QuickRangesConfig } from '@/components/ui/date-range-picker'
import { Empty, EmptyContent, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle } from '@/components/ui/empty'
import { AlertCircle, RefreshCw } from '@/components/ui/icon'
import { Separator } from '@/components/ui/separator'
import { Spinner } from '@/components/ui/spinner'
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from '@/components/ui/table'
import { useOwnerBoxUsageQuery } from '@/hooks/queries/billingQueries'
import { useUsagePricesQuery } from '@/hooks/queries/useUsagePricesQuery'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { formatMoney } from '@/lib/utils'
import {
  GetOrganizationBoxUsageSortByEnum,
  GetOrganizationBoxUsageSortOrderEnum,
  OrganizationUserRoleEnum,
} from '@boxlite-ai/api-client'
import { subDays } from 'date-fns'
import { useMemo, useState } from 'react'
import { DateRange } from 'react-day-picker'

const QUICK_RANGES: QuickRangesConfig = { hours: [24], days: [7, 30, 90] }
const DAY_MS = 24 * 60 * 60 * 1000
// The API caps ranges at 92 days counted in hours, so daylight saving shifts cannot exceed it.
const MAX_RANGE_MS = 92 * DAY_MS

const RESOURCES = [
  { key: 'cpu', priceCode: 'cpu', label: 'CPU', unit: 'vCPU·h', hours: 'cpuHours', color: 'hsl(var(--chart-1))' },
  {
    key: 'memory',
    priceCode: 'mem',
    label: 'Memory',
    unit: 'GiB·h',
    hours: 'memoryGibHours',
    color: 'hsl(var(--chart-2))',
  },
  {
    key: 'disk',
    priceCode: 'disk',
    label: 'Disk',
    unit: 'GiB·h',
    hours: 'diskGibHours',
    color: 'hsl(var(--chart-3))',
  },
] as const

const SORT_COLUMNS = [
  [GetOrganizationBoxUsageSortByEnum.CPU_HOURS, 'CPU (vCPU·h)'],
  [GetOrganizationBoxUsageSortByEnum.MEMORY_GIB_HOURS, 'Memory (GiB·h)'],
  [GetOrganizationBoxUsageSortByEnum.DISK_GIB_HOURS, 'Disk (GiB·h)'],
] as const

type UnitPrices = { cpu: number; memory: number; disk: number }
type ResourceCosts = { cpu: number; memory: number; disk: number; total: number }

const hours = (value: number) => value.toLocaleString('en-US', { maximumFractionDigits: value < 10 ? 2 : 1 })
const dollars = (cents: number) =>
  formatMoney(cents / 100, { minimumFractionDigits: 2, maximumFractionDigits: cents < 100 ? 4 : 2 })
const share = (part: number, whole: number) => (whole ? (part / whole) * 100 : 0)

function extractUnitPrices(prices: UsagePrices | undefined): UnitPrices | null {
  if (!prices?.prices) return null
  const rate = (code: string) => {
    const entry = prices.prices.find((item) => item.code === code)
    return typeof entry?.unitPriceCents === 'number' && Number.isFinite(entry.unitPriceCents)
      ? entry.unitPriceCents
      : null
  }
  const cpu = rate('cpu')
  const memory = rate('mem')
  const disk = rate('disk')
  if (cpu === null || memory === null || disk === null) return null
  return { cpu, memory, disk }
}

function estimateCostCents(
  usage: { cpuHours: number; memoryGibHours: number; diskGibHours: number },
  unitPrices: UnitPrices | null,
): ResourceCosts | null {
  if (!unitPrices) return null
  const cpu = usage.cpuHours * unitPrices.cpu
  const memory = usage.memoryGibHours * unitPrices.memory
  const disk = usage.diskGibHours * unitPrices.disk
  return { cpu, memory, disk, total: cpu + memory + disk }
}

/** Archived resource usage per Box for a chosen range, priced at Commerce's published list rates. */
export function UsageCostCard() {
  const { authenticatedUserOrganizationMember } = useSelectedOrganization()
  const isOwner = authenticatedUserOrganizationMember?.role === OrganizationUserRoleEnum.OWNER

  const [range, setRange] = useState<{ from: Date; to: Date }>(() => {
    const to = new Date()
    return { from: subDays(to, 30), to }
  })
  const [sort, setSort] = useState<{
    field: GetOrganizationBoxUsageSortByEnum
    order: GetOrganizationBoxUsageSortOrderEnum
  }>({
    field: GetOrganizationBoxUsageSortByEnum.CPU_HOURS,
    order: GetOrganizationBoxUsageSortOrderEnum.DESC,
  })
  const [pagination, setPagination] = useState({ pageIndex: 0, pageSize: 10 })

  const query = useOwnerBoxUsageQuery({
    from: range.from,
    to: range.to,
    sortBy: sort.field,
    sortOrder: sort.order,
    page: pagination.pageIndex + 1,
    pageSize: pagination.pageSize,
  })
  const pricesQuery = useUsagePricesQuery({ enabled: isOwner })
  const unitPrices = useMemo(() => extractUnitPrices(pricesQuery.data), [pricesQuery.data])

  if (!isOwner) return null

  const onRangeChange = (picked: DateRange) => {
    if (!picked.from) return
    const to = picked.to ?? new Date()
    const earliest = new Date(to.getTime() - MAX_RANGE_MS)
    setRange({ from: picked.from < earliest ? earliest : picked.from, to })
    setPagination((previous) => ({ ...previous, pageIndex: 0 }))
  }

  const onSort = (field: GetOrganizationBoxUsageSortByEnum) => {
    setSort((previous) => ({
      field,
      order:
        previous.field === field && previous.order === GetOrganizationBoxUsageSortOrderEnum.DESC
          ? GetOrganizationBoxUsageSortOrderEnum.ASC
          : GetOrganizationBoxUsageSortOrderEnum.DESC,
    }))
    setPagination((previous) => ({ ...previous, pageIndex: 0 }))
  }

  const usage = query.data
  const total = usage?.total
  const totalCost = total ? estimateCostCents(total, unitPrices) : null
  const items = usage?.items ?? []
  const boxCount = total?.boxCount ?? 0
  const { pageIndex, pageSize } = pagination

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
              <EmptyDescription>Usage could not be read for this range.</EmptyDescription>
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
              <Metric label="Total Cost" value={totalCost ? dollars(totalCost.total) : '—'} />
              <Metric label="Boxes" value={boxCount} />
            </div>
            <Separator />

            <div className="-mb-px -mr-px grid grid-cols-1 sm:grid-cols-3">
              {RESOURCES.map((resource) => {
                const resourceCost = totalCost ? totalCost[resource.key] : null
                const pct =
                  totalCost && resourceCost !== null ? Math.round(share(resourceCost, totalCost.total)) : null
                return (
                  <div
                    key={resource.key}
                    className="flex flex-col justify-between gap-3 border-b border-r border-border px-[22px] py-4"
                  >
                    <div className="flex items-center justify-between gap-2">
                      <span className="flex items-center gap-1.5 font-sans text-label uppercase tracking-[1px] text-muted-foreground">
                        <span className="size-2 shrink-0" style={{ background: resource.color }} />
                        {resource.label}
                      </span>
                      {pct !== null && (
                        <span className="font-mono text-meta tabular-nums text-muted-foreground">{pct}%</span>
                      )}
                    </div>
                    <p className="font-mono text-section font-semibold leading-none tabular-nums text-foreground">
                      {resourceCost !== null ? dollars(resourceCost) : '—'}
                    </p>
                    <div className="flex items-baseline justify-between gap-2 border-t border-border/60 pt-2.5">
                      <span className="font-sans text-label uppercase tracking-[0.5px] text-muted-foreground">
                        Usage
                      </span>
                      <span className="font-mono text-body font-medium leading-none tabular-nums text-foreground">
                        {hours(total[resource.hours])}
                        <span className="ml-1 text-meta font-normal text-muted-foreground">{resource.unit}</span>
                      </span>
                    </div>
                  </div>
                )
              })}
            </div>

            {totalCost && totalCost.total > 0 && (
              <div className="flex h-1.5 w-full overflow-clip bg-brand/15">
                {RESOURCES.map((resource) => (
                  <div
                    key={resource.key}
                    className="h-full"
                    style={{
                      width: `${share(totalCost[resource.key], totalCost.total)}%`,
                      background: resource.color,
                    }}
                  />
                ))}
              </div>
            )}
            <Separator />

            <div className="px-4 pb-2 pt-4">
              <p className="px-[6px] pb-2 font-sans text-meta uppercase tracking-[1.5px] text-foreground">
                <span style={{ color: BRAND }}>▸</span> Per-Box Usage
              </p>
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead>Box</TableHead>
                    <TableHead className="text-right">Cost</TableHead>
                    {SORT_COLUMNS.map(([field, label]) => (
                      <TableHead key={field} className="cursor-pointer hover:bg-muted">
                        <button
                          type="button"
                          className="group/sort-header flex w-full items-center justify-end gap-2"
                          onClick={() => onSort(field)}
                        >
                          {label}
                          <SortOrderIcon
                            sort={
                              sort.field === field
                                ? sort.order === GetOrganizationBoxUsageSortOrderEnum.DESC
                                  ? 'desc'
                                  : 'asc'
                                : null
                            }
                          />
                        </button>
                      </TableHead>
                    ))}
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {items.map((box) => {
                    const rowCost = estimateCostCents(box, unitPrices)
                    return (
                      <TableRow key={box.boxId}>
                        <TableCell className="font-mono text-meta">{box.boxId}</TableCell>
                        <TableCell className="text-right font-mono font-semibold tabular-nums text-foreground">
                          {rowCost ? dollars(rowCost.total) : '—'}
                        </TableCell>
                        <TableCell className="text-right font-mono tabular-nums text-foreground">
                          {hours(box.cpuHours)}
                        </TableCell>
                        <TableCell className="text-right font-mono tabular-nums text-foreground">
                          {hours(box.memoryGibHours)}
                        </TableCell>
                        <TableCell className="text-right font-mono tabular-nums text-foreground">
                          {hours(box.diskGibHours)}
                        </TableCell>
                      </TableRow>
                    )
                  })}
                </TableBody>
              </Table>
              <ResourcePagination
                pageIndex={pageIndex}
                pageSize={pageSize}
                pageCount={Math.max(1, Math.ceil(boxCount / pageSize))}
                totalItems={boxCount}
                itemRangeLabel={`${boxCount ? pageIndex * pageSize + 1 : 0}–${Math.min(
                  boxCount,
                  (pageIndex + 1) * pageSize,
                )} of ${boxCount} boxes`}
                onPaginationChange={setPagination}
              />
            </div>
          </>
        )}
      </Panel>
    </section>
  )
}
