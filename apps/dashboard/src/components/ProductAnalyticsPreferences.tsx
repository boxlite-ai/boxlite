/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { createContext, useContext, useEffect, useRef, useState, type ReactNode } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { useAuth } from 'react-oidc-context'
import { useApi } from '@/hooks/useApi'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useConfig } from '@/hooks/useConfig'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { ConsoleUsageEnabled, useConsoleAnalytics } from '@/hooks/useConsoleAnalytics'
import { useConsoleRecording } from '@/hooks/useConsoleRecording'
import { useConsoleIdentity } from '@/hooks/useConsoleIdentity'
import { useTagManager } from '@/hooks/useTagManager'
import { clearSignupSource, takeSignupSource } from '@/lib/signup-attribution'
import { clearWebsiteHubspotVisitor, takeWebsiteHubspotVisitor } from '@/lib/website-visitor'
import { Button } from '@/components/ui/button'
import { Switch } from '@/components/ui/switch'
import {
  analyticsNoticeVersion,
  type AnalyticsPreference,
  type AnalyticsSetting,
} from '../../../shared/console-analytics'

/** `usage` is false when the member or the organization creator turned analytics off. */
type ConsolePreference = AnalyticsPreference & {
  usage: boolean
  recordingEnabled: boolean
  reportsEnabled: boolean
  signupEnabled?: boolean
}
type Choice = {
  /** A false choice blocks all analytics at any notice version. */
  allowed: boolean | null | undefined
  recording: boolean
  reports: boolean
  signup: boolean
  saving: AnalyticsSetting | null
  loadError: string | null
  saveError: string | null
  save: (setting: AnalyticsSetting, enabled: boolean) => void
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
  const [saving, setSaving] = useState<AnalyticsSetting | null>(null)
  const [saveError, setSaveError] = useState<string | null>(null)
  const savingRef = useRef(false)
  const accountQueryKey = ['product-analytics', sub] as const
  const queryKey = [...accountQueryKey, organizationId] as const
  const query = useQuery({
    queryKey,
    queryFn: async ({ signal }): Promise<ConsolePreference> =>
      (
        await api.axiosInstance.get<ConsolePreference>(
          '/analytics/organizations/' + encodeURIComponent(organizationId) + '/consent',
          { signal },
        )
      ).data,
    retry: false,
    refetchOnMount: 'always',
  })
  const allowed = query.data?.allowed
  // Only the API knows the creator's choice, so usage always follows its latest answer.
  const usage = query.isError ? false : query.data?.usage
  const usageFrom = usage === undefined ? undefined : usage ? usageFromStart : null
  useConsoleAnalytics(organizationId, posthogEnabled ? usageFrom : null, sub)
  // Only fresh organization decisions can authorize replay, error reports or signup attribution.
  const ready = posthogEnabled && usage === true && query.isFetchedAfterMount
  const reports = ready && query.data?.reportsEnabled === true
  useConsoleRecording(organizationId, ready && query.data?.recordingEnabled === true, reports)
  useTagManager(usage)
  useConsoleIdentity(posthogEnabled ? usage : undefined)

  const signup = query.data?.signupEnabled
  useEffect(() => {
    const pending = query.isError || !query.isFetchedAfterMount || signup === undefined
    const allowed = pending ? undefined : ready && signup === true
    const source = takeSignupSource(sub, allowed)
    if (source) void api.axiosInstance.post('/analytics/signup-source', source, { timeout: 2000 }).catch(() => {})
    const hutk = takeWebsiteHubspotVisitor(sub, allowed)
    if (hutk) {
      const path = '/analytics/organizations/' + encodeURIComponent(organizationId) + '/hubspot-signup'
      void api.axiosInstance.post(path, { hutk }, { timeout: 5000 }).catch(() => {})
    }
  }, [api, sub, organizationId, ready, signup, query.isError, query.isFetchedAfterMount])

  const save = async (setting: AnalyticsSetting, enabled: boolean) => {
    if (savingRef.current) return
    savingRef.current = true
    setSaving(setting)
    setSaveError(null)
    try {
      const { data: decision } = await api.axiosInstance.put<AnalyticsPreference>('/analytics/preferences', {
        setting,
        enabled,
        version: analyticsNoticeVersion,
      })
      const accountQueries = { queryKey: accountQueryKey }
      await queryClient.cancelQueries(accountQueries)
      if (decision.allowed === false || decision.signup === false) {
        clearSignupSource()
        clearWebsiteHubspotVisitor()
      }
      // A cache write counts as a fetch after mount, even in a newly selected organization.
      // Hold pending signup sources until a scoped read confirms the creator's choice.
      queryClient.setQueriesData<ConsolePreference>(accountQueries, (cached) => {
        if (!cached) return
        return {
          ...decision,
          usage: decision.allowed !== false && cached.usage,
          recordingEnabled: false,
          reportsEnabled: false,
          signupEnabled: undefined,
        }
      })
      void queryClient.invalidateQueries(accountQueries)
    } catch {
      setSaveError('Could not confirm your preference. Check your connection and try again.')
    } finally {
      setSaving(null)
      savingRef.current = false
    }
  }
  return (
    <Preferences.Provider
      value={{
        allowed,
        recording: query.data?.recording === true,
        reports: query.data?.reports === true,
        signup: query.data?.signup === true,
        saving,
        save,
        loadError: query.isError ? 'Could not load your preference.' : null,
        saveError,
        refresh: () => void query.refetch(),
      }}
    >
      <ConsoleUsageEnabled.Provider value={ready}>{children}</ConsoleUsageEnabled.Provider>
    </Preferences.Provider>
  )
}

