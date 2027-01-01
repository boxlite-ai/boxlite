/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { AsciiButton, Panel, PanelNote, SectionTitle } from '@/components/ascii'
import { PlanChangeNote, PlanComparison, planChangeSummary } from '@/components/billing/planChange'
import { ArrowLeft, RefreshCcw } from '@/components/ui/icon'
import { Button } from '@/components/ui/button'
import { ResourceErrorState, ResourceLoadingState } from '@/components/ResourceLayout'
import { Spinner } from '@/components/ui/spinner'
import { RoutePath } from '@/enums/RoutePath'
import { useDowngradePlanMutation } from '@/hooks/mutations/useDowngradePlanMutation'
import { useUpgradePlanMutation } from '@/hooks/mutations/useUpgradePlanMutation'
import {
  useBillingWritePending,
  useOwnerPlanQuery,
  useOwnerTrialEligibilityQuery,
  useOwnerWalletQuery,
} from '@/hooks/queries/billingQueries'
import { usePlansQuery } from '@/hooks/queries/usePlansQuery'
import { useConfig } from '@/hooks/useConfig'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { useLatestRequest } from '@/hooks/useLatestRequest'
import { handleApiError } from '@/lib/error-handling'
import { clearPendingPlanUpgrade } from '@/lib/pending-plan-upgrade'
import { readPaymentWarning, submitPlanPayment } from '@/lib/plan-payment'
import { trialDuration } from '@/lib/trial-offer'
import { formatAmount } from '@/lib/utils'
import { OrganizationUserRoleEnum } from '@boxlite-ai/api-client'
import { format } from 'date-fns'
import { useEffect, useLayoutEffect, useState } from 'react'
import { Navigate, useNavigate, useParams } from 'react-router-dom'
import { toast } from 'sonner'
import { usePageTitle } from '@/hooks/usePageTitle'

/**
 * The confirmation step for a plan switch. Reached from a plan card, but also
 * by deep link, reload and Back — so unlike the dialog it replaced, it has to
 * establish for itself that billing is available, that the viewer owns the
 * organization, and that `:planId` names a change worth making.
 */
