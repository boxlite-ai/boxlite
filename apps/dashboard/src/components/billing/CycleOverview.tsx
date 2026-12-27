/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { OrganizationPlan, OrganizationWallet, Plan } from '@/billing-api'
import { AsciiButton, Metric, Panel, PanelNote, SegmentedBar } from '@/components/ascii'
import { ScheduledChange, scheduledChange } from '@/components/billing/planChange'
import { ArrowRightIcon, Layers } from '@/components/ui/icon'
import { Spinner } from '@/components/ui/spinner'
import { useKeepPlanMutation } from '@/hooks/mutations/useKeepPlanMutation'
import { useUsagePricesQuery } from '@/hooks/queries/useUsagePricesQuery'
import { formatPriceCents } from '@/lib/box-price'
import { handleApiError } from '@/lib/error-handling'
import { formatAmount, formatWholeDollars } from '@/lib/utils'
import { differenceInCalendarDays } from 'date-fns'
import { toast } from 'sonner'
import { CreditUsage } from './CreditUsage'
import { SubscriptionCancellationAction } from './SubscriptionCancellation'

/**
 * How this organization is being billed right now, and the figures that follow
 * from it.
 *
 * Three modes, because "no subscription" is not one state. An account on free
 * credits and an account paying its own way both lack a plan, but they are
 * reading for different numbers — how much of the grant is left, versus what
 * the wallet is funding. Rendering both as the word "No plan" told neither of
 * them anything, and labelled the panel "Active plan" while saying there wasn't
 * one.
 */
export type BillingMode =
  | { kind: 'plan'; plan: OrganizationPlan }
  /** No subscription, still spending a grant. Credit is what they watch. */
  | { kind: 'free-trial'; grantedCents: number; remainingCents: number }
  /** No subscription and no grant: usage is charged to the wallet, per hour. */
  | { kind: 'payg' }

const TITLE: Record<BillingMode['kind'], string> = {
  plan: 'Active Plan',
  'free-trial': 'Free Credits',
  payg: 'Payment model',
}

/**
 * A grant that was never issued is not a free trial — `creditGrantedCents` is
 * absent (Commerce does not track one) or zero (tracked, none given). Both read
 * as pay-as-you-go, which is what the account actually is until the grant lands.
 */
export function billingMode(
  wallet: Pick<OrganizationWallet, 'creditGrantedCents' | 'creditRemainingCents'>,
  plan?: OrganizationPlan | null,
): BillingMode {
  if (plan) {
    return { kind: 'plan', plan }
  }
  const grantedCents = wallet.creditGrantedCents ?? 0
  if (grantedCents > 0) {
    return { kind: 'free-trial', grantedCents, remainingCents: wallet.creditRemainingCents ?? 0 }
  }
  return { kind: 'payg' }
}

