import { expect, it } from 'vitest'
import { boxMetricSeries } from './boxMetricSeries'

it('plots zero, keeps missing CPU as a gap, and computes memory utilization', () => {
  const result = boxMetricSeries([
    { timestamp_ms: '1000', cpu_percent: null, memory_bytes: 20, memory_total_bytes: '80', rx_bytes_per_second: null },
    { timestamp_ms: 31000, cpu_percent: 0, memory_bytes: 0, memory_total_bytes: '0', rx_bytes_per_second: 50 },
  ])
  const values = (name: string) =>
    result.series.find((s) => s.metricName === 'boxlite.box.' + name)?.dataPoints.map((p) => p.value)
  expect(values('cpu.utilization')).toEqual([null, 0])
  expect(values('memory.utilization')).toEqual([25, null])
  expect(values('network.rx')).toEqual([null, 50])
  expect(values('network.tx')).toBeUndefined()
})
