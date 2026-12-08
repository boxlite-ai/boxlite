// @vitest-environment jsdom

/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { act, createElement, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const mocks = vi.hoisted(() => ({
  boxUsageQuery: vi.fn(),
  role: 'owner',
  pickedRange: { from: new Date(), to: new Date() },
}))

vi.mock('@/hooks/queries/billingQueries', () => ({
  useOwnerBoxUsageQuery: mocks.boxUsageQuery,
}))

vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({ authenticatedUserOrganizationMember: { role: mocks.role } }),
}))

vi.mock('@/components/ui/date-range-picker', () => ({
  DateRangePicker: ({ onChange }: { onChange: (range: { from: Date; to: Date }) => void }) =>
    createElement('button', { 'data-testid': 'pick-range', onClick: () => onChange(mocks.pickedRange) }),
}))

vi.mock('@/components/ui/chart', () => ({
  ChartContainer: ({ children }: { children: ReactNode }) => createElement('div', {}, children),
  ChartTooltip: () => null,
  ChartTooltipContent: () => null,
}))

vi.mock('recharts', () => ({
  BarChart: ({ data, children }: { data: unknown; children: ReactNode }) =>
    createElement('svg', { 'data-testid': 'bar-chart', 'data-points': JSON.stringify(data) }, children),
  Bar: () => null,
  CartesianGrid: () => null,
  XAxis: () => null,
  YAxis: () => null,
}))

import { UsageCostCard } from './UsageCostCard'

const now = new Date('2026-12-08T12:00:00.000Z')
const amount = (cpuHours: number, totalCents: number) => ({
  cpuHours,
  memoryGibHours: cpuHours * 2,
  diskGibHours: cpuHours * 10,
  costCents: { cpu: totalCents * 0.6, memory: totalCents * 0.3, disk: totalCents * 0.1, total: totalCents },
})
const usage = {
  from: new Date('2026-11-08T12:00:00.000Z'),
  to: now,
  granularity: 'day',
  total: amount(12, 1000),
  boxes: [
    { boxId: 'box-small', ...amount(2, 100) },
    { boxId: 'box-large', ...amount(10, 900) },
  ],
  buckets: [{ from: new Date('2026-11-08T12:00:00.000Z'), to: now, ...amount(12, 1000) }],
}

describe('UsageCostCard', () => {
  let root: Root | null = null

  const render = () => {
    const host = document.createElement('div')
    document.body.appendChild(host)
    act(() => {
      root = createRoot(host)
      root.render(createElement(UsageCostCard))
    })
  }
  const boxIds = () =>
    Array.from(document.querySelectorAll('tbody tr')).map((row) => row.firstElementChild?.textContent)

  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    vi.useFakeTimers({ toFake: ['Date'] }).setSystemTime(now)
    mocks.role = 'owner'
    mocks.boxUsageQuery.mockReset().mockReturnValue({ data: usage, isError: false, refetch: vi.fn() })
  })

  afterEach(() => {
    act(() => root?.unmount())
    root = null
    document.body.innerHTML = ''
    vi.useRealTimers()
  })

  it('shows the last 30 days in day buckets with Boxes ranked by cost', () => {
    render()

    expect(mocks.boxUsageQuery).toHaveBeenLastCalledWith('day', new Date('2026-11-08T12:00:00.000Z'), now)
    expect(document.body.textContent).toContain('$10.00')
    expect(boxIds()).toEqual(['box-large', 'box-small'])
    expect(
      JSON.parse(document.querySelector<HTMLElement>('[data-testid="bar-chart"]')?.dataset.points ?? '[]'),
    ).toEqual([{ time: '2026-11-08T12:00:00.000Z', cpu: 6, memory: 3, disk: 1 }])

    act(() => document.querySelector<HTMLButtonElement>('thead button')?.click())
    expect(boxIds()).toEqual(['box-small', 'box-large'])
  })

  it('asks for hour buckets for a short range and caps a long one at 92 days', () => {
    render()

    mocks.pickedRange = { from: new Date('2026-12-07T12:00:00.000Z'), to: now }
    act(() => document.querySelector<HTMLButtonElement>('[data-testid="pick-range"]')?.click())
    expect(mocks.boxUsageQuery).toHaveBeenLastCalledWith('hour', mocks.pickedRange.from, now)

    mocks.pickedRange = { from: new Date('2026-01-01T00:00:00.000Z'), to: now }
    act(() => document.querySelector<HTMLButtonElement>('[data-testid="pick-range"]')?.click())
    expect(mocks.boxUsageQuery).toHaveBeenLastCalledWith('day', new Date('2026-09-07T12:00:00.000Z'), now)
  })

  it('stays hidden from members who are not owners', () => {
    mocks.role = 'member'

    render()

    expect(document.body.textContent).toBe('')
  })
})