function BillingPlanChange() {
  const { planId = '' } = useParams<{ planId: string }>()
  const navigate = useNavigate()
  const config = useConfig()
  const {
    selectedOrganization,
    organizationMembersStatus,
    refreshOrganizationMembers,
    authenticatedUserOrganizationMember,
  } = useSelectedOrganization()

  const planQuery = useOwnerPlanQuery()
  const walletQuery = useOwnerWalletQuery()
  const plansQuery = usePlansQuery()
  const eligibility = useOwnerTrialEligibilityQuery()
  const upgradePlan = useUpgradePlanMutation()
  const downgradePlan = useDowngradePlanMutation()
  const planWritePending = useBillingWritePending('plan', selectedOrganization?.id ?? '')
  const [submission, setSubmission] = useState<'idle' | 'confirming' | 'redirecting'>('idle')
  useEffect(() => {
    // Back from Stripe abandons this checkout, including when the browser
    // restores the confirmation page from its back/forward cache.
    function resetConfirmation(event: PageTransitionEvent) {
      if (event.persisted) {
        clearPendingPlanUpgrade()
        setSubmission('idle')
      }
    }
    clearPendingPlanUpgrade()
    window.addEventListener('pageshow', resetConfirmation)
    return () => window.removeEventListener('pageshow', resetConfirmation)
  }, [])

  const userId = authenticatedUserOrganizationMember?.userId
  const isOwner = authenticatedUserOrganizationMember?.role === OrganizationUserRoleEnum.OWNER
  const startCheckout = useLatestRequest()
  useLayoutEffect(() => {
    startCheckout()
    setSubmission('idle')
  }, [startCheckout, selectedOrganization?.id, userId, planId, organizationMembersStatus, isOwner])

  if (!config.billingApiUrl) {
    return <Navigate to={RoutePath.BILLING} replace />
  }
  if (organizationMembersStatus === 'error') {
    return (
      <PlanChangeShell>
        <ResourceErrorState
          title="Couldn’t verify your organization role"
          onRetry={() => void refreshOrganizationMembers().catch(() => undefined)}
        />
      </PlanChangeShell>
    )
  }
  if (!selectedOrganization || organizationMembersStatus !== 'ready') {
    return (
      <PlanChangeShell>
        <ResourceLoadingState title="Loading plan details…" />
      </PlanChangeShell>
    )
  }
  if (!isOwner || !userId) {
    return (
      <PlanChangeShell>
        <Notice title="Plan changes are owner-only">
          Ask an owner of {selectedOrganization.name} to change the subscription.
        </Notice>
      </PlanChangeShell>
    )
  }
  const organizationId = selectedOrganization.id
  if (submission === 'idle' && readPaymentWarning({ userId, organizationId })) {
    return <Navigate to={RoutePath.BILLING} replace />
  }

  const isError = planQuery.isError || plansQuery.isError || walletQuery.isError
  if (isError) {
    return (
      <PlanChangeShell>
        <Panel className="flex flex-col items-center gap-3 px-[22px] py-10">
          <span className="font-sans text-body text-foreground">Oops, something went wrong</span>
          <span className="font-sans text-meta text-muted-foreground">There was an error loading billing data.</span>
          <Button
            variant="outline"
            className="mt-1 font-sans text-meta"
            onClick={() => {
              planQuery.refetch()
              plansQuery.refetch()
              walletQuery.refetch()
            }}
          >
            <RefreshCcw className="mr-2 size-4" />
            Retry
          </Button>
        </Panel>
      </PlanChangeShell>
    )
  }

  // A confirmation that briefly states the wrong price is worse than one that
  // states nothing, so nothing renders until both the catalog and the live plan
  // have actually landed — no zero-value fallbacks.
  if (
    !plansQuery.isSuccess ||
    !planQuery.isSuccess ||
    planQuery.isPlaceholderData ||
    !walletQuery.isSuccess ||
    walletQuery.isPlaceholderData
  ) {
    return (
      <PlanChangeShell>
        <ResourceLoadingState title="Loading plan details…" />
      </PlanChangeShell>
    )
  }

  const summary = planChangeSummary({
    planId,
    catalog: plansQuery.data,
    plan: planQuery.data,
    wallet: walletQuery.data,
  })
  // An unknown plan id, or one the viewer already has, has no confirmation to
  // show. `replace` keeps Back from bouncing straight back into the redirect.
  if (summary.blocked?.redirect) {
    return <Navigate to={RoutePath.BILLING} replace />
  }
  if (summary.blocked?.kind === 'converting') {
    return (
      <PlanChangeShell>
        <Notice title="Plan change unavailable">{summary.blocked.text}</Notice>
      </PlanChangeShell>
    )
  }
  const firstPurchase = summary.direction === 'subscribe' && !!summary.target?.priceMonthlyCents
  if (firstPurchase && eligibility.isError) {
    return (
      <PlanChangeShell>
        <ResourceErrorState title="Could not check trial eligibility" onRetry={() => void eligibility.refetch()} />
      </PlanChangeShell>
    )
  }
  if (firstPurchase && (eligibility.isFetching || !eligibility.isSuccess)) {
    return (
      <PlanChangeShell>
        <ResourceLoadingState title="Checking trial eligibility…" />
      </PlanChangeShell>
    )
  }

  const pending = submission !== 'idle' || planWritePending
  const deferred = summary.action === 'downgrade' && !summary.trialSwitch
  const rollDay = planQuery.data ? format(planQuery.data.cycleTo, 'MMM d, yyyy') : 'the next billing cycle'

  const handleConfirm = async () => {
    if (pending) return
    const isCurrent = startCheckout()
    setSubmission('confirming')
    try {
      const [fresh, wallet] = await Promise.all([
        planQuery.refetch({ throwOnError: true }),
        walletQuery.refetch({ throwOnError: true }),
      ])
      if (!isCurrent()) return
      const plan = planQuery.data
      if (
        plan?.planId !== fresh.data?.planId ||
        plan?.status !== fresh.data?.status ||
        plan?.pendingPlanId !== fresh.data?.pendingPlanId ||
        plan?.cancelAtPeriodEnd !== fresh.data?.cancelAtPeriodEnd ||
        plan?.cycleTo.getTime() !== fresh.data?.cycleTo.getTime() ||
        plan?.trial?.conversionState !== fresh.data?.trial?.conversionState ||
        plan?.trial?.endsAt.getTime() !== fresh.data?.trial?.endsAt.getTime() ||
        walletQuery.data.creditCardConnected !== wallet.data?.creditCardConnected
      ) {
        setSubmission('idle')
        toast.info('Your billing details changed. Review them before confirming.')
        return
      }
      const source =
        plan && plan.status !== 'canceled'
          ? {
              planId: plan.planId,
              pendingPlanId: plan.pendingPlanId,
              cancelAtPeriodEnd: plan.cancelAtPeriodEnd,
              cycleEnd: plan.cycleTo.getTime(),
              trialEnd: summary.trialSwitch ? plan.trial?.endsAt.getTime() : undefined,
              action: summary.action,
            }
          : undefined
      const mutation = summary.action === 'upgrade' ? upgradePlan : downgradePlan
      const submit = () => mutation.mutateAsync({ organizationId, planId })
      const checkoutUrl = deferred
        ? await submit()
        : await submitPlanPayment(
            { userId, organizationId, planId, source },
            wallet.data?.creditCardConnected === false,
            submit,
            isCurrent,
          )
      if (!isCurrent()) return
      if (checkoutUrl) {
        setSubmission('redirecting')
        window.location.href = checkoutUrl
        return
      }
      toast.success(
        deferred ? `${summary.target?.name ?? 'Your new plan'} starts ${rollDay}` : 'Plan changed successfully',
      )
      // `replace` so Back does not return to a confirmation for a plan the
      // organization now holds.
      navigate(RoutePath.BILLING, { replace: true })
    } catch (error) {
      if (!isCurrent()) return
      setSubmission('idle')
      if (!readPaymentWarning({ userId, organizationId }))
        handleApiError(error, `Failed to ${summary.action} organization plan`)
    }
  }

  return (
    <PlanChangeShell title={summary.title}>
      <div className="flex flex-col gap-6">
        <section>
          <SectionTitle title={summary.target?.name ?? planId} />
          <Panel className="px-[22px] py-2">
            {summary.comparisons.map((comparison) => (
              <ComparisonRow
                key={comparison.label}
                comparison={comparison}
                showCurrent={summary.direction !== 'subscribe'}
              />
            ))}
          </Panel>
          {summary.direction === 'subscribe' && summary.target?.priceMonthlyCents ? (
            <SubscriptionTerms
              plan={{ name: summary.target.name, priceMonthlyCents: summary.target.priceMonthlyCents }}
              effect={summary.effect}
              duration={trialDuration(eligibility.data?.find((offer) => offer.name === summary.target?.name))}
            />
          ) : (
            <PanelNote>{summary.effect}</PanelNote>
          )}
          {!deferred && walletQuery.data?.creditCardConnected === false && (
            <PanelNote>
              After you verify your card, we’ll continue your subscription to {summary.target?.name ?? planId}{' '}
              automatically.
            </PanelNote>
          )}
        </section>

        {(summary.quotaNote || summary.walletNote || summary.caveats.length > 0) && (
          <section className="flex flex-col gap-2">
            {summary.caveats.map((caveat) => (
              <NoteLine key={caveat.text} note={caveat} />
            ))}
            {summary.quotaNote && <NoteLine note={{ tone: 'info', text: summary.quotaNote }} />}
            {summary.walletNote && <NoteLine note={{ tone: 'info', text: summary.walletNote }} />}
          </section>
        )}

        {summary.blocked?.kind === 'already-queued' ? (
          <Notice title="Already scheduled">{summary.blocked.text}</Notice>
        ) : (
          <div className="flex items-center gap-3">
            <AsciiButton
              variant="primary"
              disabled={pending}
              data-console-action="confirm_plan_change"
              onClick={handleConfirm}
              className="inline-flex items-center gap-2"
            >
              {pending && <Spinner className="size-3.5" />}
              {submission === 'redirecting' ? 'Redirecting to Stripe…' : summary.confirmLabel}
            </AsciiButton>
            {/* Cancelling mid-request would leave the user unsure whether the
                change went through, so it waits with the confirm button. */}
            <AsciiButton disabled={pending} onClick={() => navigate(RoutePath.BILLING)}>
              Cancel
            </AsciiButton>
          </div>
        )}
      </div>
    </PlanChangeShell>
  )
}