/** Selects subscription, trial-credit or pay-as-you-go figures without changing their billing semantics. */
export function CycleOverview({
  wallet,
  organizationPlan,
  catalogPlan,
  catalog = [],
  organizationId,
  plansAnchorId,
  onViewPlans,
  onViewWallet,
}: {
  wallet: OrganizationWallet
  organizationPlan?: OrganizationPlan | null
  catalogPlan?: Plan
  /** The whole catalog, so a queued plan can be named rather than shown as an id. */
  catalog?: Plan[]
  organizationId?: string
  plansAnchorId?: string
  onViewPlans?: () => void
  onViewWallet?: () => void
}) {
  const mode = billingMode(wallet, organizationPlan)
  const scheduled = scheduledChange({ plan: organizationPlan, catalog })
  const activeTrial =
    mode.kind === 'plan' && mode.plan.trial?.conversionState === 'not_attempted' ? mode.plan.trial : null
  const trialDaysLeft = activeTrial ? Math.max(0, differenceInCalendarDays(activeTrial.endsAt, new Date())) : null

  return (
    <section className="[overflow-wrap:anywhere]">
      <Panel>
        <div className="grid lg:grid-cols-[minmax(0,1fr)_minmax(0,2fr)]">
          <div className="flex flex-col items-start justify-between gap-2 bg-secondary/60 p-5 max-lg:rounded-t-surface lg:rounded-tl-surface">
            <h2 className="flex items-center gap-2 text-meta font-medium text-muted-foreground">
              <Layers aria-hidden="true" className="size-4 text-brand" />
              {TITLE[mode.kind]}
            </h2>
            <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
              <span className="text-page font-semibold tracking-tight text-foreground">
                {mode.kind === 'plan'
                  ? mode.plan.planName
                  : mode.kind === 'free-trial'
                    ? 'Free trial'
                    : 'Pay as you go'}
              </span>
              {mode.kind === 'plan' && catalogPlan?.priceMonthlyCents != null && (
                <span className="font-mono text-em tabular-nums text-muted-foreground">
                  {formatWholeDollars(catalogPlan.priceMonthlyCents)}/mo
                </span>
              )}
              {activeTrial && (
                <span className="rounded-inset bg-selection px-2 py-1 text-meta font-medium tabular-nums text-selection-foreground">
                  FREE TRIAL · {trialDaysLeft} {trialDaysLeft === 1 ? 'day' : 'days'} left
                </span>
              )}
              {mode.kind === 'plan' && mode.plan.status.toLowerCase() !== 'active' && (
                <span className="border border-border px-2 py-0.5 font-sans text-label uppercase tracking-[1px] text-muted-foreground">
                  {mode.plan.status}
                </span>
              )}
              {mode.kind !== 'plan' && <span className="text-meta text-muted-foreground">no subscription</span>}
            </div>
            {onViewPlans && (
              <AsciiButton size="sm" onClick={onViewPlans}>
                View plans <ArrowRightIcon aria-hidden="true" />
              </AsciiButton>
            )}
          </div>

          <div className="grid border-t border-border sm:grid-cols-2 lg:border-l lg:border-t-0">
            {mode.kind === 'plan' ? (
              <PlanFigures plan={mode.plan} />
            ) : mode.kind === 'free-trial' ? (
              <div className="p-5">
                <Metric
                  label="Free credits left"
                  value={formatAmount(mode.remainingCents)}
                  sub={`of ${formatAmount(mode.grantedCents)} granted`}
                />
              </div>
            ) : (
              <PaygFigures wallet={wallet} />
            )}
            <div className="flex flex-col items-start justify-between gap-2 border-t border-border p-5 sm:border-l sm:border-t-0">
              <Metric label="Wallet balance" value={formatAmount(wallet.ongoingBalanceCents)} />
              {onViewWallet && (
                <AsciiButton size="sm" onClick={onViewWallet}>
                  View wallet <ArrowRightIcon aria-hidden="true" />
                </AsciiButton>
              )}
            </div>
          </div>
          {mode.kind === 'free-trial' && (
            <div className="border-t border-border px-5 py-4 lg:col-span-2">
              <CreditUsage grantedCents={mode.grantedCents} remainingCents={mode.remainingCents} />
            </div>
          )}
        </div>
        {mode.kind !== 'plan' && <UnsubscribedNote mode={mode} plansAnchorId={plansAnchorId} />}
        {scheduled && organizationPlan && (
          <ScheduledChangeNote scheduled={scheduled} organizationId={organizationId} planId={organizationPlan.planId} />
        )}
        {organizationPlan && organizationId && (
          <SubscriptionCancellationAction plan={organizationPlan} organizationId={organizationId} />
        )}
      </Panel>
    </section>
  )
}

/**
 * States what is already queued against this cycle, and offers the way out.
 *
 * Deliberately asymmetric with the plan-change confirmation page: committing a
 * downgrade costs capacity and gets a full page, while keeping the plan you
 * already have restores the status quo, changes nothing today, and can be
 * re-queued from the grid at no cost. So this one commits on a single click.
 */
