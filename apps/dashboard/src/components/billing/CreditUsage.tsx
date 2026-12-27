/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { SegmentedBar } from '@/components/ascii'
import { formatAmount } from '@/lib/utils'

export function CreditUsage({ grantedCents, remainingCents }: { grantedCents: number; remainingCents: number }) {
  const used = Math.max(0, grantedCents - remainingCents)
  return (
    <div className="flex flex-wrap items-center gap-x-3 gap-y-2 text-meta [&>:last-child]:min-w-[160px]">
      <span className="text-muted-foreground">Credits used</span>
      <span className="font-mono tabular-nums">
        {formatAmount(used)} / {formatAmount(grantedCents)}
      </span>
      <SegmentedBar used={used} limit={grantedCents} />
    </div>
  )
}
