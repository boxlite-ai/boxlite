/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Logo } from '@/assets/Logo'
import { AsciiButton, Panel } from '@/components/ascii'
import { type PlanChangeNote, type PlanChangeSummary, planChangeSummary } from '@/components/billing/planChange'
import { ArrowLeft, Building2, Calendar, RefreshCcw, Wallet } from '@/components/ui/icon'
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
import { formatUsageMultiple, subscriptionValue } from '@/lib/subscription-value'
import { formatAmount, formatPlanAmount } from '@/lib/utils'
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

  const target = summary.target
  return (
    <PlanChangeShell title={summary.title} organization={selectedOrganization.name}>
      <Panel className="flex flex-wrap overflow-hidden text-body [overflow-wrap:anywhere]">
        <PlanDetails summary={summary} current={planQuery.data?.planName} pending={pending} />
        <section className="flex min-w-0 flex-[1_1_21rem] flex-col gap-4 bg-background/50 p-5 ring-1 ring-border sm:p-7">
          <h2 className="text-section font-semibold">Billing details</h2>
          <div className="flex gap-3 leading-relaxed">
            <Calendar aria-hidden className="mt-0.5 size-4 shrink-0 text-primary" />
            <div>
              {summary.direction === 'subscribe' && target?.priceMonthlyCents ? (
                <SubscriptionTerms
                  price={target.priceMonthlyCents}
                  effect={summary.effect}
                  duration={trialDuration(eligibility.data?.find((offer) => offer.name === target.name))}
                />
              ) : (
                <p>{summary.effect}</p>
              )}
              {!deferred && walletQuery.data?.creditCardConnected === false && (
                <p className="mt-2">
                  After you verify your card, we’ll continue your subscription to {target?.name ?? planId}{' '}
                  automatically.
                </p>
              )}
            </div>
          </div>
          {summary.walletNote && (
            <p className="flex gap-3 leading-relaxed text-muted-foreground">
              <Wallet aria-hidden className="mt-0.5 size-4 shrink-0 text-primary" />
              {summary.walletNote}
            </p>
          )}
          {summary.caveats.map((caveat) => (
            <NoteLine key={caveat.text} note={caveat} />
          ))}
          {summary.quotaNote && <NoteLine note={{ tone: 'info', text: summary.quotaNote }} />}

          {summary.blocked?.kind === 'already-queued' ? (
            <Notice title="Already scheduled">{summary.blocked.text}</Notice>
          ) : (
            <div className="mt-auto grid gap-2 border-t pt-4">
              {target?.priceMonthlyCents != null && target.priceMonthlyCents > 0 && (
                <p className="mb-2 flex flex-wrap items-center justify-between gap-2">
                  Monthly price{' '}
                  <strong className="text-section tabular-nums">{formatPlanAmount(target.priceMonthlyCents)}</strong>
                </p>
              )}
              <AsciiButton
                variant="primary"
                disabled={pending}
                data-console-action="confirm_plan_change"
                onClick={handleConfirm}
                className="h-11 gap-2 whitespace-normal text-em"
              >
                {pending && <Spinner className="size-3.5" />}
                {submission === 'redirecting' ? 'Redirecting to Stripe…' : summary.confirmLabel}
              </AsciiButton>
              {/* Cancelling mid-request would leave the user unsure whether the
                change went through, so it waits with the confirm button. */}
              <AsciiButton
                variant="quiet"
                className="h-10"
                disabled={pending}
                onClick={() => navigate(RoutePath.BILLING)}
              >
                Cancel
              </AsciiButton>
            </div>
          )}
        </section>
      </Panel>
    </PlanChangeShell>
  )
}