function PreferenceSwitch({
  id,
  label,
  description,
  checked,
  choice,
  setting,
  disabled,
}: {
  id: string
  label: string
  description: string
  checked: boolean
  choice: Choice | null
  setting: AnalyticsSetting
  disabled?: boolean
}) {
  const unavailable = !choice || choice.allowed === undefined
  return (
    <div className="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-3 gap-y-1 px-4 py-4 sm:px-5 sm:py-5">
      <label htmlFor={id} data-replay-label={label} className="text-body font-semibold">
        {label}
      </label>
      <p
        id={`${id}-scope`}
        className="col-span-2 row-start-2 max-w-2xl text-meta leading-relaxed text-muted-foreground sm:col-span-1"
      >
        {description}
      </p>
      <div className="col-start-2 row-start-1 flex items-center gap-2 sm:row-span-2">
        {choice && (
          <span aria-live="polite" className="text-meta text-muted-foreground">
            {choice.saving === setting
              ? 'Saving…'
              : unavailable
                ? choice.loadError || choice.saveError
                  ? 'Unavailable'
                  : 'Loading…'
                : checked
                  ? 'On'
                  : 'Off'}
          </span>
        )}
        <Switch
          id={id}
          aria-describedby={`${id}-scope`}
          checked={!unavailable && checked}
          disabled={unavailable || !!choice.saving || disabled}
          onCheckedChange={(enabled) => choice?.save(setting, enabled)}
        />
      </div>
    </div>
  )
}

export function ProductAnalyticsSettings() {
  usePageTitle('Privacy')
  return (
    <main data-analytics-preferences className="page-container max-w-5xl pb-6 pt-4 md:pt-[23px]">
      <header className="mb-6 space-y-2">
        <h1 className="resource-title" data-replay-label="Privacy">
          Privacy
        </h1>
        <p className="max-w-2xl text-body leading-relaxed text-muted-foreground">
          Your choices apply across your account. Turning a feature off also disables it for everyone in organizations
          you created. In other organizations, the creator can turn it off for you.
        </p>
      </header>
      <AnalyticsOptions />
    </main>
  )
}

function AnalyticsOptions() {
  const choice = useContext(Preferences)
  const error = choice?.saveError ?? choice?.loadError
  const usage = choice?.allowed !== false
  return (
    <section
      aria-labelledby="privacy-preferences"
      className="divide-y divide-border rounded-surface border border-border"
    >
      <div className="flex flex-wrap items-center justify-between gap-2 px-4 py-4 sm:px-5">
        <h2 id="privacy-preferences" className="text-body font-semibold">
          Analytics and reporting
        </h2>
        {!choice && <p className="text-meta text-muted-foreground">Unavailable in this environment</p>}
      </div>
      <PreferenceSwitch
        id="product-analytics"
        label="Usage analytics"
        description="On by default. Shares your name, email, sign-in method, signup date, organization count and ownership with PostHog, and Console, API and feature usage with PostHog and Google Analytics. Turning this off stops all analytics and keeps your other choices saved."
        checked={usage}
        choice={choice}
        setting="usage"
      />
      <PreferenceSwitch
        id="session-recordings"
        label="Session recordings"
        description="On by default with usage analytics. PostHog can replay clicks, navigation and selected Box settings. Free text, secrets and terminal content stay hidden."
        checked={usage && !!choice?.recording}
        disabled={!usage}
        choice={choice}
        setting="recording"
      />
      <PreferenceSwitch
        id="error-reports"
        label="Error reports"
        description="On by default with usage analytics. Shares the error type and Console page with PostHog. Error messages and stack traces stay hidden."
        checked={usage && !!choice?.reports}
        disabled={!usage}
        choice={choice}
        setting="reports"
      />
      <PreferenceSwitch
        id="signup-attribution"
        label="Signup attribution"
        description="On by default with usage analytics. Shares the referring site or campaign that led you to BoxLite with PostHog. If you came from boxlite.ai, also sends your account email to HubSpot to link your earlier visits."
        checked={usage && !!choice?.signup}
        disabled={!usage}
        choice={choice}
        setting="signup"
      />
      {choice && error && (
        <div className="flex flex-wrap items-center gap-2 p-4 sm:px-5">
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
