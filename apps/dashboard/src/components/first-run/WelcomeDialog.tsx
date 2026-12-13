/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { useRef, useState } from 'react'
import { useAuth } from 'react-oidc-context'
import { useNavigate } from 'react-router-dom'
import { toast } from 'sonner'
import { handleApiError } from '@/lib/error-handling'
import { OrganizationUserRoleEnum } from '@boxlite-ai/api-client'
import { AsciiButton } from '@/components/ascii'
import { WelcomeAnalyticsConsent } from '@/components/ProductAnalyticsPreferences'
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogTitle } from '@/components/ui/dialog'
import { Bot, Check, Code2, Container, CreditCardIcon, Globe, SparklesIcon, Terminal } from '@/components/ui/icon'
import { RoutePath } from '@/enums/RoutePath'
import { useOwnerTrialEligibilityQuery, useOwnerWalletQuery } from '@/hooks/queries/billingQueries'
import { usePlansQuery } from '@/hooks/queries/usePlansQuery'
import { useConfig } from '@/hooks/useConfig'
import { useConnectCard } from '@/hooks/useConnectCard'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { useWelcomeOnboarding } from '@/hooks/useWelcomeOnboarding'
import { useUpgradePlanMutation } from '@/hooks/mutations/useUpgradePlanMutation'
import { clearPendingPlanUpgrade, rememberPlanUpgrade } from '@/lib/pending-plan-upgrade'
import { formatAmount } from '@/lib/utils'
import { FIRST_RUN_USE_CASES, hasCompletedWelcome, type FirstRunUseCase } from '@/lib/first-run'
import { PLAN_PRESENTATION, planTierIndex } from '@/components/billing/planBenefits'
import { findTrialPlans } from '@/lib/trial-offer'

/**
 * Owner prompt shown on Console entry. The first visit in a browser adds the welcome and an
 * optional use case; every page load while the organization has no card asks for one.
 */
