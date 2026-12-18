/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { createContext, useContext, useEffect, useRef, useState, type ReactNode } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { useAuth } from 'react-oidc-context'
import { useApi } from '@/hooks/useApi'
import { useConfig } from '@/hooks/useConfig'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { useConsoleAnalytics } from '@/hooks/useConsoleAnalytics'
import { useConsoleRecording } from '@/hooks/useConsoleRecording'
import { clearSignupSource, takeSignupSource } from '@/lib/signup-attribution'
import { Button } from '@/components/ui/button'
import { Switch } from '@/components/ui/switch'
import { RoutePath } from '@/enums/RoutePath'
import { analyticsNoticeVersion, type AnalyticsPreference } from '../../../shared/console-analytics'

type ConsolePreference = AnalyticsPreference & { enabledFrom: string | null }
type Choice = {
  allowed: boolean | undefined
  saving: boolean
  loadError: string | null
  saveError: string | null
  save: (allowed: boolean) => void
  refresh: () => void
}
const Preferences = createContext<Choice | null>(null)

export function ProductAnalyticsProvider({ children }: { children: ReactNode }) {
  const { user, isAuthenticated } = useAuth()
  const { selectedOrganization } = useSelectedOrganization()
  const { posthog } = useConfig()
  const sub = isAuthenticated && user?.profile.sub
  if (!sub || !selectedOrganization?.id || !posthog?.host || !posthog.apiKey) return children
  return (
    <AccountPreference
      key={JSON.stringify([sub, selectedOrganization.id])}
      sub={sub}
      organizationId={selectedOrganization.id}
    >
      {children}
    </AccountPreference>
  )
}

function AccountPreference({
  sub,
  organizationId,
  children,
}: {
  sub: string
  organizationId: string
  children: ReactNode
}) {
  const api = useApi()
  const queryClient = useQueryClient()
  const [optedInAt, setOptedInAt] = useState<string>()
  const [saving, setSaving] = useState(false)
  const [saveError, setSaveError] = useState<string | null>(null)
  const pendingChoice = useRef<boolean | undefined>(undefined)
  const accountQueryKey = ['product-analytics', sub] as const
  const queryKey = [...accountQueryKey, organizationId] as const
  const query = useQuery({
    queryKey,
    queryFn: async ({ signal }): Promise<ConsolePreference> => {
      const optInPendingAtStart = pendingChoice.current === true
      const http = api.axiosInstance
      const { data } = await http.get<ConsolePreference>(
        '/analytics/organizations/' + encodeURIComponent(organizationId) + '/consent',
        { signal },
      )
      // A read overlapping a switch back on may still reflect the earlier refusal.
      if (!optInPendingAtStart && pendingChoice.current !== true && !signal.aborted) setOptedInAt(undefined)
      return data
    },
    retry: false,
    refetchOnMount: 'always',
  })
  const allowed = query.data?.allowed
  // Keep a pending switch back on separate from the saved preference for signup attribution.
  useConsoleAnalytics(organizationId, query.isError ? null : (optedInAt ?? query.data?.enabledFrom))
  // Recording follows the saved, scoped preference rather than a pending local switch back on.
  useConsoleRecording(organizationId, query.isError ? null : query.data?.enabledFrom)

  useEffect(() => {
    const source = takeSignupSource(sub, query.isError ? undefined : allowed)
    if (source) void api.axiosInstance.post('/analytics/signup-source', source, { timeout: 2000 }).catch(() => {})
  }, [api, sub, allowed, query.isError])

  const save = async (next: boolean) => {
    if (pendingChoice.current !== undefined) return
    pendingChoice.current = next
    setSaving(true)
    setSaveError(null)
    if (next) {
      const selectedAt = new Date().toISOString()
      setOptedInAt((current) => current ?? selectedAt)
    }
    try {
      const { data: decision } = await api.axiosInstance.put<AnalyticsPreference>('/analytics/consent', {
        allowed: next,
        version: analyticsNoticeVersion,
      })
      // Discard consent reads that started before the decision was saved.
      if (!decision.allowed) setOptedInAt(undefined)
      if (decision.allowed === false) {
        const accountQueries = { queryKey: accountQueryKey }
        await queryClient.cancelQueries(accountQueries)
        clearSignupSource()
        queryClient.setQueriesData<ConsolePreference>(accountQueries, { ...decision, enabledFrom: null })
      } else {
        await queryClient.cancelQueries({ queryKey, exact: true })
        queryClient.setQueryData<ConsolePreference>(queryKey, (cached) => ({
          ...decision,
          enabledFrom: cached?.enabledFrom ?? null,
        }))
      }
    } catch {
      setSaveError('Could not confirm your preference. Check your connection and try again.')
    } finally {
      setSaving(false)
      pendingChoice.current = undefined
    }
  }
  return (
    <Preferences.Provider
      value={{
        allowed: optedInAt ? true : allowed,
        saving,
        save,
        loadError: query.isError ? 'Could not load your preference.' : null,
        saveError,
        refresh: () => {
          setOptedInAt(undefined)
          void query.refetch()
        },
      }}
    >
      {children}
    </Preferences.Provider>
  )
}

/** Product analytics is on by default; the welcome dialog only says where to turn it off. */
export function WelcomeAnalyticsNotice() {
  if (!useContext(Preferences)) return null
  return (
    <p data-analytics-preferences className="mt-3 text-meta leading-relaxed text-muted-foreground">
      BoxLite shares Console usage, masked session recordings and error reports with PostHog to improve the product. You
      can turn this off in{' '}
      <a
        href={`${RoutePath.SETTINGS}?tab=settings`}
        target="_blank"
        rel="noopener noreferrer"
        className="text-foreground underline underline-offset-4"
      >
        Organization settings
      </a>
      .
    </p>
  )
}

export function ProductAnalyticsSettings() {
  const choice = useContext(Preferences)
  const error = choice?.saveError ?? choice?.loadError
  return (
    <section data-analytics-preferences aria-labelledby="privacy-preferences" className="border border-border p-5">
      <h2 id="privacy-preferences" className="text-em font-semibold">
        Privacy Preferences
      </h2>
      <div className="mt-4 flex items-start justify-between gap-4">
        <div>
          <label htmlFor="product-analytics" className="text-body font-semibold">
            Product analytics
          </label>
          <p id="analytics-scope" className="mt-1 max-w-lg text-meta text-muted-foreground">
            Shares usage, masked session recordings and error reports with PostHog for your account. Turning it off also
            stops sharing for everyone in the organizations you created.
          </p>
        </div>
        <div className="flex items-center gap-2">
          <span aria-live="polite" className="text-meta">
            {!choice
              ? 'Unavailable'
              : choice.saving
                ? 'Saving…'
                : choice.allowed === undefined
                  ? error
                    ? 'Unavailable'
                    : 'Loading…'
                  : choice.allowed
                    ? 'On'
                    : 'Off'}
          </span>
          <Switch
            id="product-analytics"
            aria-describedby="analytics-scope"
            checked={choice?.allowed === true}
            disabled={!choice || choice.saving || choice.allowed === undefined}
            onCheckedChange={(value) => choice?.save(value)}
          />
        </div>
      </div>
      {choice && error && (
        <div className="mt-2 flex items-center gap-2">
          <p role="alert" className="text-meta text-destructive">
            {error}
          </p>
          <Button variant="outline" size="sm" onClick={choice.refresh}>
            Refresh
          </Button>
        </div>
      )}
    </section>
  )
}
