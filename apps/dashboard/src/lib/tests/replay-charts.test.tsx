// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { type Box, BoxState } from '@boxlite-ai/api-client'
import { EventType, record, type eventWithTime } from 'posthog-js/rrweb'
import { flushSync } from 'react-dom'
import { createRoot } from 'react-dom/client'
import { renderToStaticMarkup } from 'react-dom/server'
import { assert, expect, it, vi } from 'vitest'
import { BoxUsage } from '@/components/BoxTable/BoxUsage'
import { ChartContainer } from '@/components/ui/chart'
import { ArrowRightIcon } from '@/components/ui/icon'
import { recordingOptions } from '../console-recording'

const metrics = vi.hoisted(() => vi.fn())
vi.mock('@/hooks/useBoxMetrics', () => ({ useBoxMetrics: metrics }))

it('blocks the shared chart container from session replay', () => {
  const host = document.createElement('div')
  host.innerHTML = renderToStaticMarkup(
    <ChartContainer config={{}}>
      <svg />
    </ChartContainer>,
  )
  const selector = recordingOptions.session_recording?.blockSelector
  assert(selector)
  expect(host.firstElementChild?.matches(selector)).toBe(true)
})

it('keeps usage paths out of replay snapshots and updates while preserving icons', async () => {
  const host = document.body.appendChild(document.createElement('div'))
  const root = createRoot(host)
  const box = { id: 'running', state: BoxState.STARTED, cpu: 2, memory: 4 } as Box
  function renderUsage(cpu: number, memory: number) {
    const series = (metric: string, value: number) => ({
      metricName: `boxlite.box.${metric}.utilization`,
      dataPoints: [
        { timestamp: '2026-01-01T10:00:00Z', value: 12 },
        { timestamp: '2026-01-01T10:30:00Z', value },
      ],
    })
    metrics.mockReturnValue({ data: { series: [series('cpu', cpu), series('memory', memory)] } })
    flushSync(() =>
      root.render(
        <>
          <ArrowRightIcon />
          <BoxUsage box={box} />
        </>,
      ),
    )
    const paths = Array.from(host.querySelectorAll('.box-metrics path[d]'), (node) => node.getAttribute('d') ?? '')
    expect(paths).toHaveLength(4)
    return paths
  }

  const initial = renderUsage(23, 67)
  const icon = host.querySelector('svg path[d]')
  assert(icon)
  const events: eventWithTime[] = []
  const stop = record({ ...recordingOptions.session_recording, emit: (event: eventWithTime) => events.push(event) })
  try {
    const snapshot = JSON.stringify(events.find((event) => event.type === EventType.FullSnapshot))
    expect(snapshot).toContain(icon.getAttribute('d'))
    const updated = renderUsage(42, 81)
    expect(updated).not.toEqual(initial)
    icon.setAttribute('stroke-width', '2.25')
    await vi.waitFor(() => {
      const updates = events.filter((event) => event.type === EventType.IncrementalSnapshot)
      expect(JSON.stringify(updates)).toContain('"stroke-width":"2.25"')
    })
    const replay = JSON.stringify(events)
    expect([...initial, ...updated].filter((path) => replay.includes(path))).toEqual([])
  } finally {
    stop?.()
    root.unmount()
    host.remove()
  }
})
