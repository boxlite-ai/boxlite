// @vitest-environment jsdom
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { AggregatedUsageChart } from './AggregatedUsageChart'

vi.mock('@number-flow/react', () => ({ default: ({ value }: { value: number }) => <span>{value}</span> }))

describe('DiskUnits', () => {
  it.each([
    [3599, 's'],
    [3600, 'h'],
  ] as const)('preserves GiB capitalization at %i seconds', (seconds, unit) => {
    const container = document.createElement('div')
    container.innerHTML = renderToStaticMarkup(
      <AggregatedUsageChart data={{ totalDiskGBSeconds: seconds, totalRAMGBSeconds: seconds }} isLoading={false} />,
    )
    const suffix = Array.from(container.querySelectorAll('span')).find((s) => s.textContent?.trim() === `GiB-${unit}`)
    expect(suffix).toBeDefined()
    expect(suffix?.closest('.uppercase')).toBeNull()
    expect(container.textContent).toContain(`GB-${unit}`)
  })
})
