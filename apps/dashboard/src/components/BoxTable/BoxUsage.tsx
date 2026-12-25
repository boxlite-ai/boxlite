/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { useId } from 'react'
import { type Box, BoxState } from '@boxlite-ai/api-client'
import { useBoxMetrics } from '@/hooks/useBoxMetrics'
import type { MetricSeries } from '@/types/telemetry'

const cpu = 'boxlite.box.cpu.utilization'
const memory = 'boxlite.box.memory.utilization'

function Metric({ label, capacity, series }: { label: string; capacity: string; series: MetricSeries }) {
  const gradient = useId()
  const points = series.dataPoints
    .filter((p): p is { timestamp: string; value: number } => p.value != null)
    .sort((a, b) => Date.parse(a.timestamp) - Date.parse(b.timestamp))
  if (!points.length) return null
  const last = points[points.length - 1]
  const start = Date.parse(last.timestamp) - 3600000
  const path = points
    .map(
      ({ value, timestamp }, i) =>
        `${i ? 'L' : 'M'}${(Date.parse(timestamp) - start) / 36000} ${38 - Math.max(0, Math.min(100, value)) * 0.38}`,
    )
    .join(' ')
  const left = (Date.parse(points[0].timestamp) - start) / 36000
  return (
    <div className="box-metric" title={new Date(last.timestamp).toLocaleString()}>
      <div className="text-meta font-semibold">{label}</div>
      <div className="flex flex-wrap items-center gap-x-2">
        <strong>{Math.round(last.value)}%</strong> of {capacity}
      </div>
      {points.length > 1 && (
        <svg viewBox="0 0 100 38" preserveAspectRatio="none" aria-hidden="true">
          <defs>
            <linearGradient id={gradient} x1="0" y1="0" x2="0" y2="1">
              <stop stopColor="currentColor" stopOpacity=".20" />
              <stop offset="1" stopColor="currentColor" stopOpacity=".02" />
            </linearGradient>
          </defs>
          <path d={`${path} L100 38 L${left} 38 Z`} fill={`url(#${gradient})`} />
          <path
            d={path}
            fill="none"
            stroke="currentColor"
            strokeWidth="1.4"
            vectorEffect="non-scaling-stroke"
            strokeLinejoin="round"
          />
        </svg>
      )}
    </div>
  )
}

export function BoxUsage({ box, onOpenMetrics }: { box: Box; onOpenMetrics?: () => void }) {
  const running = box.state === BoxState.STARTED
  const metrics = useBoxMetrics(
    running ? box.id : undefined,
    { lastHour: true, metricNames: [cpu, memory] },
    { refetchInterval: 60000, retry: false },
  )
  const series = metrics.data?.series
  const cores = series?.find((item) => item.metricName === cpu)
  const ram = series?.find((item) => item.metricName === memory)
  if (!running || !cores?.dataPoints.length || !ram?.dataPoints.length || metrics.isError)
    return (
      <>
        <h3>Allocated resources</h3>
        <dl>
          <dt>CPU</dt>
          <dd>{box.cpu} vCPU</dd>
          <dt>Memory</dt>
          <dd>{box.memory} GiB</dd>
        </dl>
      </>
    )
  return (
    <>
      <div className="flex items-center justify-between">
        <h3>Usage</h3>
        <span className="text-meta text-muted-foreground">Last hour</span>
      </div>
      <div
        className={onOpenMetrics ? 'box-metrics cursor-pointer' : 'box-metrics'}
        data-chart="box-usage"
        onClick={onOpenMetrics}
      >
        <Metric label="CPU" capacity={`${box.cpu} vCPU`} series={cores} />
        <Metric label="Memory" capacity={`${box.memory} GiB`} series={ram} />
      </div>
    </>
  )
}
