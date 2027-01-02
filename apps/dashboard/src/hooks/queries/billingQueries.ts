/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { OrganizationWallet } from '@/billing-api/types/OrganizationWallet'
import type { SeriesGranularity } from '@/billing-api'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { OrganizationUserRoleEnum } from '@boxlite-ai/api-client'
import { useIsMutating, useQuery, type UseQueryOptions } from '@tanstack/react-query'
import { useAuth } from 'react-oidc-context'
import { useApi } from '../useApi'
import { useConfig } from '../useConfig'
import { queryKeys } from './queryKeys'
import { useOrganizationBillingPortalUrlQuery } from './useOrganizationBillingPortalUrlQuery'
import {
  useFetchOrganizationCheckoutUrlQuery,
  useIsOrganizationCheckoutUrlFetching,
} from './useOrganizationCheckoutUrlQuery'
import { useOrganizationInvoicesQuery } from './useOrganizationInvoicesQuery'
import { useOrganizationWalletTransactionsQuery } from './useOrganizationWalletTransactionsQuery'
import { useOrganizationPaymentMethodsQuery } from './useOrganizationPaymentMethodsQuery'
import { useOrganizationPlanQuery } from './useOrganizationPlanQuery'
import { useOrganizationWalletQuery } from './useOrganizationWalletQuery'
import { useUsageFundingSeriesQuery } from './useUsageFundingSeriesQuery'
import { useOrganizationConcurrencyQuery } from './useOrganizationConcurrencyQuery'
import { useOrganizationBoxUsageQuery } from './useOrganizationBoxUsageQuery'
import { GetOrganizationUsageConcurrencyGranularityEnum } from '@boxlite-ai/api-client'

function useSelectedOrgBillingScope() {
  const { selectedOrganization, authenticatedUserOrganizationMember } = useSelectedOrganization()
  const isOwner = authenticatedUserOrganizationMember?.role === OrganizationUserRoleEnum.OWNER

  return {
    organizationId: selectedOrganization?.id ?? '',
    enabled: Boolean(selectedOrganization && isOwner),
  }
}

export function useOwnerWalletQuery(
  queryOptions?: Omit<UseQueryOptions<OrganizationWallet>, 'queryKey' | 'queryFn' | 'enabled'>,
) {
  const scope = useSelectedOrgBillingScope()
  return useOrganizationWalletQuery({
    ...scope,
    ...queryOptions,
  })
}

export function useOwnerPlanQuery() {
  const scope = useSelectedOrgBillingScope()
  return useOrganizationPlanQuery(scope)
}

export function useOwnerTrialEligibilityQuery() {
  const { organizationId, enabled } = useSelectedOrgBillingScope()
  const { user } = useAuth()
  const { billingApi } = useApi()
  const { billingApiUrl } = useConfig()
  const subject = user?.profile.sub
  return useQuery({
    queryKey: queryKeys.organization.trialEligibility(organizationId, subject),
    queryFn: () => billingApi.getPlanTrialEligibility(organizationId),
    enabled: Boolean(enabled && subject && billingApiUrl),
    // An offer belongs to this owner and organization for this visit to Plans.
    placeholderData: undefined,
    staleTime: 0,
    gcTime: 0,
    refetchOnWindowFocus: false,
    retry: false,
  })
}

export function useOwnerBillingPortalUrlQuery() {
  const scope = useSelectedOrgBillingScope()
  return useOrganizationBillingPortalUrlQuery(scope)
}

// Mutation observers unmount on navigation. The shared cache retains the write
// until its response and any awaited account refreshes finish.
export function useBillingWritePending(
  operation: Parameters<typeof queryKeys.billing.write>[0],
  organizationId: string,
) {
  const count = useIsMutating({
    mutationKey: queryKeys.billing.write(operation),
    predicate: ({ state: { variables } }) =>
      typeof variables === 'object' &&
      variables !== null &&
      'organizationId' in variables &&
      variables.organizationId === organizationId,
  })
  return count > 0
}

export function useOwnerPaymentMethodsQuery() {
  const scope = useSelectedOrgBillingScope()
  const isChanging = useBillingWritePending('cards', scope.organizationId)
  return { ...useOrganizationPaymentMethodsQuery(scope), isChanging }
}

export function useFetchOwnerCheckoutUrlQuery() {
  const { organizationId } = useSelectedOrgBillingScope()
  const fetchCheckoutUrl = useFetchOrganizationCheckoutUrlQuery()
  return () => fetchCheckoutUrl(organizationId)
}

export function useIsOwnerCheckoutUrlFetching() {
  const { organizationId } = useSelectedOrgBillingScope()
  return useIsOrganizationCheckoutUrlFetching(organizationId)
}

/**
 * The billing history: every document kind Commerce mints, so a kind added
 * later appears here without a dashboard deploy.
 */
export function useOwnerInvoicesQuery(page?: number, perPage?: number) {
  const scope = useSelectedOrgBillingScope()
  return useOrganizationInvoicesQuery({
    ...scope,
    type: 'all',
    page,
    perPage,
  })
}

/**
 * Fetches wallet credit transactions for the selected organization owner.
 * Returns grants, expiries, purchases, and usage charges affecting the wallet balance.
 *
 * @param page - Page number for pagination
 * @param perPage - Number of items per page
 * @param enabled - Whether the query should run, defaults to true
 * @returns React Query result with paginated wallet transactions
 */
export function useOwnerWalletTransactionsQuery(page?: number, perPage?: number, enabled = true) {
  const scope = useSelectedOrgBillingScope()
  return useOrganizationWalletTransactionsQuery({
    organizationId: scope.organizationId,
    page,
    perPage,
    enabled: scope.enabled && enabled,
  })
}

export function useOwnerUsageSeriesQuery(granularity: SeriesGranularity, from: Date, to: Date, enabled = true) {
  const scope = useSelectedOrgBillingScope()
  return useUsageFundingSeriesQuery({
    organizationId: scope.organizationId,
    granularity,
    from,
    to,
    enabled: scope.enabled && enabled,
  })
}

export function useOwnerConcurrencyQuery(
  granularity: GetOrganizationUsageConcurrencyGranularityEnum,
  from: Date,
  to: Date,
  enabled = true,
) {
  const scope = useSelectedOrgBillingScope()
  return useOrganizationConcurrencyQuery({
    organizationId: scope.organizationId,
    granularity,
    from,
    to,
    enabled: scope.enabled && enabled,
  })
}

export function useOwnerBoxUsageQuery(params: { from: Date; to: Date; page?: number; pageSize?: number }) {
  const scope = useSelectedOrgBillingScope()
  return useOrganizationBoxUsageQuery({ ...scope, ...params })
}
