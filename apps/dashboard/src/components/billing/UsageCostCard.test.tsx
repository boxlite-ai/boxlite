// @vitest-environment jsdom

/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { act, createElement } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { UsageCostCard } from './UsageCostCard'

const mocks = vi.hoisted(() => ({
  boxUsageQuery: vi.fn(),
  usagePricesQuery: vi.fn(),
  role: 'owner',
  pickedRange: { from: new Date(), to: new Date() },
}))

vi.mock('@/hooks/queries/billingQueries', () => ({
  useOwnerBoxUsageQuery: mocks.boxUsageQuery,
}))

vi.mock('@/hooks/queries/useUsagePricesQuery', () => ({
  useUsagePricesQuery: mocks.usagePricesQuery,
}))

vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({ authenticatedUserOrganizationMember: { role: mocks.role } }),
}))

vi.mock('@/components/ui/date-range-picker', () => ({
  DateRangePicker: ({ onChange }: { onChange: (range: { from: Date; to: Date }) => void }) =>
    createElement('button', { 'data-testid': 'pick-range', onClick: () => onChange(mocks.pickedRange) }),
}))

const now = new Date('2026-12-08T12:00:00.000Z')
const prices = {
  schemaVersion: 1,
  currency: 'USD',
  prices: [
    { code: 'cpu', unit: 'core_hour', unitPriceCents: 5 },
    { code: 'mem', unit: 'gib_hour', unitPriceCents: 2 },
    { code: 'disk', unit: 'gib_hour', unitPriceCents: 0.1 },
  ],
}
const usage = {
  from: new Date('2026-11-08T12:00:00.000Z'),
  to: now,
  page: 1,
  pageSize: 10,
  total: {
    boxCount: 2,
    cpuHours: 12,
    memoryGibHours: 20,
    diskGibHours: 100,
  },
  items: [
    { boxId: 'box-large', cpuHours: 10, memoryGibHours: 16, diskGibHours: 80 },
    { boxId: 'box-small', cpuHours: 2, memoryGibHours: 4, diskGibHours: 20 },
  ],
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
    mocks.usagePricesQuery.mockReset().mockReturnValue({ data: prices })
  })

  afterEach(() => {
    act(() => root?.unmount())
    root = null
    document.body.innerHTML = ''
    vi.useRealTimers()
  })

  it('requests 30 days paginated and estimates list-price cost client-side', () => {
    render()

    expect(mocks.boxUsageQuery).toHaveBeenLastCalledWith({
      from: new Date('2026-11-08T12:00:00.000Z'),
      to: now,
      page: 1,
      pageSize: 10,
    })
    // 12 * 5 + 20 * 2 + 100 * 0.1 = 110 cents = $1.10
    expect(document.body.textContent).toContain('$1.10')
    expect(document.body.textContent).toContain('12')
    expect(boxIds()).toEqual(['box-large', 'box-small'])
  })

  it('explains why fractional estimates may leave the wallet unchanged', () => {
    const resources = { cpuHours: 0.084, memoryGibHours: 0.12, diskGibHours: 0 }
    mocks.boxUsageQuery.mockReturnValue({
      data: { ...usage, total: { boxCount: 1, ...resources }, items: [{ boxId: 'box-small', ...resources }] },
    })

    render()

    expect(document.body.textContent).toContain('$0.0066')
    expect(document.body.textContent).toContain('Charges round to cents per resource as usage accumulates.')
    expect(document.body.textContent).toContain('Small estimates may leave your balance unchanged.')
    expect(document.querySelector('thead')?.textContent).toContain('Estimated cost')
    expect(document.querySelector('tbody')?.textContent).toContain('$0.0066')
  })

  it('still renders resource usage when list prices are unavailable', () => {
    mocks.usagePricesQuery.mockReturnValue({ data: undefined })

    render()

    expect(document.body.textContent).toContain('—')
    expect(document.body.textContent).not.toContain('Charges round')
    expect(document.body.textContent).toContain('12')
    expect(boxIds()).toEqual(['box-large', 'box-small'])
  })

  it('caps a picked range at 92 days', () => {
    render()

    mocks.pickedRange = { from: new Date('2026-01-01T00:00:00.000Z'), to: now }
    act(() => document.querySelector<HTMLButtonElement>('[data-testid="pick-range"]')?.click())
    expect(mocks.boxUsageQuery).toHaveBeenLastCalledWith(
      expect.objectContaining({ from: new Date('2026-09-07T12:00:00.000Z'), to: now, page: 1 }),
    )
  })

  it('stays hidden from members who are not owners', () => {
    mocks.role = 'member'

    render()

    expect(document.body.textContent).toBe('')
  })
})
