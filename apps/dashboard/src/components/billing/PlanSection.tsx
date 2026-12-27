/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ResourceErrorState, ResourceLoadingState } from '@/components/ResourceLayout'
import { CycleOverview } from '@/components/billing/CycleOverview'
import { Button } from '@/components/ui/button'
import { useOwnerPlanQuery, useOwnerWalletQuery } from '@/hooks/queries/billingQueries'
import { usePlansQuery } from '@/hooks/queries/usePlansQuery'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { OrganizationUserRoleEnum } from '@boxlite-ai/api-client'
import { CostOverTime } from './CostOverTime'

export function PlanSection({ onViewPlans, onViewWallet }: { onViewPlans: () => void; onViewWallet: () => void }) {
  const { selectedOrganization, authenticatedUserOrganizationMember } = useSelectedOrganization()
  const organizationPlanQuery = useOwnerPlanQuery()
  const walletQuery = useOwnerWalletQuery()
  const plansQuery = usePlansQuery()

  const organizationPlan = organizationPlanQuery.data
  // Use the catalogue to resolve the current account's price.
  const plans = plansQuery.data
  const wallet = walletQuery.data
  const activeCatalogPlan = plans?.find((plan) => plan.id === organizationPlan?.planId)

  // Account figures are owner-only; public plan comparisons live in Plans.
  const isOwner = authenticatedUserOrganizationMember?.role === OrganizationUserRoleEnum.OWNER

  const isError = organizationPlanQuery.isError || plansQuery.isError || walletQuery.isError

  const handleRetry = () => {
    organizationPlanQuery.refetch()
    plansQuery.refetch()
    walletQuery.refetch()
  }

  if (!selectedOrganization || !isOwner) {
    return (
      <div className="flex flex-wrap items-center justify-between gap-4">
        <p className="text-body text-muted-foreground">
          Only an organization owner can view billing details or manage the subscription.
        </p>
        <Button variant="outline" onClick={onViewPlans}>
          View plans
        </Button>
      </div>
    )
  }

  if (isError) {
    const retrying = organizationPlanQuery.isFetching || plansQuery.isFetching || walletQuery.isFetching
    return <ResourceErrorState title="Could not load billing details" retrying={retrying} onRetry={handleRetry} />
  }

  // Only an explicit null plan establishes that the wallet or free credits fund usage.
  const placeholder = organizationPlanQuery.isPlaceholderData || walletQuery.isPlaceholderData
  if (organizationPlan === undefined || !wallet || placeholder || plansQuery.isLoading) {
    return <ResourceLoadingState title="Loading billing…" />
  }

  return (
    <div className="flex flex-col gap-8">
      <CycleOverview
        wallet={wallet}
        organizationPlan={organizationPlan}
        catalogPlan={activeCatalogPlan}
        catalog={plans}
        organizationId={selectedOrganization.id}
        onViewPlans={onViewPlans}
        onViewWallet={onViewWallet}
      />
      <CostOverTime />
    </div>
  )
}
