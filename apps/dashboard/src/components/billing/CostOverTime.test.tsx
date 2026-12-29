// @vitest-environment jsdom

/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { getByRole } from '@testing-library/dom'
import { act, cloneElement, type ReactElement } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { CostOverTime } from './CostOverTime'

const usageSeries = vi.hoisted(() => vi.fn())
vi.mock('@/hooks/queries/billingQueries', () => ({ useOwnerUsageSeriesQuery: usageSeries }))

// jsdom has no layout. Give the real chart a fixed viewport.
vi.mock('recharts', async (importOriginal) => ({
  ...(await importOriginal<typeof import('recharts')>()),
  ResponsiveContainer: ({ children }: { children: ReactElement<{ width: number; height: number }> }) =>
    cloneElement(children, { width: 640, height: 180 }),
}))

const day = {
  from: new Date('2026-08-29T12:00:00Z'),
  to: new Date('2026-08-30T12:00:00Z'),
  creditFromSubscription: 5,
  creditFromGrant: 0,
  creditFromPurchase: 0,
}
const nextDay = {
  from: day.to,
  to: new Date('2026-08-31T12:00:00Z'),
  creditFromSubscription: 100,
  creditFromGrant: 60,
  creditFromPurchase: 150,
}

describe('CostOverTime', () => {
  let root: Root

  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    root = createRoot(document.body.appendChild(document.createElement('div')))
    usageSeries.mockImplementation((granularity: string) => ({
      data: granularity === 'day' ? [day, nextDay] : [nextDay],
    }))
  })

  afterEach(() => {
    act(() => root.unmount())
    document.body.innerHTML = ''
  })

  it('uses the theme primary color for Plan and fixed colors for Grant and Purchase curves and fills', () => {
    act(() => root.render(<CostOverTime />))
    const chart = getByRole(document.body, 'application')
    const colors = ['hsl(var(--primary))', '#00b0f2', '#8c919b']
    const curves = chart.querySelectorAll('.recharts-area-curve')
    expect(Array.from(curves, (curve) => curve.getAttribute('stroke'))).toEqual(colors)
    const gradients = chart.querySelectorAll('linearGradient')
    const fills = chart.querySelectorAll('.recharts-area-area')
    colors.forEach((color, index) => {
      expect(fills[index].getAttribute('fill')).toBe(`url(#${gradients[index].id})`)
      const stops = gradients[index].querySelectorAll('stop')
      expect(Array.from(stops, (stop) => stop.getAttribute('stop-color'))).toEqual([color, color])
      const opacity = Array.from(stops, (stop) => Number(stop.getAttribute('stop-opacity')))
      expect(opacity[0]).toBeGreaterThan(opacity[1])
    })
  })

  it('shows period totals and formats zero credit in the keyboard tooltip', () => {
    act(() => root.render(<CostOverTime />))
    expect(document.body.textContent).toContain('$3.15 · Last 30 days')
    expect(document.body.textContent).toContain('Plan$1.05Grant$0.60Purchase$1.50')
    const chart = getByRole(document.body, 'application')
    act(() => chart.focus())
    expect(document.body.textContent).toContain('Plan$0.05Grant$0.00Purchase$0.00')
    act(() => {
      chart.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true }))
    })
    expect(document.body.textContent).toContain('$3.10Plan$1.00Grant$0.60Purchase$1.50')
  })

  it('shows hourly credit in source order and totals only the selected window', () => {
    act(() => root.render(<CostOverTime />))
    act(() => getByRole(document.body, 'button', { name: 'List' }).click())
    expect(document.body.textContent).toContain('$3.10 · Last 24 hours')
    const table = getByRole<HTMLTableElement>(document.body, 'table', { name: /Hourly settled cost/ })
    expect([...table.rows[0].cells].map((cell) => cell.textContent)).toEqual([
      'Hour',
      'Plan',
      'Grant',
      'Purchase',
      'Total',
    ])
    expect([...table.rows[1].cells].slice(1).map((cell) => cell.textContent)).toEqual([
      '$1.000',
      '$0.600',
      '$1.500',
      '$3.100',
    ])
  })

  it('distinguishes a period of zero credit use from an empty series', () => {
    usageSeries.mockReturnValue({ data: [{ ...day, creditFromSubscription: 0 }] })
    act(() => root.render(<CostOverTime />))
    expect(document.body.textContent).toContain('$0.00 · Last 30 days')
    expect(document.body.textContent).toContain('No credit used')
    usageSeries.mockReturnValue({ data: [] })
    act(() => root.render(<CostOverTime />))
    expect(document.body.textContent).toContain('No cost yet')
    expect(document.body.textContent).not.toContain('$0.00')
  })
})
