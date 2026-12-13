/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { useRef, useState } from 'react'
import { useAuth } from 'react-oidc-context'
import { OrganizationUserRoleEnum } from '@boxlite-ai/api-client'
import { AsciiButton } from '@/components/ascii'
import { WelcomeAnalyticsConsent } from '@/components/ProductAnalyticsPreferences'
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogTitle } from '@/components/ui/dialog'
import { Bot, Check, Code2, Container, Globe, SparklesIcon, Terminal } from '@/components/ui/icon'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { useWelcomeOnboarding } from '@/hooks/useWelcomeOnboarding'
import { FIRST_RUN_USE_CASES, hasCompletedWelcome, type FirstRunUseCase } from '@/lib/first-run'

/** Owner welcome shown once per browser on Console entry, with an optional use case. */
export function WelcomeDialog() {
  const { user } = useAuth()
  const { selectedOrganization, authenticatedUserOrganizationMember } = useSelectedOrganization()
  const { saveUseCase, complete } = useWelcomeOnboarding()
  const [closed, setClosed] = useState(false)
  const [useCase, setUseCase] = useState<FirstRunUseCase | null>(null)
  const useCaseSaved = useRef(false)

  const userId = user?.profile.sub
  const organizationId = selectedOrganization?.id
  const isOwner = authenticatedUserOrganizationMember?.role === OrganizationUserRoleEnum.OWNER
  const firstVisit = isOwner && !!userId && !!organizationId && !hasCompletedWelcome(userId, organizationId)
  const open = !closed && firstVisit

  const close = () => {
    setClosed(true)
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
  const finish = async () => {
    if (useCase) {
      try {
        await saveUseCase.mutateAsync(useCase)
        useCaseSaved.current = true
      } catch {
        return
      }
    }
    close()
  }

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
            <DialogTitle>Welcome to BoxLite</DialogTitle>
            <DialogDescription className="mt-2 leading-relaxed">
              Create isolated Boxes for your agents and code. Quickstart walks you through the first one.
            </DialogDescription>
          </header>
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
          {saveUseCase.isError && (
            <p role="alert" className="border-t border-border px-6 py-3 text-meta text-destructive">
              Could not save your answer. Try again, or close to skip.
            </p>
          )}
        </div>
        <DialogFooter className="items-stretch gap-4 border-t border-border bg-card/60 px-6 py-4 sm:items-center sm:justify-between">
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
          <AsciiButton
            type="button"
            variant="primary"
            className="inline-flex h-10 shrink-0 items-center justify-center gap-2 px-5"
            disabled={saveUseCase.isPending}
            onClick={() => void finish()}
          >
            {saveUseCase.isPending ? 'Saving…' : 'Get started'}
          </AsciiButton>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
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
