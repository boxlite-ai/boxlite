/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { OrganizationPlan, OrganizationWallet, Plan, WalletCreditDetail } from '@/billing-api'
import { AsciiButton, Metric, Panel, PanelNote, SectionTitle, SegmentedBar } from '@/components/ascii'
import { ScheduledChange, scheduledChange } from '@/components/billing/planChange'
import { ArrowRightIcon, Layers } from '@/components/ui/icon'
import { Spinner } from '@/components/ui/spinner'
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from '@/components/ui/table'
import { useKeepPlanMutation } from '@/hooks/mutations/useKeepPlanMutation'
import { useBillingWritePending } from '@/hooks/queries/billingQueries'
import { useUsagePricesQuery } from '@/hooks/queries/useUsagePricesQuery'
import { useIsMobile } from '@/hooks/use-mobile'
import { formatPriceCents } from '@/lib/box-price'
import { handleApiError } from '@/lib/error-handling'
import { formatAmount, formatPlanAmount } from '@/lib/utils'
import { differenceInCalendarDays, format, fromUnixTime } from 'date-fns'
import { toast } from 'sonner'
import { SubscriptionCancellationAction } from './SubscriptionCancellation'

const CREDIT_TYPES: Record<WalletCreditDetail['type'], string> = {
  planIncluded: 'Plan Included',
  granted: 'Granted',
  purchased: 'Purchased',
}

const usagePercent = new Intl.NumberFormat('en-US', { style: 'percent', maximumFractionDigits: 2 })

export function CycleOverview({
  wallet,
  organizationPlan: plan,
  catalogPlan,
  catalog = [],
  organizationId,
  onViewPlans,
  onViewWallet,
}: {
  wallet: OrganizationWallet
  organizationPlan?: OrganizationPlan | null
  catalogPlan?: Plan
  catalog?: Plan[]
  organizationId?: string
  onViewPlans?: () => void
  onViewWallet?: () => void
}) {
  const scheduled = scheduledChange({ plan, catalog })
  const activeTrial = plan?.trial?.conversionState === 'not_attempted' ? plan.trial : null
  const trialDaysLeft = activeTrial ? Math.max(0, differenceInCalendarDays(activeTrial.endsAt, new Date())) : null

  return (
    <section className="min-w-0 space-y-8 [overflow-wrap:anywhere]">
      <Panel className="divide-y divide-border">
        <div className="space-y-4 rounded-t-surface bg-secondary/60 p-4 sm:p-5">
          <div className="space-y-1">
            <h2 className="flex items-center gap-2 text-meta font-medium text-muted-foreground">
              <Layers aria-hidden="true" className="size-4 text-brand" />
              Subscribed Plan
            </h2>
            <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
              <span className="text-page font-semibold tracking-tight text-foreground">
                {plan?.planName ?? 'Pay as you go'}
              </span>
              {plan && catalogPlan?.priceMonthlyCents != null && (
                <span className="font-mono text-em tabular-nums text-muted-foreground">
                  {formatPlanAmount(catalogPlan.priceMonthlyCents)}/mo
                </span>
              )}
              {activeTrial && (
                <span className="rounded-inset bg-selection px-2 py-1 text-meta font-medium tabular-nums text-selection-foreground">
                  FREE TRIAL · {trialDaysLeft} {trialDaysLeft === 1 ? 'day' : 'days'} left
                </span>
              )}
              {plan && plan.status !== 'active' && (
                <span className="text-label uppercase tracking-[1px] text-muted-foreground">{plan.status}</span>
              )}
            </div>
            {plan ? <RenewalNote plan={plan} scheduled={scheduled} /> : <PaygNote />}
          </div>
          <div className="flex flex-wrap items-center justify-between gap-2">
            {onViewPlans && (
              <AsciiButton size="sm" onClick={onViewPlans}>
                View plans <ArrowRightIcon aria-hidden="true" />
              </AsciiButton>
            )}
            {plan && organizationId && (
              <div className="ml-auto flex min-w-0 flex-wrap items-center justify-end gap-2">
                {scheduled?.keepLabel && (
                  <KeepPlanButton scheduled={scheduled} organizationId={organizationId} planId={plan.planId} />
                )}
                <SubscriptionCancellationAction plan={plan} organizationId={organizationId} />
              </div>
            )}
          </div>
        </div>
        <div className="flex flex-wrap items-center justify-between gap-4 p-4 sm:p-5">
          <Metric label="Settled credit balance" value={formatAmount(wallet.balanceCents)} />
          {onViewWallet && (
            <AsciiButton size="sm" onClick={onViewWallet}>
              View wallet <ArrowRightIcon aria-hidden="true" />
            </AsciiButton>
          )}
        </div>
        <div className="grid divide-y divide-border md:grid-cols-3 md:divide-x md:divide-y-0">
          {Object.entries(CREDIT_TYPES).map(([type, label]) => (
            <CreditFigures
              key={type}
              label={`${label} Credits`}
              details={wallet.creditDetails?.filter((entry) => entry.type === type)}
              unlimited={type === 'planIncluded' && plan?.quotaRemainingCents === null}
            />
          ))}
        </div>
      </Panel>
      <section>
        <SectionTitle title="Credit detail" />
        <Panel className="overflow-hidden">
          {wallet.creditDetails?.length ? (
            <CreditDetailTable details={wallet.creditDetails} />
          ) : (
            <p className="p-5 text-body text-muted-foreground">
              {wallet.creditDetails ? 'No active credits.' : 'Credit details unavailable.'}
            </p>
          )}
        </Panel>
      </section>
    </section>
  )
}

