/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BoxliteError } from '@/api/errors'
import { ProductAnalyticsSettings } from '@/components/ProductAnalyticsPreferences'
import { TabIcon } from '@/components/ui/TabIcon'
import { AsciiButton } from '@/components/ascii'
import { ResourceSectionHeading } from '@/components/ResourceLayout'
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '@/components/ui/select'
import { ToggleGroup, ToggleGroupItem } from '@/components/ui/toggle-group'
import { useApi } from '@/hooks/useApi'
import { useConfig } from '@/hooks/useConfig'
import { useOrganizations } from '@/hooks/useOrganizations'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { prepareSignIn } from '@/lib/auth-session'
import { handleApiError } from '@/lib/error-handling'
import { REFERRAL_CODE_PARAM } from '@/lib/referral'
import { OrganizationUserRoleEnum } from '@boxlite-ai/api-client'
import {
  DiscordLogoIcon,
  LinkedinLogoIcon,
  RedditLogoIcon,
  TelegramLogoIcon,
  ThreadsLogoIcon,
  XLogoIcon,
  YoutubeLogoIcon,
} from '@phosphor-icons/react'
import { useQuery } from '@tanstack/react-query'
import { isAxiosError } from 'axios'
import { ArrowUpRight, Check, Copy } from '@/components/ui/icon'
import { Button } from '@/components/ui/button'
import React, { useEffect, useState } from 'react'
import { useAuth } from 'react-oidc-context'
import { toast } from 'sonner'
import { useCopyToClipboard } from 'usehooks-ts'
import { useLocation, useSearchParams } from 'react-router-dom'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import OrganizationMembers from './OrganizationMembers'
import { Navigate } from 'react-router-dom'
import { RoutePath } from '@/enums/RoutePath'
import { usePageTitle } from '@/hooks/usePageTitle'

const DEFAULT_ORGANIZATION_DISPLAY_NAME = 'Default Organization'

const AMBASSADOR_TAG = 'ambassador'
const DEFAULT_REFERRAL_CHANNEL = 'boxlite'
const REFERRAL_CHANNELS = [
  { value: DEFAULT_REFERRAL_CHANNEL, label: 'BoxLite', Icon: null },
  { value: 'x', label: 'X', Icon: XLogoIcon },
  { value: 'youtube', label: 'YouTube', Icon: YoutubeLogoIcon },
  { value: 'discord', label: 'Discord', Icon: DiscordLogoIcon },
  { value: 'linkedin', label: 'LinkedIn', Icon: LinkedinLogoIcon },
  { value: 'threads', label: 'Threads', Icon: ThreadsLogoIcon },
  { value: 'telegram', label: 'Telegram', Icon: TelegramLogoIcon },
  { value: 'reddit', label: 'Reddit', Icon: RedditLogoIcon },
] as const

type ReferralChannel = (typeof REFERRAL_CHANNELS)[number]['value']

const getOrganizationDisplayName = (name?: string) => {
  if (!name) return DEFAULT_ORGANIZATION_DISPLAY_NAME
  return name
}

function CopyableOrganizationValue({ label, value }: { label: string; value: string }) {
  const [copied, copyToClipboard] = useCopyToClipboard()

  return (
    <div className="flex min-w-0 items-center rounded-control border border-border bg-card pr-1">
      <input
        aria-label={label}
        title={value}
        value={value}
        readOnly
        className="min-w-0 w-full truncate bg-transparent px-[14px] py-[11px] font-mono text-body text-foreground outline-none focus-visible:ring-1 focus-visible:ring-inset focus-visible:ring-ring"
      />
      <button
        type="button"
        title="Copy"
        aria-label={`Copy ${label}`}
        onClick={async () => {
          if (await copyToClipboard(value)) toast.success('Copied to clipboard')
          else toast.error('Could not copy to clipboard')
        }}
        className="flex-none px-2 text-muted-foreground hover:text-foreground focus-visible:outline focus-visible:outline-2 focus-visible:outline-ring"
      >
        {copied === value ? <Check className="size-4" /> : <Copy className="size-4" />}
      </button>
    </div>
  )
}

function buildReferralLink(code: string, channel: ReferralChannel, ambassadorName: unknown): string {
  const url = new URL(window.location.origin)
  if (channel !== DEFAULT_REFERRAL_CHANNEL) url.searchParams.set('utm_source', channel)
  url.searchParams.set('utm_medium', 'referral')
  url.searchParams.set('utm_campaign', 'ambassador-program')
  url.searchParams.set('utm_content', code.toLowerCase())
  url.searchParams.set(REFERRAL_CODE_PARAM, code)
  if (typeof ambassadorName === 'string' && ambassadorName.trim()) {
    url.searchParams.set('ambassador_name', ambassadorName)
  }
  return url.href
}

