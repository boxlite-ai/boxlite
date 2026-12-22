/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { OrganizationPlan, Plan } from '@/billing-api'
import { Metric, Panel, PanelNote, SectionTitle, SegmentedBar } from '@/components/ascii'
import { queuedChange } from '@/components/billing/planChange'
import { ResourceLoadingState } from '@/components/ResourceLayout'
import { useOwnerPlanQuery } from '@/hooks/queries/billingQueries'
import { usePlansQuery } from '@/hooks/queries/usePlansQuery'
import { useRunningBoxCountQuery } from '@/hooks/queries/useRunningBoxCountQuery'
import { planConcurrencyLimit } from '@/lib/plan-concurrency'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { formatAmount } from '@/lib/utils'
import { differenceInCalendarDays, format } from 'date-fns'

/**
 * What the card states about a cycle, as plain values — pure in
 * (plan, now) so the unlimited/canceled/downgrade branching is
 * testable without a DOM.
 */
export function cycleFacts(plan: OrganizationPlan, now: Date, catalog: Plan[] = []) {
  const activeTrial = plan.trial?.conversionState === 'not_attempted' ? plan.trial : null
  const periodFrom = activeTrial?.startedAt ?? plan.cycleFrom
  const periodTo = activeTrial?.endsAt ?? plan.cycleTo
  // Clamping to 0 swallowed "already over": a cycle whose roll date has
  // passed rendered a large `0` beside "ends in", which reads as "today".
  const rawDaysLeft = differenceInCalendarDays(periodTo, now)
  const daysLeft = Math.max(0, rawDaysLeft)
  const ended = rawDaysLeft < 0
  const rollDay = format(periodTo, 'MMM d')
  // Shared with the Overview panel: a scheduled cancellation outranks the
  // downgrade queued behind it, so this tab cannot promise a roll the other
  // tab says will never come.
  const queued = queuedChange(plan)
  // A plan id is not user-facing copy. Fall back to it only when the public
  // catalog cannot name the queued plan — a negotiated one never appears there.
  const queuedName =
    queued?.kind === 'downgrade' ? (catalog.find((entry) => entry.id === queued.planId)?.name ?? queued.planId) : null
  return {
    unlimited: plan.includedQuotaCents === null,
    trialActive: activeTrial !== null,
    daysLeft,
    ended,
    rollDay,
    window: `${format(periodFrom, 'MMM d')} – ${rollDay}`,
    note:
      plan.status === 'canceled'
        ? `Canceled — quota stays usable until ${rollDay}, then pay-as-you-go from the wallet`
        : queued?.kind === 'cancel'
          ? `Ends ${rollDay} — quota stays usable until the roll, then pay-as-you-go from the wallet`
          : queuedName
            ? `Downgrades to ${queuedName} when the cycle rolls on ${rollDay}`
            : null,
  }
}

/**
 * The current trial or billing cycle at a glance: quota remaining from the plan's
 * grant, the wallet that funds the overage, and when the current period ends. Every
 * number is the billing service's own — the plan block and the wallet — so
 * the meter here is the meter settlement charges by. Renders nothing when
 * the organization has no live plan: there is no cycle to show, and
 * inventing one was the old demo's job.
 */
export function ThisCycleCard() {
  const { data: plan, isLoading } = useOwnerPlanQuery()
  const { data: plans } = usePlansQuery()
  const { selectedOrganization } = useSelectedOrganization()

  // The ceiling is the catalog's, matched by plan id: a negotiated deal sits
  // on no public catalog entry at all. `null` means a deal with no stated
  // ceiling, which is not a ceiling of zero.
  const concurrencyLimit = planConcurrencyLimit(plan, plans)
  const { data: runningBoxes } = useRunningBoxCountQuery({
    organizationId: selectedOrganization?.id,
    enabled: Boolean(plan && concurrencyLimit != null),
  })

  if (isLoading) {
    return (
      <section>
        <SectionTitle title="This Cycle" />
        <Panel className="px-[22px] py-6">
          <ResourceLoadingState title="Loading billing cycle…" />
        </Panel>
      </section>
    )
  }
  if (!plan) return null

  const { unlimited, trialActive, daysLeft, ended, rollDay, window, note } = cycleFacts(plan, new Date(), plans ?? [])

  return (
    <section>
      <SectionTitle title="This Cycle" count={`${plan.planName} · ${window}`} />
      <Panel>
        <div className="flex flex-col gap-6 px-[22px] py-6 sm:flex-row sm:gap-14">
          <Metric
            label="Quota Remaining"
            value={formatAmount(plan.quotaRemainingCents ?? 0)}
            sub={unlimited ? 'unlimited quota' : `of ${formatAmount(plan.includedQuotaCents ?? 0)} included`}
          />
          {ended ? (
            <Metric
              label={trialActive ? 'Free trial' : 'Cycle'}
              value="Ended"
              sub={`${trialActive ? 'ended' : 'rolled'} ${rollDay}`}
            />
          ) : (
            <Metric
              label={trialActive ? 'Free trial ends in' : 'Cycle ends in'}
              value={String(daysLeft)}
              sub={daysLeft === 1 ? 'day' : 'days'}
            />
          )}
        </div>

        {!unlimited && (
          <div className="border-t border-border px-[22px] py-4">
            <div className="grid grid-cols-[1fr_auto] items-center gap-x-4 gap-y-2 font-mono text-meta max-sm:[&>:last-child]:col-span-2 sm:grid-cols-[100px_140px_1fr]">
              <span className="font-sans uppercase tracking-[0.5px] text-muted-foreground">Quota used</span>
              <span className="tabular-nums text-foreground">{formatAmount(plan.quotaConsumedCents)} used</span>
              <SegmentedBar used={plan.quotaConsumedCents} limit={plan.includedQuotaCents ?? 0} />
            </div>
            <PanelNote>Included in plan · resets each cycle · unused quota does not carry over</PanelNote>
          </div>
        )}

        {concurrencyLimit != null && runningBoxes != null && (
          <div className="border-t border-border px-[22px] py-4">
            <div className="grid grid-cols-[1fr_auto] items-center gap-x-4 gap-y-2 font-mono text-meta max-sm:[&>:last-child]:col-span-2 sm:grid-cols-[100px_140px_1fr]">
              <span className="font-sans uppercase tracking-[0.5px] text-muted-foreground">Concurrent boxes</span>
              <span className="tabular-nums text-foreground">
                {runningBoxes} / {concurrencyLimit}
              </span>
              <SegmentedBar used={runningBoxes} limit={concurrencyLimit} />
            </div>
            <PanelNote>Running now, against the plan&apos;s ceiling · not yet enforced</PanelNote>
          </div>
        )}

        {note && (
          <div className="border-t border-border px-[22px] py-4">
            <PanelNote>{note}</PanelNote>
          </div>
        )}
      </Panel>
    </section>
  )
}