function ScheduledChangeNote({
  scheduled,
  organizationId,
  planId,
}: {
  scheduled: ScheduledChange
  /** Absent while the organization is still resolving — the note still states what is queued. */
  organizationId?: string
  planId: string
}) {
  const keepPlan = useKeepPlanMutation()

  const handleKeep = async () => {
    if (!organizationId) {
      return
    }
    try {
      const checkoutUrl = await keepPlan.mutateAsync({ organizationId, planId, kind: scheduled.kind })
      if (checkoutUrl) {
        // A stale cancellation can cross its boundary before this click. Commerce
        // then treats keeping the old plan as a fresh subscribe with Checkout.
        window.location.href = checkoutUrl
        return
      }
      toast.success(scheduled.keptLabel)
    } catch (error) {
      handleApiError(error, 'Failed to cancel the scheduled plan change')
    }
  }

  return (
    <div className="flex flex-wrap items-center justify-between gap-3 border-t border-border px-[22px] py-4">
      <PanelNote>{scheduled.text}</PanelNote>
      {organizationId && scheduled.keepLabel && (
        <AsciiButton
          disabled={keepPlan.isPending}
          onClick={handleKeep}
          className="inline-flex shrink-0 items-center gap-2"
        >
          {keepPlan.isPending && <Spinner className="size-3.5" />}
          {scheduled.keepLabel}
        </AsciiButton>
      )}
    </div>
  )
}

function PlanFigures({ plan }: { plan: OrganizationPlan }) {
  const limit = plan.includedQuotaCents
  return (
    <div className="flex flex-col justify-between gap-2 p-5">
      <Metric
        label="Quota remaining"
        value={plan.quotaRemainingCents === null ? 'Unlimited' : formatAmount(plan.quotaRemainingCents)}
      />
      <div className="space-y-2">
        {limit !== null && limit > 0 && <SegmentedBar used={plan.quotaConsumedCents} limit={limit} segments={24} />}
        <div className="flex flex-wrap justify-between gap-x-2 text-meta text-muted-foreground">
          <span>Quota consumed</span>
          <span className="font-mono tabular-nums">
            {formatAmount(plan.quotaConsumedCents)}
            {limit !== null && ` / ${formatAmount(limit)}`}
          </span>
        </div>
      </div>
    </div>
  )
}

function PaygFigures({ wallet }: { wallet: OrganizationWallet }) {
  // Commerce's ongoing balance is the wallet minus usage it has metered but not
  // yet invoiced, so the gap is exactly what this period has drawn. Naming it
  // "this month" would be a guess: without a subscription there is no cycle.
  const uninvoicedCents = Math.max(0, wallet.balanceCents - wallet.ongoingBalanceCents)
  return (
    <div className="p-5">
      <Metric label="Uninvoiced usage" value={formatAmount(uninvoicedCents)} sub="Already deducted from the wallet" />
    </div>
  )
}

/** Says what happens next, and points at the grid that changes it. */
function UnsubscribedNote({
  mode,
  plansAnchorId,
}: {
  mode: Extract<BillingMode, { kind: 'free-trial' | 'payg' }>
  plansAnchorId?: string
}) {
  const { data: prices } = useUsagePricesQuery()
  const cpu = prices?.prices.find((price) => price.code === 'cpu')
  const fromRate = cpu ? ` — from ${formatPriceCents(cpu.unitPriceCents, 6)}/vCPU·hr` : ''
  const howItIsCharged =
    mode.kind === 'free-trial'
      ? 'Usage draws on your free credits first, then on the wallet.'
      : `Usage is charged to your wallet at the published rates${fromRate}.`

  return (
    <div className="border-t border-border px-[22px] py-4">
      <PanelNote>
        {howItIsCharged}
        {plansAnchorId && (
          <>
            {' '}
            <a href={`#${plansAnchorId}`} className="text-foreground underline underline-offset-2">
              Compare plans ↓
            </a>
          </>
        )}
      </PanelNote>
    </div>
  )
}