function ReferralChannelSelector({
  channel,
  onChannelChange,
}: {
  channel: ReferralChannel
  onChannelChange: (channel: ReferralChannel) => void
}) {
  const selectChannel = (value: string) => {
    const option = REFERRAL_CHANNELS.find((item) => item.value === value)
    if (option) onChannelChange(option.value)
  }

  return (
    <>
      <ToggleGroup
        type="single"
        role="radiogroup"
        aria-label="Referral channel"
        value={channel}
        onValueChange={selectChannel}
        variant="outline"
        spacing={1.5}
        className="hidden [@container(min-width:21rem)]:flex"
      >
        {REFERRAL_CHANNELS.map(({ value, label, Icon }) => (
          <ToggleGroupItem key={value} value={value} aria-label={label} className="size-9 p-0">
            {Icon ? (
              <Icon className="size-4" weight="fill" aria-hidden />
            ) : (
              <img src="/icon.svg" alt="" className="size-4 [color-scheme:light] dark:[color-scheme:dark]" />
            )}
          </ToggleGroupItem>
        ))}
      </ToggleGroup>
      <Select value={channel} onValueChange={selectChannel}>
        <SelectTrigger aria-label="Referral channel" size="sm" className="[@container(min-width:21rem)]:hidden">
          <SelectValue />
        </SelectTrigger>
        <SelectContent>
          {REFERRAL_CHANNELS.map(({ value, label }) => (
            <SelectItem key={value} value={value}>
              {label}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
    </>
  )
}

function ReferralLoadError({ error, retry }: { error: Error; retry: () => void }) {
  const { signinRedirect } = useAuth()
  const location = useLocation()
  const status = isAxiosError(error.cause) ? error.cause.response?.status : undefined
  if (status === 403) return null

  function signInAgain() {
    const returnTo = location.pathname + location.search + location.hash
    prepareSignIn(returnTo)
    void signinRedirect({ state: { returnTo } })
  }

  return (
    <div role="alert" className="flex items-center justify-between gap-2 border-t border-border px-5 py-5 text-body">
      Could not load referral link.
      <Button type="button" variant="ghost" size="sm" onClick={status === 401 ? signInAgain : retry}>
        {status === 401 ? 'Sign in again' : 'Retry'}
      </Button>
    </div>
  )
}

function OrganizationReferralLink({ organizationId }: { organizationId: string }) {
  const api = useApi()
  const { user } = useAuth()
  const [channel, setChannel] = useState<ReferralChannel>(DEFAULT_REFERRAL_CHANNEL)
  const subject = user?.profile.sub
  const ambassador = useQuery({
    queryKey: queryKeys.billing.organizationTag(organizationId, AMBASSADOR_TAG, subject),
    queryFn: ({ signal }) => api.billingApi.getOrganizationTag(organizationId, AMBASSADOR_TAG, signal),
    enabled: Boolean(subject),
    placeholderData: undefined,
    staleTime: 0,
    gcTime: 0,
    retry: false,
  })
  const tag = ambassador.data
  const isAmbassador = ambassador.isSuccess && tag?.tag === AMBASSADOR_TAG
  const referral = useQuery({
    queryKey: queryKeys.billing.referralCode(organizationId, subject),
    queryFn: ({ signal }) => api.billingApi.getOrganizationReferralCode(organizationId, signal),
    enabled: isAmbassador,
    placeholderData: undefined,
    retry: false,
  })
  const invites = useQuery({
    queryKey: queryKeys.organization.referralCount(organizationId, subject),
    queryFn: ({ signal }) => api.getOrganizationReferralCount(organizationId, signal),
    enabled: isAmbassador,
    placeholderData: undefined,
    staleTime: 0,
    retry: false,
  })

  if (ambassador.isError) {
    return <ReferralLoadError error={ambassador.error} retry={() => void ambassador.refetch()} />
  }
  if (!isAmbassador) return null
  if (referral.isError) {
    return <ReferralLoadError error={referral.error} retry={() => void referral.refetch()} />
  }
  const profile = tag.tagInfo.ambassador
  const name = profile && typeof profile === 'object' && 'name' in profile ? profile.name : undefined

  return (
    <div className="grid items-center gap-4 border-t border-border px-5 py-5 sm:grid-cols-2">
      <div>
        <div className="text-body font-semibold">Referral Link</div>
        <p className="mt-1 text-meta leading-relaxed text-muted-foreground">
          Share your organization's referral link to invite others to BoxLite.
        </p>
      </div>
      {referral.data ? (
        <div className="min-w-0 space-y-2 [container-type:inline-size]">
          <CopyableOrganizationValue label="Referral Link" value={buildReferralLink(referral.data, channel, name)} />
          <ReferralChannelSelector channel={channel} onChannelChange={setChannel} />
        </div>
      ) : (
        <div
          role="status"
          className="rounded-control border border-border bg-card px-[14px] py-[11px] text-body text-muted-foreground"
        >
          Loading referral link…
        </div>
      )}
      {invites.isSuccess && (
        <p className="text-balance text-meta tracking-tight text-muted-foreground sm:col-span-2 sm:text-body sm:tracking-normal">
          You&apos;ve successfully invited <strong className="text-foreground">{invites.data}</strong> users to Boxlite.
        </p>
      )}
      {invites.isError && (
        <div role="alert" className="flex items-center gap-2 text-body text-muted-foreground sm:col-span-2">
          Could not load invite count.
          <Button
            type="button"
            variant="ghost"
            size="sm"
            aria-label="Retry invite count"
            onClick={() => void invites.refetch()}
          >
            Retry
          </Button>
        </div>
      )}
    </div>
  )
}

const OrganizationGeneral: React.FC = () => {
  const { axiosInstance } = useApi()
  const { billingApiUrl } = useConfig()
  const { refreshOrganizations } = useOrganizations()
  const { selectedOrganization, authenticatedUserOrganizationMember, organizationMembersStatus } =
    useSelectedOrganization()

  const [organizationName, setOrganizationName] = useState('')
  const [renamingOrganization, setRenamingOrganization] = useState(false)

  useEffect(() => {
    setOrganizationName(getOrganizationDisplayName(selectedOrganization?.name))
  }, [selectedOrganization?.name])

  if (!selectedOrganization) {
    return null
  }

  const isOwner = authenticatedUserOrganizationMember?.role === OrganizationUserRoleEnum.OWNER
  const trimmedOrganizationName = organizationName.trim()
  const currentOrganizationDisplayName = getOrganizationDisplayName(selectedOrganization.name)
  const organizationNameChanged =
    trimmedOrganizationName.length > 0 && trimmedOrganizationName !== currentOrganizationDisplayName

  const handleRenameOrganization = async () => {
    if (!isOwner || !organizationNameChanged) {
      return
    }

    setRenamingOrganization(true)
    try {
      await axiosInstance.patch(`/organizations/${selectedOrganization.id}/name`, { name: trimmedOrganizationName })
      toast.success('Organization renamed successfully')
      await refreshOrganizations(selectedOrganization.id)
    } catch (error) {
      handleApiError(error, 'Failed to rename organization')
    } finally {
      setRenamingOrganization(false)
    }
  }

  const inputClass =
    'w-full rounded-control border border-border bg-card px-[14px] py-[11px] font-sans text-body text-foreground outline-none focus:border-brand disabled:opacity-60'

  return (
    <div className="rounded-surface border border-border">
      <ResourceSectionHeading title="Organization details" className="mb-0 border-b border-border px-5 py-4" />

      {/* name */}
      <div className="grid items-center gap-4 border-b border-border px-5 py-5 sm:grid-cols-2">
        <div>
          <label htmlFor="organization-name" className="text-body font-semibold">
            Organization name
          </label>
          <p className="mt-1 text-meta text-muted-foreground">The public name of your organization.</p>
        </div>
        <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
          <input
            id="organization-name"
            value={organizationName}
            onChange={(e) => setOrganizationName(e.target.value)}
            readOnly={!isOwner}
            disabled={renamingOrganization}
            className={inputClass}
          />
          {isOwner && (
            <AsciiButton
              variant="primary"
              type="button"
              onClick={handleRenameOrganization}
              disabled={!organizationNameChanged || renamingOrganization}
            >
              Save
            </AsciiButton>
          )}
        </div>
      </div>

      {/* id */}
      <div className="grid items-center gap-4 px-5 py-5 sm:grid-cols-2">
        <div>
          <div className="text-body font-semibold">Organization ID</div>
          <p className="mt-1 text-meta leading-relaxed text-muted-foreground">
            The unique identifier of your organization. Used in CLI and API calls.
          </p>
        </div>
        <CopyableOrganizationValue label="Organization ID" value={selectedOrganization.id} />
      </div>
      {organizationMembersStatus === 'ready' && isOwner && billingApiUrl && (
        <OrganizationReferralLink organizationId={selectedOrganization.id} />
      )}
    </div>
  )
}

function WebhookSettings({ organizationId }: { organizationId: string }) {
  const { webhooksApi } = useApi()
  const pendingTab = React.useRef<Window | null>(null)
  const [opening, setOpening] = useState(false)
  const [error, setError] = useState<'blocked' | 'disabled' | 'forbidden' | 'failed' | null>(null)

  useEffect(() => {
    return () => {
      pendingTab.current?.close()
      pendingTab.current = null
    }
  }, [])

  async function openPortal() {
    if (pendingTab.current) return
    // Open during the click so the browser allows the tab while we fetch a single-use link.
    const tab = window.open('about:blank', '_blank')
    if (!tab) {
      setError('blocked')
      return
    }
    pendingTab.current = tab
    setOpening(true)
    setError(null)
    try {
      tab.opener = null
      const { data } = await webhooksApi.webhookControllerGetAppPortalAccess(organizationId)
      if (pendingTab.current !== tab || tab.closed) return
      const url = new URL(data.url)
      if (url.protocol !== 'https:') throw new Error('Invalid portal URL')
      tab.location.replace(url.href)
    } catch (cause) {
      tab.close()
      if (cause instanceof BoxliteError && cause.statusCode === 403) setError('forbidden')
      else if (cause instanceof BoxliteError && cause.code === 'webhooks_disabled') setError('disabled')
      else setError('failed')
    } finally {
      pendingTab.current = null
      setOpening(false)
    }
  }

  if (error === 'disabled' || error === 'forbidden') {
    return (
      <p role="alert" className="text-meta text-muted-foreground">
        {error === 'forbidden'
          ? 'You no longer have access to manage webhooks.'
          : 'Webhooks are disabled on this deployment.'}
      </p>
    )
  }

  return (
    <section aria-labelledby="webhook" className="rounded-surface border border-border p-5">
      <h2 id="webhook" className="text-em font-semibold">
        Webhook
      </h2>
      <div className="mt-4 flex flex-col items-start justify-between gap-4 sm:flex-row">
        <div>
          <h3 className="text-body font-semibold">Event subscriptions</h3>
          <p className="mt-1 max-w-lg text-meta text-muted-foreground">
            Manage endpoints, choose which Box and volume events to receive, and review delivery attempts.
          </p>
        </div>
        <Button type="button" variant="outline" onClick={openPortal} disabled={opening} aria-busy={opening}>
          {opening ? 'Opening…' : 'Open Svix Portal'}
          <ArrowUpRight aria-hidden />
          <span className="sr-only"> in a new tab</span>
        </Button>
      </div>
      {error && (
        <p role="alert" className="mt-2 text-meta text-destructive">
          {error === 'blocked'
            ? 'Allow pop-ups for this site and try again.'
            : 'Could not open the Svix portal. Please try again.'}
        </p>
      )}
    </section>
  )
}

const OrganizationSettings: React.FC = () => {
  usePageTitle('Organization')
  const { webhooksEnabled } = useConfig()
  const { selectedOrganization, authenticatedUserOrganizationMember, organizationMembersStatus } =
    useSelectedOrganization()
  const canManageWebhooks =
    webhooksEnabled === true &&
    organizationMembersStatus === 'ready' &&
    authenticatedUserOrganizationMember?.role === OrganizationUserRoleEnum.OWNER
  const [searchParams, setSearchParams] = useSearchParams()
  const selectedTab = searchParams.get('tab')
  const tab = selectedTab === 'member' || selectedTab === 'settings' ? selectedTab : 'general'

  if (searchParams.get('tab') === 'ci') return <Navigate to={RoutePath.CI_CONNECTS} replace />

  if (!selectedOrganization) return null

  return (
    <div className="page-container pb-6 pt-4 md:pt-[23px]">
      <header className="resource-page-header">
        <h1 className="resource-title">Organization</h1>
        <p className="min-w-0 break-words text-body text-muted-foreground">
          Manage settings and members for <span>{getOrganizationDisplayName(selectedOrganization.name)}</span>.
        </p>
      </header>
      <Tabs
        value={tab}
        onValueChange={(value) => {
          const next = new URLSearchParams(searchParams)
          if (value !== 'general') next.set('tab', value)
          else next.delete('tab')
          setSearchParams(next)
        }}
        className="gap-0"
      >
        <TabsList variant="underline" aria-label="Organization settings">
          <TabsTrigger value="general">
            <TabIcon name="settings" />
            General
          </TabsTrigger>
          <TabsTrigger value="member">
            <TabIcon name="members" />
            Members
          </TabsTrigger>
          <TabsTrigger value="settings">Settings</TabsTrigger>
        </TabsList>
        <TabsContent value="general" className="pt-6">
          <OrganizationGeneral key={selectedOrganization.id} />
        </TabsContent>
        <TabsContent value="settings" className="space-y-5 pt-6">
          <ProductAnalyticsSettings />
          {canManageWebhooks && (
            <WebhookSettings key={selectedOrganization.id} organizationId={selectedOrganization.id} />
          )}
        </TabsContent>
        <TabsContent value="member" className="pt-6">
          <OrganizationMembers key={selectedOrganization.id} />
        </TabsContent>
      </Tabs>
    </div>
  )
}

export default OrganizationSettings
