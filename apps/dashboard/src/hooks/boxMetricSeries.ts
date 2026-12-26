// SPDX-License-Identifier: AGPL-3.0-only
import type { MetricsResponse } from '@/types/telemetry'

// ClickHouse JSON serializes UInt64 columns as decimal strings.
export type HistoryRow = Record<string, string | number | null> & { timestamp_ms: string | number }

function number(value: string | number | null) {
  return value == null ? null : Number(value)
}
function percent(used: number | null, total: number | null) {
  return used == null || !total ? null : (100 * used) / total
}
export function boxMetricSeries(rows: HistoryRow[]): MetricsResponse {
  const metrics: Record<string, (r: HistoryRow) => number | null> = {
    'cpu.utilization': (r) => number(r.cpu_percent),
    'cpu.peak': (r) => number(r.peak_cpu_percent),
    'memory.usage': (r) => number(r.memory_bytes),
    'memory.peak': (r) => number(r.peak_memory_bytes),
    'memory.limit': (r) => number(r.memory_total_bytes),
    'memory.utilization': (r) => percent(number(r.memory_bytes), number(r.memory_total_bytes)),
    'filesystem.usage': (r) => number(r.disk_used_bytes),
    'filesystem.total': (r) => number(r.disk_total_bytes),
    'filesystem.utilization': (r) => percent(number(r.disk_used_bytes), number(r.disk_total_bytes)),
    'network.rx': (r) => number(r.rx_bytes_per_second),
    'network.tx': (r) => number(r.tx_bytes_per_second),
  }
  return {
    series: Object.entries(metrics)
      .map(([key, read]) => ({
        metricName: 'boxlite.box.' + key,
        dataPoints: rows.map((row) => ({
          timestamp: new Date(Number(row.timestamp_ms)).toISOString(),
          value: read(row),
        })),
      }))
      .filter((s) => s.dataPoints.some((p) => p.value !== null)),
  }
}