/** States the trial and first charge when the owner is eligible; otherwise the plain effect. */
function SubscriptionTerms({
  plan,
  effect,
  duration,
}: {
  plan: { name: string; priceMonthlyCents: number }
  effect: React.ReactNode
  duration?: string
}) {
  if (!duration) return <PanelNote>{effect}</PanelNote>
  const amount = formatAmount(plan.priceMonthlyCents)
  return (
    <PanelNote>
      If you qualify at activation, you pay $0 in subscription fees for {duration.toLowerCase()}. You’ll pay {amount}{' '}
      when the trial ends, or {amount} at activation if a trial does not apply. The subscription renews monthly at{' '}
      {amount}. Cancel in Billing before the trial ends to avoid the first subscription fee.
    </PanelNote>
  )
}

function PlanChangeShell({ title = 'Change plan', children }: { title?: string; children: React.ReactNode }) {
  usePageTitle(title)
  const navigate = useNavigate()
  const backLabel = 'Back to Billing'

  return (
    <div className="page-container">
      <div className="flex flex-col gap-6 py-6">
        <div className="flex items-center gap-3">
          <Button
            variant="ghost"
            size="icon-sm"
            className="shrink-0"
            aria-label={backLabel}
            title={backLabel}
            onClick={() => navigate(RoutePath.BILLING)}
          >
            <ArrowLeft className="size-4" />
          </Button>
          <h1 className="font-display text-page font-semibold leading-none tracking-tight">{title}</h1>
        </div>
        {children}
      </div>
    </div>
  )
}

