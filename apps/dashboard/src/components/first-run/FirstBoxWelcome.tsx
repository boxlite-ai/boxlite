/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { Button } from '@/components/ui/button'
import { WelcomeAnalyticsConsent } from '@/components/ProductAnalyticsPreferences'
import { lazy, Suspense, useEffect, useLayoutEffect, useRef, useState } from 'react'
import { Navigate } from 'react-router-dom'
import { AsciiButton } from '@/components/ascii'
import { Check, ChevronRight, Code2, Terminal, Globe, Bot, Container, SparklesIcon } from '@/components/ui/icon'
import { useApi } from '@/hooks/useApi'
import { useQuery } from '@tanstack/react-query'
import { useAuth } from 'react-oidc-context'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { recordConsoleOnboardingStep } from '@/hooks/useConsoleAnalytics'
import { useWelcomeOnboarding } from '@/hooks/useWelcomeOnboarding'
import { RoutePath } from '@/enums/RoutePath'
import { FIRST_RUN_USE_CASES, type FirstRunWelcome, type FirstRunUseCase } from '@/lib/first-run'
import { getLocalStorageItem } from '@/lib/local-storage'
import FirstBoxAtmosphere from './FirstBoxAtmosphere'
import WelcomeJourneyArtwork from './WelcomeJourneyArtwork'
import WelcomeCreditsStep from './WelcomeCreditsStep'
import WelcomePlanOptions from './WelcomePlanOptions'

const trialPreviewEnabled =
  import.meta.env.DEV &&
  import.meta.env.VITE_ENABLE_MOCKING === 'true' &&
  new URLSearchParams(window.location.search).get('preview') === 'trial-onboarding'
const TrialWelcomePreview =
  import.meta.env.DEV && import.meta.env.VITE_ENABLE_MOCKING === 'true'
    ? lazy(() => import('./TrialWelcomePreview'))
    : null

const USE_CASE_ICONS = {
  'coding-agent': Code2,
  'code-execution': Terminal,
  'browser-agent': Globe,
  'long-running-agent': Bot,
  'application-deployments': Container,
  'reinforcement-learning': SparklesIcon,
  exploring: Globe,
}

export default function FirstBoxWelcome() {
  const { selectedOrganization } = useSelectedOrganization()
  const { user } = useAuth()
  const api = useApi()
  const orgId = selectedOrganization?.id
  const profile = useQuery({
    queryKey: ['organization-onboarding', orgId],
    enabled: !!orgId,
    queryFn: () => api.getOrganizationOnboarding(orgId!),
  })
  if (profile.isError)
    return (
      <div className="mx-auto max-w-[620px] px-6 py-12">
        <p role="alert" className="mb-5 text-body text-destructive">
          Could not load your setup. Try again to continue.
        </p>
        <Button onClick={() => void profile.refetch()}>Try again</Button>
      </div>
    )
  if (!selectedOrganization || profile.isPending) return <p className="p-8">Loading your organization…</p>
  let organizationSaved = false
  let completedAt: number | null = null
  try {
    const progress = JSON.parse(getLocalStorageItem(`boxlite:welcome:${user?.profile.sub}:${orgId}`) ?? 'null')
    if (typeof progress?.completedAt === 'number' && Number.isFinite(progress.completedAt) && progress.completedAt > 0)
      completedAt = progress.completedAt
    organizationSaved = typeof progress?.organizationName === 'string' && !!progress.organizationName.trim()
  } catch {
    /* Invalid browser progress must not block first-time setup. */
  }
  const initial: FirstRunWelcome = {
    organizationName: profile.data || organizationSaved ? selectedOrganization.name : '',
    useCase: profile.data?.useCase ?? null,
    note: profile.data?.note ?? '',
    completedAt,
  }
  if (trialPreviewEnabled)
    return (
      <WelcomeForm
        key={`trial:${user?.profile.sub}:${orgId}`}
        organizationId={selectedOrganization.id}
        initial={
          new URLSearchParams(window.location.search).get('step') === 'plans'
            ? { organizationName: selectedOrganization.name, useCase: 'exploring', note: '', completedAt: null }
            : { organizationName: '', useCase: null, note: '', completedAt: null }
        }
      />
    )
  return (
    <WelcomeForm key={`${user?.profile.sub}:${orgId}`} initial={initial} organizationId={selectedOrganization.id} />
  )
}

