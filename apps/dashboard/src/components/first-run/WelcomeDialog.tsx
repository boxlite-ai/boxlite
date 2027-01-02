/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { useId, useLayoutEffect, useRef, useState } from 'react'
import { useAuth } from 'react-oidc-context'
import { useNavigate } from 'react-router-dom'
import { toast } from 'sonner'
import { handleApiError } from '@/lib/error-handling'
import { OrganizationUserRoleEnum } from '@boxlite-ai/api-client'
import { AsciiButton } from '@/components/ascii'
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogTitle } from '@/components/ui/dialog'
import { Bot, Check, Code2, Container, CreditCardIcon, Globe, SparklesIcon, Terminal } from '@/components/ui/icon'
import { RadioGroup, RadioGroupCard } from '@/components/ui/radio-group'
import { RoutePath } from '@/enums/RoutePath'
import {
  useBillingWritePending,
  useOwnerTrialEligibilityQuery,
  useOwnerWalletQuery,
} from '@/hooks/queries/billingQueries'
import { usePlansQuery } from '@/hooks/queries/usePlansQuery'
import { useConfig } from '@/hooks/useConfig'
import { useConnectCard } from '@/hooks/useConnectCard'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { useLatestRequest } from '@/hooks/useLatestRequest'
import { useWelcomeOnboarding } from '@/hooks/useWelcomeOnboarding'
import { useUpgradePlanMutation } from '@/hooks/mutations/useUpgradePlanMutation'
import { clearPendingPlanUpgrade } from '@/lib/pending-plan-upgrade'
import { readPaymentWarning, submitPlanPayment } from '@/lib/plan-payment'
import { formatAmount } from '@/lib/utils'
import { FIRST_RUN_USE_CASES, hasCompletedWelcome, type FirstRunUseCase } from '@/lib/first-run'
import { PLAN_PRESENTATION, planTierIndex } from '@/components/billing/planBenefits'
import { findTrialPlans } from '@/lib/trial-offer'
import type { OrganizationWallet } from '@/billing-api'
import { WelcomeCoupon } from './WelcomeCoupon'

function needsPaymentMethod(wallet?: OrganizationWallet) {
  return (
    wallet?.creditCardConnected === false &&
    Number.isFinite(wallet.ongoingBalanceCents) &&
    wallet.ongoingBalanceCents <= 0
  )
}