function ComparisonRow({ comparison, showCurrent }: { comparison: PlanComparison; showCurrent: boolean }) {
  return (
    <div className="flex items-baseline justify-between gap-3 border-b border-border/40 py-3 font-sans text-meta last:border-b-0">
      <span className="uppercase tracking-[0.5px] text-muted-foreground">{comparison.label}</span>
      <span className="flex items-baseline gap-2 font-mono tabular-nums">
        {showCurrent && (
          <span className="text-muted-foreground line-through decoration-muted-foreground/40">{comparison.from}</span>
        )}
        {showCurrent && <span className="text-muted-foreground">→</span>}
        <span className="font-semibold text-foreground">{comparison.to}</span>
      </span>
    </div>
  )
}

function NoteLine({ note }: { note: PlanChangeNote }) {
  return (
    <p
      className={`font-sans text-meta leading-relaxed ${
        note.tone === 'warn' ? 'text-warning' : 'text-muted-foreground'
      }`}
    >
      {note.text}
    </p>
  )
}

function Notice({ title, children }: { title: string; children: React.ReactNode }) {
  return (
    <Panel className="flex flex-col gap-2 px-[22px] py-6">
      <span className="font-sans text-body text-foreground">{title}</span>
      <span className="font-sans text-meta leading-relaxed text-muted-foreground">{children}</span>
    </Panel>
  )
}

export default BillingPlanChange