function WelcomeForm({ initial, organizationId }: { initial: FirstRunWelcome; organizationId: string }) {
  const active = useRef(false)
  useLayoutEffect(() => {
    active.current = true
    return () => {
      active.current = false
    }
  }, [])
  const { welcome, action, complete, billingEnabled } = useWelcomeOnboarding(
    initial,
    (savedOrganizationId, useCase) => {
      if (!trialPreviewEnabled && active.current)
        recordConsoleOnboardingStep('use_case_selected', savedOrganizationId, useCase)
    },
  )
  const [step, setStep] = useState<'organization' | 'intent' | 'credits'>(
    billingEnabled && welcome.useCase ? 'credits' : welcome.organizationName ? 'intent' : 'organization',
  )
  const lastStep = useRef<typeof step | null>(null)
  useEffect(() => {
    if (!trialPreviewEnabled && welcome.completedAt == null && step === 'organization' && lastStep.current !== step) {
      recordConsoleOnboardingStep('org_create_started', organizationId)
    }
    lastStep.current = step
  }, [organizationId, step, welcome.completedAt])
  const [termsAccepted, setTermsAccepted] = useState(false)
  const [name, setName] = useState(welcome.organizationName)
  const [useCase, setUseCase] = useState<FirstRunUseCase | null>(welcome.useCase)
  const [note, setNote] = useState(welcome.note)
  const [noteOpen, setNoteOpen] = useState(Boolean(welcome.note))
  const [mainElement, setMainElement] = useState<HTMLElement | null>(null)
  const [illustrationAnchor, setIllustrationAnchor] = useState<HTMLDivElement | null>(null)
  const error = action.isError
    ? action.error instanceof Error
      ? action.error.message
      : 'Could not save. Please try again.'
    : null

  if (welcome.completedAt != null) return <Navigate to={RoutePath.QUICKSTART} replace />

  const gettingCredits = step === 'credits'

  return (
    <FirstBoxAtmosphere animated={false}>
      <WelcomeJourneyArtwork
        step={step}
        selection={useCase}
        mainElement={mainElement}
        creditsAnchor={illustrationAnchor}
      />
      <main
        ref={setMainElement}
        className={`mx-auto w-full px-6 font-display ${trialPreviewEnabled && gettingCredits ? 'max-w-[1080px] py-6 lg:py-8' : `pb-12 pt-10 sm:pt-16 min-[1180px]:pt-20 ${gettingCredits ? 'max-w-[1080px] lg:pt-20' : 'max-w-[620px] min-[1180px]:max-w-[960px]'}`}`}
      >
        <div
          className={`flex items-center gap-3 font-sans text-label text-muted-foreground ${trialPreviewEnabled && gettingCredits ? 'mb-6' : gettingCredits ? 'mb-10 lg:mb-16' : 'mb-8'} ${!gettingCredits ? 'welcome-journey-form' : ''}`}
          aria-label="Onboarding progress"
        >
          <span className={step === 'organization' ? 'text-foreground' : ''}>1 Organization</span>
          <span aria-hidden="true">/</span>
          <span className={step === 'intent' ? 'text-foreground' : ''}>2 Use case</span>
          {billingEnabled && (
            <>
              <span aria-hidden="true">/</span>
              <span className={step === 'credits' ? 'text-foreground' : ''}>
                {trialPreviewEnabled ? '3 Get started' : '3 Get credits'}
              </span>
            </>
          )}
        </div>
        {step === 'organization' && (
          <form
            className="welcome-journey-form"
            onSubmit={(event) => {
              event.preventDefault()
              if (!termsAccepted) return
              action.mutate({ type: 'organization', name }, { onSuccess: () => setStep('intent') })
            }}
          >
            <h1 className="font-display text-page font-semibold">Name your organization</h1>
            <p className="mt-3 text-body leading-6 text-muted-foreground">
              A home for your Boxes, team, and billing. Working solo? Use your own name.
            </p>
            <label htmlFor="welcome-organization" className="mb-2 mt-8 block text-body">
              Organization name
            </label>
            <input
              id="welcome-organization"
              autoFocus
              value={name}
              onChange={(event) => setName(event.target.value)}
              maxLength={60}
              required
              placeholder="e.g. Acme or Alex"
              autoComplete="organization"
              className="h-12 w-full border border-border bg-card px-4 text-body outline-none focus:border-foreground/50"
            />
            <p className="mt-2 font-sans text-meta text-muted-foreground">You can change this later.</p>
            <div className="mt-6 flex items-start gap-2.5 text-body leading-6 text-muted-foreground">
              <input
                id="welcome-terms"
                type="checkbox"
                checked={termsAccepted}
                onChange={(event) => setTermsAccepted(event.target.checked)}
                disabled={action.isPending}
                aria-labelledby="welcome-terms-label"
                className="mt-1 size-4 shrink-0 cursor-pointer accent-foreground"
              />
              <span id="welcome-terms-label">
                <label htmlFor="welcome-terms" className="cursor-pointer">
                  I agree to the{' '}
                </label>
                <a
                  href="https://boxlite.ai/legal/terms"
                  target="_blank"
                  rel="noopener noreferrer"
                  className="text-foreground underline underline-offset-4"
                >
                  Terms of Service
                </a>
                <label htmlFor="welcome-terms" className="cursor-pointer">
                  {' '}
                  and acknowledge the{' '}
                </label>
                <a
                  href="https://boxlite.ai/legal/privacy"
                  target="_blank"
                  rel="noopener noreferrer"
                  className="text-foreground underline underline-offset-4"
                >
                  Privacy Policy
                </a>
                .
              </span>
            </div>
            {!trialPreviewEnabled && <WelcomeAnalyticsConsent />}
            <AsciiButton
              type="submit"
              variant="primary"
              className="mt-8 h-11 w-full font-display"
              data-console-action="org_name_submit_click"
              disabled={!name.trim() || !termsAccepted || action.isPending}
            >
              {action.isPending ? 'Saving…' : 'Continue'}
            </AsciiButton>
          </form>
        )}
        {step === 'intent' && (
          <form
            className="welcome-journey-form"
            onSubmit={(event) => {
              event.preventDefault()
              if (useCase)
                action.mutate(
                  { type: 'intent', useCase, note },
                  {
                    onSuccess: () => {
                      if (billingEnabled) setStep('credits')
                    },
                  },
                )
            }}
          >
            <h1 className="font-display text-page font-semibold">What are you building?</h1>
            <p className="mt-3 text-body leading-6 text-muted-foreground">What would you like to use BoxLite for?</p>
            <fieldset className="mt-5" disabled={action.isPending}>
              <legend className="sr-only">Use case</legend>
              <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
                {FIRST_RUN_USE_CASES.filter((option) => option.id !== 'exploring').map((option) => {
                  const Icon = useCase === option.id ? Check : USE_CASE_ICONS[option.id]
                  return (
                    <label key={option.id} className="group relative cursor-pointer">
                      <input
                        type="radio"
                        name="boxlite-use-case"
                        value={option.id}
                        checked={useCase === option.id}
                        onChange={() => setUseCase(option.id)}
                        className="peer sr-only"
                      />
                      <span className="flex min-h-[56px] items-center gap-3 rounded-none bg-foreground/[0.025] px-3.5 py-3 text-body text-foreground/80 transition-colors duration-200 group-hover:bg-foreground/[0.055] peer-checked:bg-brand/[0.10] peer-checked:text-foreground peer-focus-visible:outline peer-focus-visible:outline-2 peer-focus-visible:outline-offset-2 peer-focus-visible:outline-ring peer-disabled:cursor-wait">
                        <Icon
                          aria-hidden
                          className={`size-4 shrink-0 transition-colors ${useCase === option.id ? 'text-brand' : 'text-muted-foreground group-hover:text-foreground'}`}
                        />
                        <span className="flex-1">{option.label}</span>
                      </span>
                    </label>
                  )
                })}
              </div>
              <label className="mt-2 inline-flex cursor-pointer items-center gap-2 py-1.5">
                <input
                  type="radio"
                  name="boxlite-use-case"
                  value="exploring"
                  checked={useCase === 'exploring'}
                  onChange={() => setUseCase('exploring')}
                  className="peer sr-only"
                />
                <span className="text-body text-muted-foreground underline-offset-4 hover:text-foreground peer-checked:text-foreground peer-focus-visible:underline">
                  Just exploring
                </span>
                <Check
                  aria-hidden="true"
                  className={`size-3.5 ${useCase === 'exploring' ? 'opacity-100' : 'opacity-0'}`}
                />
              </label>
            </fieldset>
            <details open={noteOpen} onToggle={(event) => setNoteOpen(event.currentTarget.open)} className="group mt-2">
              <summary className="flex w-fit cursor-pointer list-none items-center gap-1.5 text-body text-muted-foreground outline-offset-4 hover:text-foreground [&::-webkit-details-marker]:hidden">
                <ChevronRight aria-hidden="true" className="size-3.5 transition-transform group-open:rotate-90" />
                Add context <span className="ml-1 text-meta">(optional)</span>
              </summary>
              <label htmlFor="welcome-note" className="sr-only">
                Additional context
              </label>
              <textarea
                id="welcome-note"
                value={note}
                onChange={(event) => setNote(event.target.value)}
                maxLength={600}
                rows={3}
                placeholder="e.g. Give my coding agent a safe place to run tests"
                className="mt-3 w-full resize-y border border-border bg-card px-4 py-3 text-body outline-none focus:border-foreground/50"
              />
            </details>
            <div className="mt-5 flex items-center justify-between">
              <button
                type="button"
                data-console-action={trialPreviewEnabled ? undefined : 'welcome_back_to_org_click'}
                disabled={action.isPending}
                className="py-2 text-body text-muted-foreground underline-offset-4 hover:text-foreground focus-visible:underline"
                onClick={() => {
                  action.reset()
                  setStep('organization')
                }}
              >
                Back
              </button>
              <AsciiButton
                type="submit"
                variant="primary"
                className="h-10 min-w-[120px] border border-transparent px-6 font-display text-body focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring disabled:border-border disabled:bg-card disabled:text-muted-foreground disabled:opacity-100"
                data-console-action="use_case_submit_click"
                disabled={!useCase || action.isPending}
              >
                {action.isPending
                  ? 'Saving…'
                  : action.isError
                    ? 'Try again'
                    : billingEnabled
                      ? 'Continue'
                      : 'Start quickstart'}
              </AsciiButton>
            </div>
          </form>
        )}
        {step === 'credits' &&
          billingEnabled &&
          (trialPreviewEnabled && TrialWelcomePreview ? (
            <Suspense fallback={<p>Loading plans…</p>}>
              <TrialWelcomePreview
                organizationName={welcome.organizationName}
                onContinue={complete}
                illustrationRef={setIllustrationAnchor}
                onBack={() => {
                  action.reset()
                  setStep('intent')
                }}
                initialScenario={new URLSearchParams(window.location.search).get('scenario') ?? undefined}
              />
            </Suspense>
          ) : (
            <WelcomeCreditsStep
              onContinue={complete}
              planOptions={<WelcomePlanOptions />}
              illustrationRef={setIllustrationAnchor}
              useCase={welcome.useCase}
              onBack={() => {
                action.reset()
                setStep('intent')
              }}
            />
          ))}
        {error && (
          <p role="alert" className="mt-4 text-meta text-destructive">
            {error}
          </p>
        )}
      </main>
    </FirstBoxAtmosphere>
  )
}