/** Welcome asks about use cases once. Only an unfunded, cardless owner gets a recurring offer. */
export function WelcomeDialog() {
  const { user } = useAuth()
  const navigate = useNavigate()
  const { selectedOrganization, authenticatedUserOrganizationMember, organizationMembersStatus } =
    useSelectedOrganization()
  const config = useConfig()
  const { connectCard } = useConnectCard()
  const { saveUseCase, complete } = useWelcomeOnboarding()
  const [closed, setClosed] = useState(false)
  const [couponOpen, setCouponOpen] = useState(false)
  const [useCase, setUseCase] = useState<FirstRunUseCase | null>(null)
  const upgrade = useUpgradePlanMutation()
  const [submission, setSubmission] = useState<'idle' | 'submitting' | 'redirecting'>('idle')
  const savedUseCase = useRef<FirstRunUseCase | null>(null)
  const trialTermsId = useId()

  const userId = user?.profile.sub
  const organizationId = selectedOrganization?.id
  const isOwner =
    organizationMembersStatus === 'ready' &&
    authenticatedUserOrganizationMember?.userId === userId &&
    authenticatedUserOrganizationMember?.role === OrganizationUserRoleEnum.OWNER
  const startCheckout = useLatestRequest()
  useLayoutEffect(() => {
    startCheckout()
    setSubmission('idle')
  }, [startCheckout, userId, organizationId, isOwner])
  const wallet = useOwnerWalletQuery()
  const redeeming = useBillingWritePending('coupon', organizationId ?? '')
  const billingOwner = isOwner && !!userId && !!organizationId && !!config.billingApiUrl
  const canRedeem = billingOwner && user?.profile.email_verified === true
  const enteringCode = canRedeem && couponOpen
  const needsCard =
    billingOwner &&
    wallet.isSuccess &&
    !wallet.isPlaceholderData &&
    (!wallet.isFetching || submission === 'submitting') &&
    needsPaymentMethod(wallet.data)
  const plans = usePlansQuery({ enabled: needsCard })
  const eligibility = useOwnerTrialEligibilityQuery()
  const trials =
    needsCard && eligibility.isSuccess && !eligibility.isFetching ? findTrialPlans(plans.data, eligibility.data) : []
  const [chosenPlanId, setChosenPlanId] = useState<string | null>(null)

  // Skip the exit animation so a cardless wallet can't show another offer while Stripe loads.
  if (submission === 'redirecting') return null
  const submitting = submission === 'submitting'

  // The cheapest eligible plan is chosen until the owner picks another.
  const trial = trials.find((option) => option.plan.id === chosenPlanId) ?? trials[0]
  const firstVisit = isOwner && !!userId && !!organizationId && !hasCompletedWelcome(userId, organizationId)
  const open =
    !closed &&
    (firstVisit || needsCard || enteringCode) &&
    (submitting || !(userId && organizationId && readPaymentWarning({ userId, organizationId })))

  const close = () => {
    startCheckout()
    setClosed(true)
    if (!firstVisit) return
    if (!useCase || savedUseCase.current === useCase || saveUseCase.isError) {
      complete()
      return
    }
    // Clicking outside still keeps a picked use case. Completion waits for the save, so a failed
    // save brings the welcome back on the next load to try again.
    if (!saveUseCase.isPending)
      saveUseCase.mutate(useCase, {
        onSuccess: () => {
          savedUseCase.current = useCase
          complete()
        },
      })
  }
  const withSavedAnswer = async (proceed: (isCurrent: () => boolean) => void) => {
    const isCurrent = startCheckout()
    if (firstVisit && useCase && savedUseCase.current !== useCase) {
      try {
        await saveUseCase.mutateAsync(useCase)
      } catch {
        return
      }
      if (!isCurrent()) {
        // The answer belongs to the original owner, even when checkout was dismissed.
        complete()
        return
      }
      savedUseCase.current = useCase
    }
    proceed(isCurrent)
  }

  const finish = (next?: () => void) =>
    withSavedAnswer(() => {
      close()
      next?.()
    })

  /**
   * Same request as the plan confirmation: Commerce answers with Stripe's card setup, and Billing
   * finishes the subscription when Stripe returns there. The terms line above the button is the
   * disclosure Stripe's card-setup page does not show.
   */
  const startTrial = async (planId: string, isCurrent: () => boolean) => {
    if (!organizationId || !userId || !isOwner) return
    setSubmission('submitting')
    // Billing resumes any earlier plan choice still stored; this trial supersedes it.
    clearPendingPlanUpgrade()
    try {
      const current = await wallet.refetch({ throwOnError: true })
      if (!isCurrent()) return
      if (!needsPaymentMethod(current.data)) {
        setClosed(true)
        setSubmission('idle')
        if (current.data?.creditCardConnected) navigate(RoutePath.BILLING)
        else if (firstVisit) complete()
        return
      }
      const checkoutUrl = await submitPlanPayment(
        { userId, organizationId, planId },
        true,
        () => upgrade.mutateAsync({ organizationId, planId }),
        isCurrent,
      )
      if (!isCurrent()) return
      setSubmission('redirecting')
      if (firstVisit) complete()
      if (checkoutUrl) {
        window.location.href = checkoutUrl
        return
      }
      // A card already on file lets Commerce apply the plan at once.
      toast.success('Trial started')
      navigate(RoutePath.BILLING)
    } catch (error) {
      if (!isCurrent()) return
      setSubmission('idle')
      if (readPaymentWarning({ userId, organizationId })) navigate(RoutePath.BILLING)
      else handleApiError(error, 'Could not start the trial')
    }
  }
  const primary = !needsCard
    ? { label: 'Get started', run: () => void finish() }
    : trial
      ? {
          label: 'Start free trial',
          run: () => void withSavedAnswer((isCurrent) => void startTrial(trial.plan.id, isCurrent)),
        }
      : { label: 'Add payment method', run: () => void finish(() => void connectCard()) }
  const sameDuration = trials.every((option) => option.duration === trials[0]?.duration)
  const planNames = trials.map((option) => planLabel(option.plan.name))
  const trialName =
    trials.length === 0
      ? undefined
      : `${planNames.length > 1 ? `${planNames.slice(0, -1).join(', ')} or ${planNames.at(-1)}` : planNames[0]} free${sameDuration ? ` for ${trials[0].duration.toLowerCase()}` : ''}`
  const title = firstVisit ? 'Welcome to BoxLite' : trialName ? `Try ${trialName}` : 'Add a payment method'
  const description = !needsCard
    ? 'Create isolated Boxes for your agents and code. Quickstart walks you through the first one.'
    : trialName
      ? firstVisit
        ? `Add a payment method to try ${trialName}.`
        : 'Add a payment method to start your trial.'
      : 'Add a payment method to subscribe to a plan and top up your wallet.'

  const tiles = FIRST_RUN_USE_CASES.filter((option) => option.id !== 'exploring')

  return (
    <Dialog open={open} onOpenChange={(next) => !next && close()}>
      <DialogContent
        className="gap-0 overflow-hidden p-0 outline-none focus:outline-none sm:max-w-[600px]"
        showCloseButton={false}
        // Focus the card, not the first tile, so nothing looks preselected; Tab still enters the choices.
        onOpenAutoFocus={(event) => {
          event.preventDefault()
          ;(event.currentTarget as HTMLElement).focus()
        }}
      >
        <div className="min-h-0 overflow-y-auto">
          <header className="px-6 pb-5 pt-6">
            <DialogTitle>{enteringCode ? 'Redeem code' : title}</DialogTitle>
            <DialogDescription className="mt-2 leading-relaxed [overflow-wrap:anywhere]">
              {enteringCode
                ? `Apply wallet credit to ${selectedOrganization?.name || 'this organization'} without changing your plan.`
                : description}
            </DialogDescription>
          </header>
          {enteringCode && open && organizationId && (
            <WelcomeCoupon
              organizationId={organizationId}
              pending={redeeming}
              onRedeemed={close}
              onBack={() => setCouponOpen(false)}
            />
          )}
          {firstVisit && !enteringCode && (
            <fieldset disabled={saveUseCase.isPending} className="border-t border-border px-6 py-5">
              <legend className="float-left mb-3 w-full text-body font-medium text-foreground">
                What are you building? <span className="font-normal text-muted-foreground">Optional</span>
              </legend>
              <RadioGroup
                aria-label="Use case"
                className="clear-left"
                value={useCase ?? ''}
                onValueChange={(value) =>
                  setUseCase(FIRST_RUN_USE_CASES.find((option) => option.id === value)?.id ?? null)
                }
              >
                <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
                  {tiles.map((option) => {
                    const selected = useCase === option.id
                    const Icon = USE_CASE_ICONS[option.id]
                    return (
                      <RadioGroupCard
                        key={option.id}
                        value={option.id}
                        className={`flex min-h-11 items-center gap-3 border px-3 py-2 text-left text-body transition-colors focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring ${selected ? 'border-brand bg-brand/[0.08] text-foreground' : 'border-border text-foreground/80 hover:border-border-hover hover:text-foreground'}`}
                      >
                        <Icon
                          aria-hidden
                          className={`size-4 shrink-0 ${selected ? 'text-brand' : 'text-muted-foreground'}`}
                        />
                        <span className="flex-1">{option.label}</span>
                        <Check
                          aria-hidden
                          className={`size-3.5 shrink-0 text-brand ${selected ? 'opacity-100' : 'opacity-0'}`}
                        />
                      </RadioGroupCard>
                    )
                  })}
                </div>
                <RadioGroupCard
                  value="exploring"
                  className={`inline-flex min-h-8 w-fit items-center gap-2 text-body underline-offset-4 hover:text-foreground focus-visible:underline ${useCase === 'exploring' ? 'text-foreground' : 'text-muted-foreground'}`}
                >
                  Just exploring
                  <Check
                    aria-hidden
                    className={`size-3.5 text-brand ${useCase === 'exploring' ? 'opacity-100' : 'opacity-0'}`}
                  />
                </RadioGroupCard>
              </RadioGroup>
              {useCase && (
                <AsciiButton type="button" variant="quiet" size="sm" onClick={() => setUseCase(null)}>
                  Clear answer
                </AsciiButton>
              )}
            </fieldset>
          )}
          {needsCard && !enteringCode && (
            <ol aria-label="Payment steps" className="flex flex-col gap-5 border-t border-border px-6 py-5">
              <Step number={1} title="Add a payment method" current last={false}>
                Stripe places a temporary $0.50 hold to verify your card and releases it automatically.
              </Step>
              {trial ? (
                <Step number={2} title={trials.length > 1 ? 'Pick a plan and start your trial' : 'Start your trial'}>
                  <RadioGroup
                    aria-label="Trial plan"
                    className="mt-2"
                    value={trial.plan.id}
                    onValueChange={setChosenPlanId}
                    disabled={submitting || saveUseCase.isPending}
                  >
                    {trials.map((option) => {
                      const selected = option.plan.id === trial.plan.id
                      return (
                        <RadioGroupCard
                          key={option.plan.id}
                          value={option.plan.id}
                          className={`flex min-h-11 items-center gap-3 border px-3 py-2 text-left transition-colors focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring ${selected ? 'border-brand bg-brand/[0.08]' : 'border-border hover:border-border-hover'}`}
                        >
                          <span
                            aria-hidden="true"
                            className={`flex size-3.5 shrink-0 items-center justify-center border ${selected ? 'border-brand' : 'border-muted-foreground'}`}
                          >
                            {selected && <span className="size-1.5 bg-brand" />}
                          </span>
                          <span className="flex-1 text-body text-foreground">
                            {planLabel(option.plan.name)}
                            {!sameDuration && (
                              <span className="text-muted-foreground"> · {option.duration.toLowerCase()} free</span>
                            )}
                          </span>
                        </RadioGroupCard>
                      )
                    })}
                  </RadioGroup>
                </Step>
              ) : (
                <Step number={2} title="You’re all set">
                  Your card pays for subscriptions and wallet top-ups in Billing.
                </Step>
              )}
            </ol>
          )}
        </div>
        <DialogFooter className="shrink-0 flex-col gap-3 border-t border-border bg-card/60 px-6 py-4 sm:flex-col">
          <div className="space-y-2 empty:hidden">
            {saveUseCase.isError && !enteringCode && (
              <p role="alert" className="text-meta text-foreground">
                Could not save your answer. Try again or skip.
              </p>
            )}
            {firstVisit && (
              <p className="text-meta leading-relaxed text-muted-foreground">
                By continuing, you agree to the{' '}
                <a
                  href="https://boxlite.ai/legal/terms"
                  target="_blank"
                  rel="noopener noreferrer"
                  className="text-foreground underline underline-offset-4"
                >
                  Terms of Service
                </a>{' '}
                and acknowledge the{' '}
                <a
                  href="https://boxlite.ai/legal/privacy"
                  target="_blank"
                  rel="noopener noreferrer"
                  className="text-foreground underline underline-offset-4"
                >
                  Privacy Policy
                </a>
                .
              </p>
            )}
            {trial && !enteringCode && (
              <p id={trialTermsId} aria-live="polite" className="text-body leading-snug">
                <strong>{planLabel(trial.plan.name)}</strong>
                {' · '}
                <span>
                  Free for {trial.duration.toLowerCase()}, then {formatAmount(trial.plan.priceMonthlyCents)}/mo. Renews
                  monthly until you cancel in Billing.
                </span>
              </p>
            )}
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <AsciiButton variant="quiet" className="mr-auto" onClick={close}>
              Skip
            </AsciiButton>
            {canRedeem && !enteringCode && (
              <AsciiButton
                disabled={saveUseCase.isPending || submitting || redeeming}
                onClick={() => setCouponOpen(true)}
              >
                Redeem code
              </AsciiButton>
            )}
            {!enteringCode && (
              <AsciiButton
                variant="primary"
                className="h-10 px-5 max-sm:w-full"
                disabled={saveUseCase.isPending || submitting || (needsCard && redeeming)}
                aria-describedby={trial ? trialTermsId : undefined}
                onClick={primary.run}
              >
                {needsCard && <CreditCardIcon aria-hidden className="size-4" />}
                {submitting ? 'Redirecting to Stripe…' : saveUseCase.isPending ? 'Saving…' : primary.label}
              </AsciiButton>
            )}
          </div>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

function planLabel(name: string) {
  return PLAN_PRESENTATION[planTierIndex(name)]?.name ?? name
}

const USE_CASE_ICONS = {
  'coding-agent': Code2,
  'code-execution': Terminal,
  'browser-agent': Globe,
  'long-running-agent': Bot,
  'application-deployments': Container,
  'reinforcement-learning': SparklesIcon,
  exploring: Globe,
} satisfies Record<FirstRunUseCase, unknown>

function Step({
  number,
  title,
  current = false,
  last = true,
  aside,
  children,
}: {
  number: number
  title: string
  current?: boolean
  last?: boolean
  aside?: React.ReactNode
  children: React.ReactNode
}) {
  return (
    <li className="relative grid grid-cols-[24px_1fr] gap-x-3">
      {!last && <span aria-hidden="true" className="absolute bottom-[-20px] left-[11.5px] top-7 w-px bg-brand/40" />}
      <span
        aria-hidden="true"
        className={`flex size-6 items-center justify-center border font-mono text-label ${current ? 'border-brand bg-brand text-brand-foreground' : 'border-brand/60 text-brand'}`}
      >
        {number}
      </span>
      <div className="min-w-0">
        <div className="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1">
          <p className="text-body font-medium text-foreground">{title}</p>
          {aside}
        </div>
        <div className="mt-1 text-meta leading-relaxed text-muted-foreground">{children}</div>
      </div>
    </li>
  )
}