export function WelcomeDialog() {
  const { user } = useAuth()
  const navigate = useNavigate()
  const { selectedOrganization, authenticatedUserOrganizationMember } = useSelectedOrganization()
  const config = useConfig()
  const { connectCard } = useConnectCard()
  const { saveUseCase, complete } = useWelcomeOnboarding()
  const [closed, setClosed] = useState(false)
  const [useCase, setUseCase] = useState<FirstRunUseCase | null>(null)
  const upgrade = useUpgradePlanMutation()
  const [redirecting, setRedirecting] = useState(false)
  const useCaseSaved = useRef(false)

  const userId = user?.profile.sub
  const organizationId = selectedOrganization?.id
  const isOwner = authenticatedUserOrganizationMember?.role === OrganizationUserRoleEnum.OWNER
  const wallet = useOwnerWalletQuery()
  const needsCard =
    isOwner && !!userId && !!organizationId && !!config.billingApiUrl && wallet.data?.creditCardConnected === false
  const plans = usePlansQuery({ enabled: needsCard })
  const eligibility = useOwnerTrialEligibilityQuery()
  const trials =
    needsCard && eligibility.isSuccess && !eligibility.isFetching ? findTrialPlans(plans.data, eligibility.data) : []
  const [chosenPlanId, setChosenPlanId] = useState<string | null>(null)
  // The cheapest eligible plan is chosen until the owner picks another.
  const trial = trials.find((option) => option.plan.id === chosenPlanId) ?? trials[0]
  const firstVisit = isOwner && !!userId && !!organizationId && !hasCompletedWelcome(userId, organizationId)
  const open = !closed && (firstVisit || needsCard)

  const close = () => {
    // Closing lasts until the next page load; the card prompt returns while no card is bound.
    setClosed(true)
    if (!firstVisit) return
    if (!useCase || useCaseSaved.current) {
      complete()
      return
    }
    // Clicking outside still keeps a picked use case. Completion waits for the save, so a failed
    // save brings the welcome back on the next load to try again.
    if (!saveUseCase.isPending)
      saveUseCase.mutate(useCase, {
        onSuccess: () => {
          useCaseSaved.current = true
          complete()
        },
      })
  }
  /** Saves a chosen use case, then closes; a failed save keeps the dialog open with its error. */
  const finish = async (next?: () => void) => {
    if (firstVisit && useCase) {
      try {
        await saveUseCase.mutateAsync(useCase)
        useCaseSaved.current = true
      } catch {
        return
      }
    }
    close()
    next?.()
  }

  /**
   * Same request as the plan confirmation: Commerce answers with Stripe's card setup, and Billing
   * finishes the subscription when Stripe returns there. The terms line above the button is the
   * disclosure Stripe's card-setup page does not show.
   */
  const startTrial = async (planId: string) => {
    if (!organizationId || !userId) return
    if (firstVisit && useCase && !useCaseSaved.current) {
      try {
        await saveUseCase.mutateAsync(useCase)
        useCaseSaved.current = true
      } catch {
        return
      }
    }
    setRedirecting(true)
    // Billing resumes any earlier plan choice still stored; this trial supersedes it.
    clearPendingPlanUpgrade()
    try {
      const checkoutUrl = await upgrade.mutateAsync({ organizationId, planId })
      if (firstVisit) complete()
      if (checkoutUrl) {
        if (!rememberPlanUpgrade({ userId, organizationId, planId }))
          toast.info('After verifying your card, return to Plans to finish subscribing.')
        window.location.href = checkoutUrl
        return
      }
      // A card already on file lets Commerce apply the plan at once.
      toast.success('Trial started')
      setClosed(true)
      navigate(RoutePath.BILLING)
    } catch (error) {
      setRedirecting(false)
      handleApiError(error, 'Could not start the trial')
    }
  }
  const primary = !needsCard
    ? { label: 'Get started', run: () => void finish() }
    : trial
      ? {
          label: 'Start free trial',
          run: () => void startTrial(trial.plan.id),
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
  const pick = (id: FirstRunUseCase) => setUseCase(useCase === id ? null : id)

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
            <DialogTitle>{title}</DialogTitle>
            <DialogDescription className="mt-2 leading-relaxed">{description}</DialogDescription>
          </header>
          {firstVisit && (
            <fieldset disabled={saveUseCase.isPending} className="border-t border-border px-6 py-5">
              <legend className="float-left mb-3 w-full text-body font-medium text-foreground">
                What are you building? <span className="font-normal text-muted-foreground">Optional</span>
              </legend>
              <div role="radiogroup" aria-label="Use case" className="clear-left">
                <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
                  {tiles.map((option) => {
                    const selected = useCase === option.id
                    const Icon = USE_CASE_ICONS[option.id]
                    return (
                      <button
                        key={option.id}
                        type="button"
                        role="radio"
                        aria-checked={selected}
                        onClick={() => pick(option.id)}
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
                      </button>
                    )
                  })}
                </div>
                <button
                  type="button"
                  role="radio"
                  aria-checked={useCase === 'exploring'}
                  onClick={() => pick('exploring')}
                  className={`mt-3 inline-flex min-h-8 items-center gap-2 text-body underline-offset-4 hover:text-foreground focus-visible:underline ${useCase === 'exploring' ? 'text-foreground' : 'text-muted-foreground'}`}
                >
                  Just exploring
                  <Check
                    aria-hidden
                    className={`size-3.5 text-brand ${useCase === 'exploring' ? 'opacity-100' : 'opacity-0'}`}
                  />
                </button>
              </div>
            </fieldset>
          )}
          {needsCard && (
            <ol aria-label="Payment steps" className="flex flex-col gap-5 border-t border-border px-6 py-5">
              <Step number={1} title="Add a payment method" current last={false}>
                Stripe places a temporary $0.50 hold to verify your card and releases it automatically.
              </Step>
              {trial ? (
                <Step number={2} title={trials.length > 1 ? 'Pick a plan and start your trial' : 'Start your trial'}>
                  <div role="radiogroup" aria-label="Trial plan" className="mt-2 flex flex-col gap-2">
                    {trials.map((option) => {
                      const selected = option.plan.id === trial.plan.id
                      return (
                        <button
                          key={option.plan.id}
                          type="button"
                          role="radio"
                          aria-checked={selected}
                          onClick={() => setChosenPlanId(option.plan.id)}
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
                        </button>
                      )
                    })}
                  </div>
                  <span className="mt-2 block">
                    Free for {trial.duration.toLowerCase()}, then {formatAmount(trial.plan.priceMonthlyCents)}/mo.
                    Renews monthly until you cancel in Billing.
                  </span>
                </Step>
              ) : (
                <Step number={2} title="You’re all set">
                  Your card pays for subscriptions and wallet top-ups in Billing.
                </Step>
              )}
            </ol>
          )}
          {saveUseCase.isError && (
            <p role="alert" className="border-t border-border px-6 py-3 text-meta text-destructive">
              Could not save your answer. Try again, or close to skip.
            </p>
          )}
        </div>
        <DialogFooter className="items-stretch gap-4 border-t border-border bg-card/60 px-6 py-4 sm:items-center sm:justify-between">
          {firstVisit ? (
            <div className="sm:max-w-[300px]">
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
              {/* Product analytics stays opt-in: unchecked until the owner grants it. */}
              <WelcomeAnalyticsConsent />
            </div>
          ) : (
            <span aria-hidden="true" />
          )}
          <AsciiButton
            type="button"
            variant="primary"
            className="inline-flex h-10 shrink-0 items-center justify-center gap-2 px-5"
            disabled={saveUseCase.isPending || redirecting}
            onClick={primary.run}
          >
            {needsCard && <CreditCardIcon aria-hidden className="size-4" />}
            {redirecting ? 'Redirecting to Stripe…' : saveUseCase.isPending ? 'Saving…' : primary.label}
          </AsciiButton>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

/** Billing's display name for a catalog plan, so "Go" reads as "Starter" as it does on the Plans page. */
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
