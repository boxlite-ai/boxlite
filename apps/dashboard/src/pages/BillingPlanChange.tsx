/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { AsciiButton, Panel, PanelNote, SectionTitle } from '@/components/ascii'
import { PlanChangeNote, PlanComparison, planChangeSummary } from '@/components/billing/planChange'
import { planTierIndex } from '@/components/billing/planBenefits'
import { ArrowLeft, RefreshCcw } from '@/components/ui/icon'
import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'
import { Spinner } from '@/components/ui/spinner'
import { RoutePath } from '@/enums/RoutePath'
import { useDowngradePlanMutation } from '@/hooks/mutations/useDowngradePlanMutation'
import { useUpgradePlanMutation } from '@/hooks/mutations/useUpgradePlanMutation'
import { useOwnerPlanQuery, useOwnerTrialEligibilityQuery, useOwnerWalletQuery } from '@/hooks/queries/billingQueries'
import { usePlansQuery } from '@/hooks/queries/usePlansQuery'
import { useApi } from '@/hooks/useApi'
import { useConfig } from '@/hooks/useConfig'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { handleApiError } from '@/lib/error-handling'
import {
  isActivePlan,
  isPaidSelfServePlan,
  recordWelcomeCompletion,
  type WelcomeSubscriptionScope,
} from '@/lib/first-run'
import { clearPendingPlanUpgrade, rememberPlanUpgrade } from '@/lib/pending-plan-upgrade'
import { trialDuration } from '@/lib/trial-offer'
import { formatAmount } from '@/lib/utils'
import { OrganizationUserRoleEnum } from '@boxlite-ai/api-client'
import { format } from 'date-fns'
import { useEffect, useRef, useState } from 'react'
import { Navigate, useLocation, useNavigate, useParams } from 'react-router-dom'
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
  const welcomeSubscription = useLocation().state?.welcomeSubscription as WelcomeSubscriptionScope | undefined
  const backTo = welcomeSubscription ? RoutePath.WELCOME : RoutePath.BILLING
  const config = useConfig()
  const { billingApi } = useApi()
  const { selectedOrganization, organizationMembers, organizationMembersStatus, authenticatedUserOrganizationMember } =
    useSelectedOrganization()

  const planQuery = useOwnerPlanQuery()
  const walletQuery = useOwnerWalletQuery()
  const plansQuery = usePlansQuery()
  const upgradePlan = useUpgradePlanMutation()
  const downgradePlan = useDowngradePlanMutation()
  const [submission, setSubmission] = useState<'idle' | 'confirming' | 'redirecting'>('idle')
  const checkoutScope = useRef<AbortController | null>(null)
  useEffect(() => {
    const scope = new AbortController()
    checkoutScope.current = scope
    if (welcomeSubscription) setSubmission('idle')
    return () => scope.abort()
  }, [
    selectedOrganization?.id,
    authenticatedUserOrganizationMember?.userId,
    authenticatedUserOrganizationMember?.role,
    organizationMembersStatus,
    welcomeSubscription,
  ])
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

  // Members load in the background from an empty list
  // (SelectedOrganizationProvider.tsx:97-113), so a missing member means
  // "not resolved yet" just as often as "not an owner". Redirecting on it
  // would bounce a real owner off their own deep link on every refresh.
  const membersResolved = organizationMembers.length > 0
  const isOwner = authenticatedUserOrganizationMember?.role === OrganizationUserRoleEnum.OWNER

  if (!config.billingApiUrl) {
    return <Navigate to={RoutePath.BILLING} replace />
  }
  if (!selectedOrganization || (welcomeSubscription ? organizationMembersStatus === 'loading' : !membersResolved)) {
    return <PlanChangeShell backTo={backTo}>{<Skeleton className="h-[320px] w-full" />}</PlanChangeShell>
  }
  if (
    welcomeSubscription &&
    (welcomeSubscription.organizationId !== selectedOrganization.id ||
      (organizationMembersStatus === 'ready' &&
        welcomeSubscription.userId !== authenticatedUserOrganizationMember?.userId))
  ) {
    return <Navigate to={backTo} replace />
  }
  if (!isOwner || (welcomeSubscription && organizationMembersStatus !== 'ready')) {
    return (
      <PlanChangeShell backTo={backTo}>
        <Notice title="Plan changes are owner-only">
          Ask an owner of {selectedOrganization.name} to change the subscription.
        </Notice>
      </PlanChangeShell>
    )
  }

  const isError = planQuery.isError || plansQuery.isError || walletQuery.isError
  if (isError) {
    return (
      <PlanChangeShell backTo={backTo}>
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
  if (!plansQuery.isSuccess || !planQuery.isSuccess) {
    return <PlanChangeShell backTo={backTo}>{<Skeleton className="h-[320px] w-full" />}</PlanChangeShell>
  }

  const summary = planChangeSummary({
    planId,
    catalog: plansQuery.data,
    plan: planQuery.data,
    wallet: walletQuery.data,
  })
  const welcomePlan =
    welcomeSubscription && summary.direction === 'subscribe' && summary.target && isPaidSelfServePlan(summary.target)
      ? summary.target
      : null

  const welcomeTier = welcomePlan ? planTierIndex(welcomePlan.name) : -1

  // An unknown plan id, or one the viewer already has, has no confirmation to
  // show. `replace` keeps Back from bouncing straight back into the redirect.
  if (summary.blocked?.redirect || (welcomeSubscription && !welcomePlan)) {
    if (welcomeSubscription && submission !== 'idle') {
      return (
        <PlanChangeShell backTo={backTo}>
          <p role="status">Checking your subscription…</p>
        </PlanChangeShell>
      )
    }
    return <Navigate to={backTo} replace />
  }

  const pending = submission !== 'idle' || upgradePlan.isPending || downgradePlan.isPending
  // Only a downgrade defers, and a downgrade always has a live cycle to defer
  // into — but read it defensively rather than asserting the branch.
  const rollDay = planQuery.data ? format(planQuery.data.cycleTo, 'MMM d, yyyy') : 'the next billing cycle'

  const handleConfirm = async () => {
    setSubmission('confirming')
    const scope = checkoutScope.current
    const organizationId = selectedOrganization.id
    try {
      if (summary.action === 'upgrade') {
        const [{ data: wallet }, current, catalog] = await Promise.all([
          walletQuery.refetch({ throwOnError: true }),
          welcomePlan ? planQuery.refetch({ throwOnError: true }) : undefined,
          welcomePlan ? plansQuery.refetch({ throwOnError: true }) : undefined,
        ])
        if (welcomePlan) {
          if (scope?.signal.aborted) return
          if (typeof wallet?.creditCardConnected !== 'boolean') throw new Error('Could not check your payment method.')
          if (
            (current?.data && current.data.status !== 'canceled') ||
            !catalog?.data?.some(
              (plan) =>
                plan.id === planId && plan.selfServe && plan.priceMonthlyCents === welcomePlan.priceMonthlyCents,
            )
          ) {
            toast.info('Your billing details changed. Review the subscription again.')
            setSubmission('idle')
            return
          }
        }
        // This endpoint proves the redirect is for card setup. An upgrade URL only
        // authorizes checking the resulting plan, even if the wallet changes meanwhile.
        const setup = Boolean(welcomePlan && wallet?.creditCardConnected === false)
        const checkoutUrl = setup
          ? await billingApi.getOrganizationCheckoutUrl(organizationId)
          : await upgradePlan.mutateAsync({ organizationId, planId })
        if (welcomePlan && scope?.signal.aborted) return
        if (checkoutUrl) {
          if ((welcomePlan || wallet?.creditCardConnected === false) && authenticatedUserOrganizationMember?.userId) {
            const saved = rememberPlanUpgrade({
              userId: authenticatedUserOrganizationMember.userId,
              organizationId,
              planId,
              ...(welcomePlan && {
                welcome: { priceMonthlyCents: welcomePlan.priceMonthlyCents, phase: setup ? 'setup' : 'payment' },
              }),
            })
            if (!saved) toast.info('After verifying your card, return to Plans to finish subscribing.')
          }
          setSubmission('redirecting')
          window.location.href = checkoutUrl
          return
        }
        if (welcomeSubscription) {
          const plan = await billingApi.getOrganizationPlan(organizationId)
          if (scope?.signal.aborted) return
          if (isActivePlan(plan, planId)) {
            recordWelcomeCompletion(welcomeSubscription.userId, organizationId)
            navigate(RoutePath.QUICKSTART, { replace: true })
            return
          }
          toast.info('Check Billing for your subscription status.')
        } else {
          toast.success('Plan upgraded successfully')
        }
      } else {
        await downgradePlan.mutateAsync({ organizationId: selectedOrganization.id, planId })
        // Name the plan and the day: "at the next billing cycle" left the user
        // to go looking for when that is.
        toast.success(`${summary.target?.name ?? 'Your new plan'} starts ${rollDay}`)
      }
      // `replace` so Back does not return to a confirmation for a plan the
      // organization now holds.
      navigate(RoutePath.BILLING, { replace: true })
    } catch (error) {
      if (welcomePlan && scope?.signal.aborted) return
      setSubmission('idle')
      handleApiError(error, `Failed to ${summary.action} organization plan`)
    }
  }

  return (
    <PlanChangeShell title={summary.title} backTo={backTo}>
      <div className="flex flex-col gap-6">
        <section>
          <SectionTitle title={summary.target?.name ?? planId} />
          <Panel className="px-[22px] py-2">
            {summary.comparisons.map((comparison) => (
              <ComparisonRow
                key={comparison.label}
                comparison={
                  welcomePlan && comparison.label === 'Price'
                    ? { ...comparison, to: `${formatAmount(welcomePlan.priceMonthlyCents)}/mo` }
                    : comparison
                }
              />
            ))}
          </Panel>
          {welcomePlan ? <WelcomeSubscriptionTerms plan={welcomePlan} /> : <PanelNote>{summary.effect}</PanelNote>}
          {summary.action === 'upgrade' && walletQuery.data?.creditCardConnected === false && (
            <PanelNote>
              {welcomePlan && 'Stripe places a temporary $0.50 hold to verify your card and releases it afterward. '}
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
              data-console-action={
                welcomeTier === 1 ? 'starter_sub_click' : welcomeTier === 2 ? 'team_sub_click' : 'confirm_plan_change'
              }
              onClick={handleConfirm}
              className="inline-flex items-center gap-2"
            >
              {pending && <Spinner className="size-3.5" />}
              {submission === 'redirecting' ? 'Redirecting to Stripe…' : summary.confirmLabel}
            </AsciiButton>
            {/* Cancelling mid-request would leave the user unsure whether the
                change went through, so it waits with the confirm button. */}
            <AsciiButton disabled={pending} onClick={() => navigate(backTo)}>
              Cancel
            </AsciiButton>
          </div>
        )}
      </div>
    </PlanChangeShell>
  )
}

function WelcomeSubscriptionTerms({ plan }: { plan: { name: string; priceMonthlyCents: number } }) {
  const eligibility = useOwnerTrialEligibilityQuery()
  const duration =
    eligibility.isSuccess && !eligibility.isFetching
      ? trialDuration(eligibility.data.find((offer) => offer.name === plan.name))
      : undefined
  const amount = formatAmount(plan.priceMonthlyCents)
  return (
    <PanelNote>
      {duration && `If you qualify at activation, you pay $0 in subscription fees for ${duration.toLowerCase()}. `}
      You’ll pay {amount} when the trial ends, or {amount} at activation if a trial does not apply. The subscription
      renews monthly at {amount}. Cancel in Billing before the trial ends to avoid the first subscription fee.
    </PanelNote>
  )
}

function PlanChangeShell({
  title = 'Change plan',
  backTo = RoutePath.BILLING,
  children,
}: {
  title?: string
  backTo?: RoutePath
  children: React.ReactNode
}) {
  usePageTitle(title)
  const navigate = useNavigate()
  const backLabel = backTo === RoutePath.WELCOME ? 'Back to Welcome' : 'Back to Billing'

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
            onClick={() => navigate(backTo)}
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

function ComparisonRow({ comparison }: { comparison: PlanComparison }) {
  return (
    <div className="flex items-baseline justify-between gap-3 border-b border-border/40 py-3 font-sans text-meta last:border-b-0">
      <span className="uppercase tracking-[0.5px] text-muted-foreground">{comparison.label}</span>
      <span className="flex items-baseline gap-2 font-mono tabular-nums">
        <span className="text-muted-foreground line-through decoration-muted-foreground/40">{comparison.from}</span>
        <span className="text-muted-foreground">→</span>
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