function PlanDetails({
  summary,
  current: currentName,
  pending,
}: {
  summary: PlanChangeSummary
  current?: string
  pending: boolean
}) {
  const navigate = useNavigate()
  const target = summary.target
  const value = subscriptionValue(target ?? undefined)
  const current = summary.direction !== 'subscribe' && currentName
  return (
    <section className="min-w-0 flex-[1.3_1_26rem]">
      <div className="relative isolate flex min-h-40 items-center justify-between gap-2 overflow-hidden border-b bg-selection/60 p-5 sm:p-7">
        <div className="halftone-brand absolute inset-0 -z-10 opacity-40 [mask-image:linear-gradient(to_left,black,transparent_70%)]" />
        <div>
          <h2 className="text-page font-semibold">{target?.name}</h2>
          {target?.includedQuotaCents != null && target.includedQuotaCents > 0 && (
            <p className="mt-2 text-em">
              <strong className="text-primary">{formatPlanAmount(target.includedQuotaCents)}</strong> included usage per
              month
            </p>
          )}
          {value && (
            <p className="mt-2 text-meta text-muted-foreground">
              {formatUsageMultiple(value.usageMultiple)}× the pay-as-you-go usage per dollar when you use the full
              allowance.
            </p>
          )}
        </div>
        <div className="relative grid w-1/3 max-w-36 shrink-0 place-items-center pb-5" aria-hidden="true">
          <svg
            className="absolute bottom-0 w-full text-primary"
            viewBox="0 0 144 80"
            stroke="currentColor"
            fill="currentColor"
          >
            <path d="M2 40 72 2 142 40 72 78Z" fillOpacity=".08" strokeOpacity=".4" />
            <path d="M20 40 72 12 124 40 72 68Z" fillOpacity=".14" strokeOpacity=".6" />
          </svg>
          <Logo decorative className="relative size-16 sm:size-24" />
        </div>
      </div>
      <div className="px-4 py-3 sm:px-7 sm:py-5">
        <table aria-label="Plan details" className="w-full table-fixed text-right tabular-nums">
          <thead>
            <tr className="[&>th]:py-3">
              <th scope="col" className="w-[40%] text-left font-medium text-muted-foreground">
                Plan
              </th>
              {current && (
                <th scope="col" className="font-semibold">
                  {current}
                </th>
              )}
              <th scope="col" className="font-semibold text-primary">
                {target?.name}
              </th>
            </tr>
          </thead>
          <tbody>
            {summary.comparisons.map(({ label, from, to }) => (
              <tr key={label} className="border-t">
                <th scope="row" className="py-3 text-left font-normal text-muted-foreground">
                  {label}
                </th>
                {current && <td>{from}</td>}
                <td className="font-semibold text-primary">{to}</td>
              </tr>
            ))}
          </tbody>
        </table>
        <Button
          variant="link"
          className="mt-1 px-0"
          disabled={pending}
          onClick={() => navigate(`${RoutePath.BILLING}?tab=plans`)}
        >
          Compare plans
        </Button>
      </div>
    </section>
  )
}

/** States the trial and first charge when the owner is eligible; otherwise the plain effect. */
function SubscriptionTerms({ price, effect, duration }: { price: number; effect: React.ReactNode; duration?: string }) {
  if (!duration) return <p>{effect}</p>
  const amount = formatAmount(price)
  return (
    <p>
      If you qualify at activation, you pay $0 in subscription fees for {duration.toLowerCase()}. You’ll pay {amount}{' '}
      when the trial ends, or {amount} at activation if a trial does not apply. The subscription renews monthly at{' '}
      {amount}. Cancel in Billing before the trial ends to avoid the first subscription fee.
    </p>
  )
}

function PlanChangeShell({
  title = 'Change plan',
  organization,
  children,
}: {
  title?: string
  organization?: string
  children: React.ReactNode
}) {
  usePageTitle(title)
  const navigate = useNavigate()
  const backLabel = 'Back to Billing'

  return (
    <div className="page-container">
      <div className="mx-auto flex max-w-[960px] flex-col gap-6 py-6 lg:py-12">
        <div className="flex flex-wrap items-center gap-3">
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
          {organization && (
            <p className="ml-auto flex items-center gap-2 text-body text-muted-foreground [overflow-wrap:anywhere]">
              <Building2 aria-hidden className="size-4 shrink-0" />
              {organization}
            </p>
          )}
        </div>
        {children}
      </div>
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
