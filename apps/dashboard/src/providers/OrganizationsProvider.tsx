/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ReactNode, useCallback, useMemo, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { Organization } from '@boxlite-ai/api-client'
import { nanoid } from 'nanoid'
import { useAuth } from 'react-oidc-context'
import LoadingFallback from '@/components/LoadingFallback'
import { useApi } from '@/hooks/useApi'
import { useLatestRequest } from '@/hooks/useLatestRequest'
import { OrganizationsContext, IOrganizationsContext } from '@/contexts/OrganizationsContext'
import { handleApiError } from '@/lib/error-handling'
import { LocalStorageKey } from '@/enums/LocalStorageKey'

type Props = {
  children: ReactNode
}

export function OrganizationsProvider(props: Props) {
  const { organizationsApi } = useApi()
  const subject = useAuth().user?.profile.sub
  // A new visit must not join a pending read from an earlier client for the same account.
  const [visit] = useState(() => nanoid())
  const startRead = useLatestRequest()

  const getOrganizations = useCallback(
    async (isCurrent: () => boolean) => {
      try {
        return (await organizationsApi.listOrganizations()).data
      } catch (error) {
        if (isCurrent()) handleApiError(error, 'Failed to fetch your organizations')
        throw error
      }
    },
    [organizationsApi],
  )

  const list = useQuery({
    queryKey: ['users', 'organizations', subject, visit],
    queryFn: () => getOrganizations(startRead()),
    placeholderData: undefined,
    refetchOnMount: 'always',
    staleTime: Infinity,
    gcTime: 0,
    retry: false,
  })

  // A cached membership list cannot admit this mount, even for the same subject.
  if (!list.isFetchedAfterMount || list.isPending) return <LoadingFallback />
  if (list.isError) throw list.error
  return <OrganizationList initial={list.data} getOrganizations={getOrganizations} {...props} />
}

function OrganizationList({
  initial,
  getOrganizations,
  children,
}: Props & { initial: Organization[]; getOrganizations: (isCurrent: () => boolean) => Promise<Organization[]> }) {
  // Invitation acceptance updates the list and selection together. A deferred cache
  // notification would let selection fall back to the previous organization.
  const [organizations, setOrganizations] = useState(initial)
  const startRefresh = useLatestRequest()
  const refreshOrganizations = useCallback(
    async (selectedOrganizationId?: string) => {
      const isCurrent = startRefresh()
      const orgs = await getOrganizations(isCurrent)
      if (!isCurrent()) return
      setOrganizations(orgs)
      if (selectedOrganizationId) {
        localStorage.setItem(LocalStorageKey.SelectedOrganizationId, selectedOrganizationId)
      }
    },
    [getOrganizations, startRefresh],
  )

  const contextValue = useMemo<IOrganizationsContext>(
    () => ({ organizations, refreshOrganizations }),
    [organizations, refreshOrganizations],
  )

  return <OrganizationsContext.Provider value={contextValue}>{children}</OrganizationsContext.Provider>
}
