/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { createContext, useContext, useEffect, useRef, useState, type ReactNode } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { useAuth } from 'react-oidc-context'
import { useApi } from '@/hooks/useApi'
import { useConfig } from '@/hooks/useConfig'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { useConsoleAnalytics } from '@/hooks/useConsoleAnalytics'
import { useConsoleRecording } from '@/hooks/useConsoleRecording'
import { useTagManager } from '@/hooks/useTagManager'
import { clearSignupSource, takeSignupSource } from '@/lib/signup-attribution'
import { Button } from '@/components/ui/button'
import { Switch } from '@/components/ui/switch'
import { analyticsNoticeVersion, type AnalyticsPreference } from '../../../shared/console-analytics'

/** `usage` is false when the member or the organization creator turned analytics off. */
type ConsolePreference = AnalyticsPreference & { usage: boolean; enabledFrom: string | null }
type Choice = {
  /** The account's saved choice: `true` granted, `false` off, `null` the default. */
  allowed: boolean | null | undefined
  saving: boolean
  loadError: string | null
  saveError: string | null
  save: (allowed: boolean | null) => void
  refresh: () => void
}
const Preferences = createContext<Choice | null>(null)
// Usage analytics is on by default, so every view counts while usage holds.
const usageFromStart = new Date(0).toISOString()

export function ProductAnalyticsProvider({ children }: { children: ReactNode }) {
  const { user, isAuthenticated } = useAuth()
  const { selectedOrganization } = useSelectedOrganization()
  const { posthog, googleTagManagerId } = useConfig()
  const sub = isAuthenticated && user?.profile.sub
  const posthogEnabled = !!(posthog?.host && posthog.apiKey)
  if (!sub || !selectedOrganization?.id || (!posthogEnabled && !googleTagManagerId)) return children
  return (
    <AccountPreference
      key={JSON.stringify([sub, selectedOrganization.id])}
      sub={sub}
      organizationId={selectedOrganization.id}
      posthogEnabled={posthogEnabled}
    >
      {children}
    </AccountPreference>
  )
}

function AccountPreference({
  sub,
  organizationId,
  posthogEnabled,
  children,
}: {
  sub: string
  organizationId: string
  posthogEnabled: boolean
  children: ReactNode
}) {
  const api = useApi()
  const queryClient = useQueryClient()
  // When usage was turned back on locally, before the saved preference is read again.
  const [resumedAt, setResumedAt] = useState<string>()
  const [saving, setSaving] = useState(false)
  const [saveError, setSaveError] = useState<string | null>(null)
  const pendingChoice = useRef<{ allowed: boolean | null } | undefined>(undefined)
  const accountQueryKey = ['product-analytics', sub] as const
  const queryKey = [...accountQueryKey, organizationId] as const
  const query = useQuery({
    queryKey,
    queryFn: async ({ signal }): Promise<ConsolePreference> => {
      const resumePendingAtStart = !!pendingChoice.current && pendingChoice.current.allowed !== false
      const { data } = await api.axiosInstance.get<ConsolePreference>(
        '/analytics/organizations/' + encodeURIComponent(organizationId) + '/consent',
        { signal },
      )
      // A read overlapping a resume may still reflect the preference before it.
      if (!resumePendingAtStart && !pendingChoice.current && !signal.aborted) setResumedAt(undefined)
      return data
    },
    retry: false,
    refetchOnMount: 'always',
  })
  const allowed = query.data?.allowed
  const usage = query.isError ? false : resumedAt ? true : query.data?.usage
  const usageFrom = usage === undefined ? undefined : usage ? (resumedAt ?? usageFromStart) : null
  useConsoleAnalytics(organizationId, posthogEnabled ? usageFrom : null)
  // Recording waits for the saved, scoped grants of both the member and the creator.
  useConsoleRecording(organizationId, query.isError ? null : query.data?.enabledFrom)
  useTagManager(usage)

  useEffect(() => {
    const source = takeSignupSource(sub, query.isError ? undefined : allowed)
    if (source) void api.axiosInstance.post('/analytics/signup-source', source, { timeout: 2000 }).catch(() => {})
  }, [api, sub, allowed, query.isError])

  const save = async (next: boolean | null) => {
    if (pendingChoice.current) return
    pendingChoice.current = { allowed: next }
    setSaving(true)
    setSaveError(null)
    if (next !== false) setResumedAt((current) => current ?? new Date().toISOString())
    try {
      const { data: decision } = await api.axiosInstance.put<AnalyticsPreference>('/analytics/consent', {
        allowed: next,
        version: analyticsNoticeVersion,
      })
      if (decision.allowed === false) {
        setResumedAt(undefined)
        const accountQueries = { queryKey: accountQueryKey }
        await queryClient.cancelQueries(accountQueries)
        clearSignupSource()
        queryClient.setQueriesData<ConsolePreference>(accountQueries, { ...decision, usage: false, enabledFrom: null })
      } else {
        await queryClient.cancelQueries({ queryKey, exact: true })
        queryClient.setQueryData<ConsolePreference>(queryKey, (cached) => ({
          ...decision,
          usage: cached?.usage ?? true,
          // Clearing a grant stops recording at once; a new grant waits for the next read.
          enabledFrom: decision.allowed === true ? (cached?.enabledFrom ?? null) : null,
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
        allowed: saving && pendingChoice.current ? pendingChoice.current.allowed : allowed,
        saving,
        save,
        loadError: query.isError ? 'Could not load your preference.' : null,
        saveError,
        refresh: () => {
          setResumedAt(undefined)
          void query.refetch()
        },
      }}
    >
      {children}
    </Preferences.Provider>
  )
}

function PreferenceSwitch({
  id,
  label,
  description,
  checked,
  choice,
  onChange,
}: {
  id: string
  label: string
  description: string
  checked: boolean
  choice: Choice | null
  onChange: (checked: boolean) => void
}) {
  const unavailable = !choice || choice.allowed === undefined
  return (
    <div className="mt-4 flex items-start justify-between gap-4">
      <div>
        <label htmlFor={id} className="text-body font-semibold">
          {label}
        </label>
        <p id={`${id}-scope`} className="mt-1 max-w-lg text-meta text-muted-foreground">
          {description}
        </p>
      </div>
      <div className="flex items-center gap-2">
        <span aria-live="polite" className="text-meta">
          {!choice
            ? 'Unavailable'
            : choice.saving
              ? 'Saving…'
              : unavailable
                ? choice.loadError || choice.saveError
                  ? 'Unavailable'
                  : 'Loading…'
                : checked
                  ? 'On'
                  : 'Off'}
        </span>
        <Switch
          id={id}
          aria-describedby={`${id}-scope`}
          checked={!unavailable && checked}
          disabled={unavailable || choice.saving}
          onCheckedChange={onChange}
        />
      </div>
    </div>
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
      <PreferenceSwitch
        id="product-analytics"
        label="Usage analytics"
        description="On by default. Shares Console and feature usage with PostHog and Google Analytics to help improve BoxLite. Turning it off stops all analytics for your account and the organizations you created."
        checked={choice?.allowed !== false}
        choice={choice}
        onChange={(on) => choice?.save(on ? null : false)}
      />
      <PreferenceSwitch
        id="session-recordings"
        label="Session recordings and error reports"
        description="Off by default. Shares masked session recordings and error reports with PostHog. Other members' sessions are recorded only if they turn this on too."
        checked={choice?.allowed === true}
        choice={choice}
        onChange={(on) => choice?.save(on ? true : null)}
      />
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
