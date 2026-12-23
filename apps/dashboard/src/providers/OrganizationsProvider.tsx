/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ReactNode, useCallback, useMemo, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { Organization } from '@boxlite-ai/api-client'
import { useAuth } from 'react-oidc-context'
import LoadingFallback from '@/components/LoadingFallback'
import { useApi } from '@/hooks/useApi'
import { OrganizationsContext, IOrganizationsContext } from '@/contexts/OrganizationsContext'
import { handleApiError } from '@/lib/error-handling'
import { LocalStorageKey } from '@/enums/LocalStorageKey'

type Props = {
  children: ReactNode
}

export function OrganizationsProvider(props: Props) {
  const { organizationsApi } = useApi()
  const subject = useAuth().user?.profile.sub

  const getOrganizations = useCallback(async () => {
    try {
      return (await organizationsApi.listOrganizations()).data
    } catch (error) {
      handleApiError(error, 'Failed to fetch your organizations')
      throw error
    }
  }, [organizationsApi])

  const list = useQuery({
    queryKey: ['users', 'organizations', subject],
    queryFn: getOrganizations,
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
}: Props & { initial: Organization[]; getOrganizations: () => Promise<Organization[]> }) {
  // Invitation acceptance updates the list and selection together. A deferred cache
  // notification would let selection fall back to the previous organization.
  const [organizations, setOrganizations] = useState(initial)
  const refreshOrganizations = useCallback(
    async (selectedOrganizationId?: string) => {
      const orgs = await getOrganizations()
      setOrganizations(orgs)
      if (selectedOrganizationId) {
        localStorage.setItem(LocalStorageKey.SelectedOrganizationId, selectedOrganizationId)
      }
    },
    [getOrganizations],
  )

  const contextValue = useMemo<IOrganizationsContext>(
    () => ({ organizations, refreshOrganizations }),
    [organizations, refreshOrganizations],
  )

  return <OrganizationsContext.Provider value={contextValue}>{children}</OrganizationsContext.Provider>
}
