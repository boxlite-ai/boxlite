/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { TabIcon } from '@/components/ui/TabIcon'
import { ResourceErrorNotice, ResourceSectionHeading } from '@/components/ResourceLayout'
import { Button } from '@/components/ui/button'
import { Building2, Check, Copy } from '@/components/ui/icon'
import { Input } from '@/components/ui/input'
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '@/components/ui/select'
import { ToggleGroup, ToggleGroupItem } from '@/components/ui/toggle-group'
import { useApi } from '@/hooks/useApi'
import { useConfig } from '@/hooks/useConfig'
import { useOrganizations } from '@/hooks/useOrganizations'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { openHostedSignIn, prepareSignIn } from '@/lib/auth-session'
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
import React, { useEffect, useState } from 'react'
import { useAuth } from 'react-oidc-context'
import { toast } from 'sonner'
import { useCopyToClipboard } from 'usehooks-ts'
import { Navigate, useLocation, useSearchParams } from 'react-router-dom'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import OrganizationMembers from './OrganizationMembers'
import { RoutePath } from '@/enums/RoutePath'
import { usePageTitle } from '@/hooks/usePageTitle'

const DEFAULT_ORGANIZATION_DISPLAY_NAME = 'Personal Project'
const FIELD_ROW = 'grid min-w-0 items-center gap-3 p-4 sm:grid-cols-[2fr_3fr] sm:gap-6 sm:p-5'
const SECTION_HEADING = 'mb-0 px-4 py-4 sm:px-5'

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
    <div className="flex min-w-0 items-center rounded-control border border-input bg-card">
      <input
        aria-label={label}
        title={value}
        value={value}
        readOnly
        className="h-11 min-w-0 flex-1 truncate rounded-control bg-transparent px-3 font-mono text-body text-foreground outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring sm:h-9"
      />
      <Button
        type="button"
        variant="quiet"
        size="icon"
        title="Copy"
        aria-label={`Copy ${label}`}
        onClick={async () => {
          if (await copyToClipboard(value)) toast.success('Copied to clipboard')
          else toast.error('Could not copy to clipboard')
        }}
        className="size-11 sm:size-9"
      >
        {copied === value ? <Check className="size-4" /> : <Copy className="size-4" />}
      </Button>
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
          <ToggleGroupItem key={value} value={value} aria-label={label} title={label} className="size-9 p-0">
            {Icon ? (
              <Icon className="size-4" weight="fill" aria-hidden />
            ) : (
              <img src="/icon.svg" alt="" className="size-4 [color-scheme:light] dark:[color-scheme:dark]" />
            )}
          </ToggleGroupItem>
        ))}
      </ToggleGroup>
      <Select value={channel} onValueChange={selectChannel}>
        <SelectTrigger aria-label="Referral channel" className="h-11 sm:h-9 [@container(min-width:21rem)]:hidden">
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
    void openHostedSignIn(signinRedirect, returnTo)
  }

  return (
    <div
      role="alert"
      className="flex flex-wrap items-center justify-between gap-2 rounded-surface border border-border p-4 text-body sm:p-5"
    >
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
  const count = useQuery({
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
    <section aria-label="Referrals" className="divide-y divide-border rounded-surface border border-border">
      <ResourceSectionHeading title="Referrals" className={SECTION_HEADING} />
      <div className={FIELD_ROW}>
        <div className="space-y-1">
          <div className="text-body font-semibold">Referral link</div>
          <p className="text-meta leading-relaxed text-muted-foreground">Choose a channel and copy your link.</p>
          {count.isSuccess && (
            <p className="pt-2 text-meta leading-relaxed text-muted-foreground">
              <strong className="font-semibold text-foreground">
                {count.data} {count.data === 1 ? 'organization' : 'organizations'}
              </strong>{' '}
              referred across all channels.
            </p>
          )}
          {count.isError && (
            <div role="alert" className="flex flex-wrap items-center gap-2 text-meta text-muted-foreground">
              Could not load referral count.
              <Button
                type="button"
                variant="outline"
                size="sm"
                aria-label="Retry referral count"
                onClick={() => void count.refetch()}
              >
                Retry
              </Button>
            </div>
          )}
        </div>
        {referral.data ? (
          <div className="min-w-0 space-y-3 [container-type:inline-size]">
            <ReferralChannelSelector channel={channel} onChannelChange={setChannel} />
            <CopyableOrganizationValue label="Referral Link" value={buildReferralLink(referral.data, channel, name)} />
          </div>
        ) : (
          <div role="status" className="text-body text-muted-foreground">
            Loading referral link…
          </div>
        )}
      </div>
    </section>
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
  const [refreshFailed, setRefreshFailed] = useState(false)
  const [refreshing, setRefreshing] = useState(false)

  useEffect(() => {
    setOrganizationName(getOrganizationDisplayName(selectedOrganization?.name))
  }, [selectedOrganization?.name])

  if (!selectedOrganization) {
    return null
  }

  const isOwner =
    organizationMembersStatus === 'ready' &&
    authenticatedUserOrganizationMember?.role === OrganizationUserRoleEnum.OWNER
  const trimmedOrganizationName = organizationName.trim()
  const currentOrganizationDisplayName = getOrganizationDisplayName(selectedOrganization.name)
  const organizationNameChanged =
    trimmedOrganizationName.length > 0 && trimmedOrganizationName !== currentOrganizationDisplayName

  const refreshName = async () => {
    setRefreshing(true)
    try {
      await refreshOrganizations()
      setRefreshFailed(false)
    } catch {
      setRefreshFailed(true)
    } finally {
      setRefreshing(false)
    }
  }

  const handleRenameOrganization = async () => {
    if (!isOwner || !organizationNameChanged || renamingOrganization || refreshFailed || refreshing) {
      return
    }

    setRenamingOrganization(true)
    try {
      await axiosInstance.patch(`/organizations/${selectedOrganization.id}/name`, { name: trimmedOrganizationName })
      toast.success('Organization renamed successfully')
      setOrganizationName(trimmedOrganizationName)
      await refreshName()
    } catch (error) {
      handleApiError(error, 'Failed to rename organization')
    } finally {
      setRenamingOrganization(false)
    }
  }

  const details = (
    <section aria-label="Organization details" className="divide-y divide-border rounded-surface border border-border">
      <ResourceSectionHeading title="Organization details" className={SECTION_HEADING} />
      <div className={FIELD_ROW}>
        <div>
          <label htmlFor="organization-name" className="text-body font-semibold">
            Organization name
          </label>
          <p className="mt-1 text-meta leading-relaxed text-muted-foreground">Your organization’s public name.</p>
        </div>
        <div className="flex min-w-0 items-center gap-2">
          <Input
            id="organization-name"
            value={organizationName}
            onChange={(e) => setOrganizationName(e.target.value)}
            readOnly={!isOwner}
            disabled={renamingOrganization || refreshing || refreshFailed}
            className="h-11 flex-1 bg-card sm:h-[38px]"
          />
          {isOwner && (
            <Button
              className="h-11 sm:h-[38px]"
              type="button"
              onClick={handleRenameOrganization}
              disabled={!organizationNameChanged || renamingOrganization || refreshing || refreshFailed}
            >
              {renamingOrganization ? 'Saving…' : 'Save'}
            </Button>
          )}
        </div>
      </div>

      {refreshFailed && (
        <ResourceErrorNotice
          title="Name saved. Could not refresh organizations."
          onRetry={refreshName}
          retrying={refreshing}
        />
      )}
      <div className={FIELD_ROW}>
        <div>
          <div className="text-body font-semibold">Organization ID</div>
          <p className="mt-1 text-meta leading-relaxed text-muted-foreground">
            Use this ID in CLI commands and API requests.
          </p>
        </div>
        <CopyableOrganizationValue label="Organization ID" value={selectedOrganization.id} />
      </div>
    </section>
  )
  return (
    <>
      {details}
      {isOwner && billingApiUrl && <OrganizationReferralLink organizationId={selectedOrganization.id} />}
    </>
  )
}

const OrganizationSettings: React.FC = () => {
  usePageTitle('Organization settings')
  const { selectedOrganization } = useSelectedOrganization()
  const [searchParams, setSearchParams] = useSearchParams()
  const selectedTab = searchParams.get('tab')
  const tab = selectedTab === 'member' ? 'member' : 'general'

  if (selectedTab === 'ci') return <Navigate to={RoutePath.CI_CONNECTS} replace />

  if (!selectedOrganization) return null

  return (
    <main className="page-container pb-6 pt-4 md:pt-[23px]">
      <header className="resource-page-header">
        <h1 className="resource-title">Organization settings</h1>
        <p className="flex min-w-0 items-center gap-2 text-body text-muted-foreground">
          <Building2 aria-hidden="true" className="size-4 shrink-0" />
          <span className="min-w-0 [overflow-wrap:anywhere]">
            {getOrganizationDisplayName(selectedOrganization.name)}
          </span>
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
        </TabsList>
        <TabsContent value="general" className="space-y-5 pt-6">
          <OrganizationGeneral key={selectedOrganization.id} />
        </TabsContent>
        <TabsContent value="member" className="pt-6">
          <OrganizationMembers key={selectedOrganization.id} />
        </TabsContent>
      </Tabs>
    </main>
  )
}

export default OrganizationSettings