function CreditFigures({
  label,
  details,
  unlimited,
}: {
  label: string
  details?: WalletCreditDetail[]
  unlimited: boolean
}) {
  let included = 0
  let remaining = 0
  let used = 0
  for (const entry of details ?? []) {
    included += entry.includeCreditCents
    remaining += entry.remainingCreditCents
    used += entry.consumedCreditCents
  }

  return (
    <div className="flex min-w-0 flex-col justify-between gap-3 p-4 sm:p-5">
      <Metric label={label} value={unlimited ? 'Unlimited' : details ? formatAmount(remaining) : '—'} />
      {details && !unlimited && (
        <div className="space-y-2">
          <SegmentedBar used={used} limit={included} segments={24} />
          <div className="flex flex-wrap justify-between gap-x-2 text-meta text-muted-foreground">
            <span>Credits used</span>
            <span className="font-mono tabular-nums">
              {formatAmount(used)} / {formatAmount(included)}
            </span>
          </div>
        </div>
      )}
    </div>
  )
}

function CreditDetailTable({ details }: { details: WalletCreditDetail[] }) {
  const isMobile = useIsMobile()
  const creditDate = (seconds: number) => format(fromUnixTime(seconds), isMobile ? 'yyyy-MM-dd' : 'MMM d, yyyy')

  return (
    <Table aria-label="Credit detail" className="whitespace-nowrap">
      <TableHeader>
        <TableRow className="bg-secondary hover:bg-secondary">
          <TableHead sticky="left" className="w-12">
            #
          </TableHead>
          <TableHead className="text-right">{isMobile ? 'Credits' : 'Credits received'}</TableHead>
          <TableHead>Credit type</TableHead>
          <TableHead className="md:w-1/4">Usage</TableHead>
          <TableHead>Granted on</TableHead>
          <TableHead>Expires on</TableHead>
        </TableRow>
      </TableHeader>
      <TableBody className="[&_tr]:h-12">
        {details.map(({ type, includeCreditCents, consumedCreditCents, grantedAt, expiresAt }, index) => (
          <TableRow key={index} className="bg-card hover:bg-card">
            <TableCell sticky="left" className="font-mono text-muted-foreground">
              {index + 1}
            </TableCell>
            <TableCell className="text-right font-mono tabular-nums">{formatAmount(includeCreditCents)}</TableCell>
            <TableCell>{CREDIT_TYPES[type]}</TableCell>
            <TableCell>
              <div className="flex items-center gap-2 md:min-w-40">
                {!isMobile && <SegmentedBar used={consumedCreditCents} limit={includeCreditCents} segments={16} />}
                <span className="text-right font-mono tabular-nums md:w-14">
                  {usagePercent.format(includeCreditCents > 0 ? consumedCreditCents / includeCreditCents : 0)}
                </span>
              </div>
            </TableCell>
            <TableCell>{creditDate(grantedAt)}</TableCell>
            <TableCell>{expiresAt == null ? 'Never' : creditDate(expiresAt)}</TableCell>
          </TableRow>
        ))}
      </TableBody>
    </Table>
  )
}

function RenewalNote({ plan, scheduled }: { plan: OrganizationPlan; scheduled: ScheduledChange | null }) {
  if (scheduled) return <PanelNote>{scheduled.text}</PanelNote>
  if (plan.status === 'canceled') return null
  const trial = plan.trial && plan.trial.conversionState !== 'succeeded' ? plan.trial : null
  return (
    <PanelNote>
      {trial ? 'Trial ends' : 'Renews'} {format(trial?.endsAt ?? plan.cycleTo, 'MMM d, yyyy')}
    </PanelNote>
  )
}

function PaygNote() {
  const { data: prices } = useUsagePricesQuery()
  const cpu = prices?.prices.find((price) => price.code === 'cpu')
  const fromRate = cpu ? ` — from ${formatPriceCents(cpu.unitPriceCents, 6)}/vCPU·hr` : ''
  return <PanelNote>Usage is charged to your wallet at the published rates{fromRate}.</PanelNote>
}

function KeepPlanButton({
  scheduled,
  organizationId,
  planId,
}: {
  scheduled: ScheduledChange
  organizationId: string
  planId: string
}) {
  const keepPlan = useKeepPlanMutation()
  const planWritePending = useBillingWritePending('plan', organizationId)

  const handleKeep = async () => {
    try {
      const checkoutUrl = await keepPlan.mutateAsync({ organizationId, planId, kind: scheduled.kind })
      if (checkoutUrl) {
        window.location.href = checkoutUrl
        return
      }
      toast.success(scheduled.keptLabel)
    } catch (error) {
      handleApiError(error, 'Failed to cancel the scheduled plan change')
    }
  }

  return (
    <AsciiButton
      size="sm"
      className="h-auto min-h-7 max-w-full whitespace-normal"
      disabled={keepPlan.isPending || planWritePending}
      onClick={handleKeep}
    >
      {keepPlan.isPending && <Spinner className="size-3.5" />}
      {scheduled.keepLabel}
    </AsciiButton>
  )
}
