// @vitest-environment jsdom
/*
 * Copyright (c) 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import React, { act, createContext, useContext } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { BoxMetricsTab } from './BoxMetricsTab'
import type { HistoryRow } from '@/hooks/boxMetricSeries'

const mocks = vi.hoisted(() => ({
  get: vi.fn(),
  selectedOrganization: { id: 'org-1', name: 'Acme' } as { id: string; name: string } | null,
}))

vi.mock('@/hooks/useApi', () => ({
  useApi: () => ({
    axiosInstance: {
      get: mocks.get,
    },
  }),
}))

vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: mocks.selectedOrganization,
  }),
}))

const ChartDataContext = createContext<Array<Record<string, unknown>>>([])

type AreaProps = {
  dataKey: string
  dot?: false | ((point: { index: number; cx: number; cy: number | null }) => React.ReactNode)
}

vi.mock('@/components/ui/chart', () => ({
  ChartContainer: ({ children }: { children?: React.ReactNode }) => <div data-testid="chart-container">{children}</div>,
  ChartTooltip: ({
    content,
  }: {
    content?: (props: {
      active?: boolean
      label?: unknown
      payload?: Array<{ payload?: Record<string, unknown> }>
    }) => React.ReactNode
  }) => {
    const data = useContext(ChartDataContext)
    const first = data[0]
    const last = data[data.length - 1]
    if (!content) return null
    return (
      <div data-testid="chart-tooltip">
        {content({ active: false, label: last?.timestamp, payload: [] })}
        {first ? content({ active: true, label: first.timestamp, payload: [{ payload: first }] }) : null}
        {last ? content({ active: true, label: last.timestamp, payload: [{ payload: last }] }) : null}
        {last ? content({ active: true, label: 'not-a-date', payload: [{ payload: last }] }) : null}
      </div>
    )
  },
}))

vi.mock('recharts', () => ({
  AreaChart: ({ data = [], children }: { data?: Array<Record<string, unknown>>; children?: React.ReactNode }) => (
    <ChartDataContext.Provider value={data}>
      <div data-testid="area-chart">{children}</div>
    </ChartDataContext.Provider>
  ),
  Area: ({ dataKey, dot }: AreaProps) => {
    const data = useContext(ChartDataContext)
    return (
      <svg data-testid={`area-${dataKey}`}>
        {dot &&
          data.map((row, index) => {
            const value = row[dataKey]
            return dot({ index, cx: index, cy: typeof value === 'number' ? value : null })
          })}
      </svg>
    )
  },
  CartesianGrid: () => <div data-testid="cartesian-grid" />,
  ReferenceLine: ({ y }: { y?: number }) => <div data-testid={`ref-line-${y}`} />,
  XAxis: ({ tickFormatter }: { tickFormatter?: (v: string) => string }) => {
    const data = useContext(ChartDataContext)
    const formatted = [
      ...data.map((pt) => (tickFormatter ? tickFormatter(String(pt.timestamp)) : String(pt.timestamp))),
      tickFormatter ? tickFormatter('invalid-ts') : '',
    ]
    return <div data-testid="x-axis">{formatted.join('|')}</div>
  },
  YAxis: ({ tickFormatter }: { tickFormatter?: (v: number) => string }) => {
    const samples = [0, 500, 2048, 2 * 1024 * 1024, 2 * 1024 * 1024 * 1024]
    const formatted = tickFormatter ? samples.map((v) => tickFormatter(v)).join('|') : ''
    return <div data-testid="y-axis">{formatted}</div>
  },
}))

const GIB = 1024 * 1024 * 1024

const SAMPLE_ROWS: HistoryRow[] = [
  {
    timestamp_ms: Date.parse('2026-12-23T10:00:00.000Z'),
    cpu_percent: null,
    peak_cpu_percent: null,
    memory_bytes: null,
    peak_memory_bytes: null,
    memory_total_bytes: null,
    disk_used_bytes: null,
    disk_total_bytes: null,
    rx_bytes_per_second: 3 * 1024 * 1024,
    tx_bytes_per_second: 2048,
  },
  {
    timestamp_ms: Date.parse('2026-12-23T10:05:00.000Z'),
    cpu_percent: 82.4,
    peak_cpu_percent: 96.5,
    memory_bytes: Math.round(1.5 * GIB),
    peak_memory_bytes: Math.round(1.7 * GIB),
    memory_total_bytes: 2 * GIB,
    disk_used_bytes: Math.round(12.5 * GIB),
    disk_total_bytes: 20 * GIB,
    rx_bytes_per_second: 3 * 1024 * 1024,
    tx_bytes_per_second: 2 * GIB,
  },
  {
    timestamp_ms: Date.parse('2026-12-23T10:10:00.000Z'),
    cpu_percent: 100,
    peak_cpu_percent: 100,
    memory_bytes: Math.round(1.9 * GIB),
    peak_memory_bytes: Math.round(1.95 * GIB),
    memory_total_bytes: 2 * GIB,
    disk_used_bytes: Math.round(16.5 * GIB),
    disk_total_bytes: 20 * GIB,
    rx_bytes_per_second: 2 * GIB,
    tx_bytes_per_second: 256,
  },
]

async function flush() {
  await act(async () => {
    await Promise.resolve()
    await new Promise((resolve) => setTimeout(resolve, 0))
  })
}

describe('BoxMetricsTab', () => {
  let container: HTMLDivElement
  let root: Root

  beforeEach(() => {
    ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
    mocks.get.mockReset()
    mocks.selectedOrganization = { id: 'org-1', name: 'Acme' }
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
  })

  afterEach(async () => {
    await act(async () => {
      root.unmount()
    })
    container.remove()
    vi.useRealTimers()
  })

  function renderTab(boxId = 'box-1', compact = false) {
    const queryClient = new QueryClient({
      defaultOptions: {
        queries: { retry: false, gcTime: 0 },
      },
    })
    return act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <BoxMetricsTab boxId={boxId} compact={compact} />
        </QueryClientProvider>,
      )
    })
  }

  it('shows loading skeletons while the history request is pending', async () => {
    mocks.get.mockImplementation(() => new Promise(() => {}))
    await renderTab()
    expect(container.querySelectorAll('.grid > div').length).toBe(4)
  })

  it('shows error state and retries when clicking Retry', async () => {
    mocks.get.mockRejectedValueOnce(new Error('network failure')).mockResolvedValueOnce({ data: SAMPLE_ROWS })
    await renderTab()
    await flush()

    expect(container.textContent).toContain('Failed to load metrics')
    const retryButton = Array.from(container.querySelectorAll('button')).find((b) => b.textContent?.includes('Retry'))
    expect(retryButton).toBeTruthy()
    await act(async () => {
      retryButton?.click()
    })
    await flush()

    expect(mocks.get).toHaveBeenCalledTimes(2)
    expect(container.textContent).toContain('CPU')
  })

  it('shows empty state when ClickHouse returns no samples', async () => {
    mocks.get.mockResolvedValue({ data: [] })
    await renderTab()
    await flush()

    expect(container.textContent).toContain('No metrics available')
  })

  it('does not fetch when no organization is selected', async () => {
    mocks.selectedOrganization = null
    mocks.get.mockResolvedValue({ data: SAMPLE_ROWS })
    await renderTab()
    await flush()

    expect(mocks.get).not.toHaveBeenCalled()
    expect(container.textContent).toContain('No metrics available')
  })

  it('renders all 4 synced panels, switches presets, toggles GiB units, and refreshes', async () => {
    mocks.get.mockResolvedValue({ data: SAMPLE_ROWS })
    await renderTab('box/special')
    await flush()

    expect(mocks.get).toHaveBeenCalledWith(
      '/box/box%2Fspecial/metrics/history',
      expect.objectContaining({
        headers: { 'X-BoxLite-Organization-ID': 'org-1' },
        params: expect.objectContaining({ from: expect.any(Number), to: expect.any(Number) }),
      }),
    )

    expect(container.textContent).toContain('Live · 30s samples')
    expect(Array.from(container.querySelectorAll('h2'), (heading) => heading.textContent)).toEqual([
      'CPU',
      'Memory',
      'Network',
      'Disk',
    ])
    expect(container.textContent).toContain('100%')
    expect(container.textContent).toContain('1.90 GiB / 2.00 GiB')
    expect(container.textContent).toContain('16.5 GiB / 20.0 GiB')
    expect(container.textContent).toContain('2.0 GB/s')
    expect(container.textContent).toContain('256 B/s')
    expect(container.querySelector('[data-testid="area-cpuPeak"]')).toBeNull()

    // Switch to 24h preset -> 5m buckets + CPU Peak overlay
    const findButton = (text: string) =>
      Array.from(container.querySelectorAll('button')).find((b) => b.textContent?.trim() === text)
    await act(async () => {
      findButton('24h')?.click()
    })
    await flush()
    expect(container.textContent).toContain('Live · 5m buckets')
    expect(container.querySelector('[data-testid="area-cpuPeak"]')).toBeTruthy()
    expect(container.textContent).toContain('CPU Peak')

    // Switch to 7d preset -> 30m buckets + multi-day X axis
    await act(async () => {
      findButton('7d')?.click()
    })
    await flush()
    expect(container.textContent).toContain('Live · 30m buckets')

    // Switch through 15m and 6h presets and trigger manual refresh
    await act(async () => {
      findButton('15m')?.click()
    })
    await flush()
    await act(async () => {
      findButton('6h')?.click()
    })
    await flush()

    const refreshButton = container.querySelector('button[aria-label="Refresh metrics"]') as HTMLButtonElement
    expect(refreshButton).toBeTruthy()
    await act(async () => {
      refreshButton.click()
    })
    await flush()

    // Toggle both Memory and Disk panels from % to GiB and back to %
    const gibButtons = Array.from(container.querySelectorAll('button')).filter((b) => b.textContent?.trim() === 'GiB')
    expect(gibButtons.length).toBe(2)
    await act(async () => {
      gibButtons[0].click()
      gibButtons[1].click()
    })
    expect(container.querySelector('[data-testid="area-memUsedGiB"]')).toBeTruthy()
    expect(container.querySelector('[data-testid="area-memTotalGiB"]')).toBeTruthy()
    expect(container.querySelector('[data-testid="area-diskUsedGiB"]')).toBeTruthy()
    expect(container.querySelector('[data-testid="area-diskTotalGiB"]')).toBeTruthy()

    const pctButtons = Array.from(container.querySelectorAll('button')).filter((b) => b.textContent?.trim() === '%')
    await act(async () => {
      pctButtons[0].click()
      pctButtons[1].click()
    })
    expect(container.querySelector('[data-testid="area-memPct"]')).toBeTruthy()
    expect(container.querySelector('[data-testid="area-diskPct"]')).toBeTruthy()
  })

  it.each([
    ['CPU', 'cpu_percent', 100, 'cpu', '100%'],
    ['CPU peak', 'peak_cpu_percent', 0, 'cpuPeak', '0.0%'],
    ['Memory peak', 'peak_memory_bytes', 1.5 * GIB, 'memPeakGiB', '1.50 GiB'],
  ] as const)('identifies a single %s reading without a selector', async (title, field, value, series, formatted) => {
    mocks.get.mockResolvedValue({ data: [{ timestamp_ms: 1000, [field]: value }] })
    await renderTab('single', true)
    await flush()

    expect(container.querySelector(`[data-testid="area-${series}"]`)).toBeTruthy()
    expect(container.querySelector('[aria-label="Metric chart"]')).toBeNull()
    expect(container.querySelector('h3')?.textContent).toBe(title)
    expect(container.querySelector('section > div')?.textContent).toContain(formatted)
  })

  it('plots only the reported peaks on the full page, without inventing average readings', async () => {
    mocks.get.mockResolvedValue({ data: [{ timestamp_ms: 1000, peak_cpu_percent: 42, peak_memory_bytes: GIB }] })
    await renderTab()
    await flush()

    expect(Array.from(container.querySelectorAll('h2'), (el) => el.textContent)).toEqual(['CPU peak', 'Memory peak'])
    expect(container.querySelector('[data-testid="chart-tooltip"]')?.textContent).toContain('42.0%')
    expect(container.textContent).not.toContain('Avg')
    expect(container.querySelector('[aria-label="Memory unit"]')).toBeNull()
  })

  it('marks isolated peaks including zero, skipping gaps and adjacent readings', async () => {
    const data = [0, null, 20, 30, null, 40, null].map((peak, index) => ({
      timestamp_ms: (index + 1) * 30_000,
      peak_cpu_percent: peak,
      peak_memory_bytes: index === 1 ? GIB : null,
    }))
    mocks.get.mockResolvedValue({ data })
    await renderTab()
    await flush()

    const markers = (series: string) =>
      Array.from(container.querySelectorAll(`[data-testid="area-${series}"] circle`), (dot) => [
        dot.getAttribute('cx'),
        dot.getAttribute('cy'),
      ])
    expect(markers('cpuPeak')).toEqual([
      ['0', '0'],
      ['5', '40'],
    ])
    expect(markers('memPeakGiB')).toEqual([['1', '1']])
  })

  it.each([
    [79, 'text-foreground'],
    [80, 'text-warning-foreground'],
    [90, 'text-destructive-foreground'],
  ] as const)('uses the %i%% CPU reading to select the headline color', async (percent, color) => {
    mocks.get.mockResolvedValue({ data: [{ timestamp_ms: 1000, cpu_percent: percent }] })
    await renderTab()
    await flush()

    const reading = container.querySelector('section[aria-label="CPU"] span')
    expect(reading?.textContent).toBe(`${percent}.0%`)
    expect(reading?.classList.contains(color)).toBe(true)
  })

  it('shows the empty state when history only contains capacity metadata', async () => {
    mocks.get.mockResolvedValue({ data: [{ timestamp_ms: 1000, memory_total_bytes: GIB }] })
    await renderTab()
    await flush()
    expect(container.textContent).toContain('No metrics available')
    expect(container.textContent).not.toContain('Live')
  })

  it('distinguishes time range and unit groups and keeps each resource’s unit independent', async () => {
    mocks.get.mockResolvedValue({ data: SAMPLE_ROWS })
    await renderTab()
    await flush()

    const groups = Array.from(container.querySelectorAll('[role="group"]'), (group) => group.getAttribute('aria-label'))
    expect(groups).toEqual(['Time range', 'Memory unit', 'Disk unit'])
    const memoryUnits = container.querySelectorAll<HTMLButtonElement>('[aria-label="Memory unit"] [role="radio"]')
    const gib = Array.from(memoryUnits).find((unit) => unit.textContent === 'GiB')
    await act(async () => gib?.click())
    expect(container.querySelector('[data-testid="area-memUsedGiB"]')).toBeTruthy()
    await act(async () => gib?.click())
    const selected = container.querySelector('[aria-label="Memory unit"] [role="radio"][aria-checked="true"]')
    expect(selected?.textContent).toBe('GiB')
    expect(container.querySelector('[data-testid="area-memUsedGiB"]')).toBeTruthy()
    expect(container.querySelector('[data-testid="area-diskPct"]')).toBeTruthy()
  })

  it('switches single chart in compact inspector mode without scrolling', async () => {
    mocks.get.mockImplementation(() => new Promise(() => {}))
    await renderTab('box-compact-load', true)
    expect(container.querySelector('.rounded-surface')).toBeTruthy()

    mocks.get.mockResolvedValue({ data: SAMPLE_ROWS })
    await renderTab('box-compact', true)
    await flush()

    const group = container.querySelector('[role="group"][aria-label="Metric chart"]')
    expect(group).toBeTruthy()
    expect(container.querySelector('[data-testid="area-cpu"]')).toBeTruthy()
    expect(container.querySelector('[data-testid="area-memPct"]')).toBeNull()

    const pick = (label: string) =>
      Array.from(group?.querySelectorAll('button') ?? []).find((b) => b.textContent?.includes(label))

    await act(async () => pick('Memory')?.click())
    expect(container.querySelector('[data-testid="area-memPct"]')).toBeTruthy()

    await act(async () => pick('Network')?.click())
    expect(container.querySelector('[data-testid="area-rx"]')).toBeTruthy()

    await act(async () => pick('Disk')?.click())
    expect(container.querySelector('[data-testid="area-diskPct"]')).toBeTruthy()
  })
})
