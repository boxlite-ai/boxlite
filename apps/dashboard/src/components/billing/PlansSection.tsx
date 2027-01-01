/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { isLegacyStarter } from './planBenefits'
import { PlanComparison } from './PlanComparison'
import { SubscriptionCancellationAction } from './SubscriptionCancellation'
import { Button } from '@/components/ui/button'
import { ResourceLoadingState } from '@/components/ResourceLayout'
import { useOwnerPlanQuery, useOwnerTrialEligibilityQuery } from '@/hooks/queries/billingQueries'
import { usePlansQuery } from '@/hooks/queries/usePlansQuery'
import { useOrganizationBoxLimitsQuery } from '@/hooks/queries/useOrganizationBoxLimitsQuery'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { openHostedSignIn, prepareSignIn } from '@/lib/auth-session'
import { OrganizationUserRoleEnum } from '@boxlite-ai/api-client'
import { isAxiosError } from 'axios'
import { useAuth } from 'react-oidc-context'
import { useLocation } from 'react-router-dom'

function organizationLimits({ data, isError, isLoading }: ReturnType<typeof useOrganizationBoxLimitsQuery>) {
  if (isLoading) return 'Loading organization limits…'
  if (!data) return 'Organization limits unavailable.'

  function resource(limit: number, unit: string, name: string) {
    if (!Number.isFinite(limit)) return `${name} unknown`
    return limit > 0 ? `${limit} ${unit}` : `No ${name} cap`
  }
  const size = [
    resource(data.maxCpuPerBox, 'vCPU', 'CPU'),
    resource(data.maxMemoryPerBox, 'GiB memory', 'memory'),
    resource(data.maxDiskPerBox, 'GiB disk', 'disk'),
  ].join(' · ')
  return `${isError ? 'Last known organization' : 'Organization'} limits per Box · ${size}`
}

export function PlansSection() {
  const { selectedOrganization, authenticatedUserOrganizationMember } = useSelectedOrganization()
  const catalog = usePlansQuery()
  const limits = useOrganizationBoxLimitsQuery(selectedOrganization)
  const subscription = useOwnerPlanQuery()
  const eligibility = useOwnerTrialEligibilityQuery()
  const { signinRedirect } = useAuth()
  const location = useLocation()
  const canManage = Boolean(
    selectedOrganization && authenticatedUserOrganizationMember?.role === OrganizationUserRoleEnum.OWNER,
  )
  const loading = catalog.isLoading || (canManage && subscription.isLoading)
  const error = catalog.isError || (canManage && subscription.isError)
  const cause = eligibility.error?.cause
  const status = isAxiosError(cause) ? cause.response?.status : undefined
  const checkingTrials = canManage && eligibility.isFetching
  const trialOffers = canManage && eligibility.isSuccess && !checkingTrials ? eligibility.data : undefined
  function signInAgain() {
    const returnTo = location.pathname + location.search + location.hash
    prepareSignIn(returnTo)
    void openHostedSignIn(signinRedirect, returnTo)
  }
  return (
    <section className="plans-section">
      {!loading && !error && (
        <div className="mb-4 text-body">
          <p role="status">{organizationLimits(limits)}</p>
          <p className="text-muted-foreground">
            Running and stopped Boxes share one total limit. There is no separate cap on running Boxes.
          </p>
        </div>
      )}
      {!canManage && (
        <p className="mb-4 text-body text-muted-foreground">
          Ask your organization owner to check free trials or change plans.
        </p>
      )}
      {canManage && eligibility.isError && (
        <div role="alert" className="mb-4 flex flex-wrap items-center gap-2 text-body">
          {status === 403 ? (
            'Only an organization owner can check free trial eligibility.'
          ) : status === 401 ? (
            <>
              Sign in again to check free trial eligibility.
              <Button size="sm" variant="outline" onClick={signInAgain}>
                Sign in again
              </Button>
            </>
          ) : (
            <>
              Trial eligibility is temporarily unavailable.
              <Button size="sm" variant="outline" onClick={() => void eligibility.refetch()}>
                Retry trial eligibility
              </Button>
            </>
          )}
        </div>
      )}
      {error ? (
        <div role="alert" className="border border-border p-6">
          <p>Unable to load plans.</p>
          <Button
            variant="outline"
            className="mt-3"
            onClick={() => {
              catalog.refetch()
              if (canManage) subscription.refetch()
            }}
          >
            Retry
          </Button>
        </div>
      ) : loading ? (
        <ResourceLoadingState title="Loading plans…" />
      ) : (
        <PlanComparison
          plans={catalog.data?.filter((plan) => plan.selfServe || isLegacyStarter(plan)) ?? []}
          organizationPlan={canManage ? subscription.data : undefined}
          canManage={canManage}
          trialOffers={trialOffers}
          checkingTrials={checkingTrials}
          subscriptionAction={
            canManage && subscription.data && selectedOrganization ? (
              <SubscriptionCancellationAction
                plan={subscription.data}
                organizationId={selectedOrganization.id}
                compact
              />
            ) : undefined
          }
        />
      )}
    </section>
  )
}
