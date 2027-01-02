/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

// Normalized Analytics responses used by the telemetry views.
export interface TraceSummary {
  traceId: string
  rootSpanName: string
  startTime: string
  endTime: string
  durationMs: number
  spanCount: number
  statusCode?: string
}

export interface TraceSpan {
  traceId: string
  spanId: string
  parentSpanId?: string
  spanName: string
  serviceName?: string
  layer?: string
  timestamp: string
  durationNs: number
  spanAttributes: Record<string, string>
  statusCode?: string
  statusMessage?: string
}

export interface MetricDataPoint {
  timestamp: string
  value: number | null
}

export interface MetricSeries {
  metricName: string
  dataPoints: MetricDataPoint[]
}

export interface MetricsResponse {
  series: MetricSeries[]
}

export interface PaginatedTraces {
  items: TraceSummary[]
  total: number
  page: number
  totalPages: number
}
