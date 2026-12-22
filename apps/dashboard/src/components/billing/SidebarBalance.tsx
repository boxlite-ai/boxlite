/* Copyright BoxLite AI, 2026 · SPDX-License-Identifier: AGPL-3.0 */
import { Link } from 'react-router-dom'
import { OrganizationUserRoleEnum } from '@boxlite-ai/api-client'
import { NavigationIcon } from '@/components/NavigationIcon'
import { Tooltip, TooltipContent, TooltipTrigger } from '@/components/ui/tooltip'
import { useOwnerPlanQuery, useOwnerWalletQuery } from '@/hooks/queries/billingQueries'
import { useConfig } from '@/hooks/useConfig'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { RoutePath } from '@/enums/RoutePath'
import { formatAmount } from '@/lib/utils'
import { balanceWarning } from './BalanceLowBanner'

/** Read-only shortcut to the existing organization billing page. */
export function SidebarBalance() {
  const config = useConfig()
  const { selectedOrganization, authenticatedUserOrganizationMember } = useSelectedOrganization()
  const wallet = useOwnerWalletQuery()
  const plan = useOwnerPlanQuery()
  if (
    !config.billingApiUrl ||
    !selectedOrganization ||
    authenticatedUserOrganizationMember?.role !== OrganizationUserRoleEnum.OWNER
  )
    return null

  const failed = wallet.isError || plan.isError
  const ready = wallet.isSuccess && plan.isSuccess && !wallet.isPlaceholderData && !plan.isPlaceholderData
  const currentPlan = plan.data?.status === 'canceled' ? null : plan.data
  const warning = ready ? balanceWarning(wallet.data, currentPlan) : null
  const remaining = plan.data?.quotaRemainingCents
  const total = plan.data?.includedQuotaCents
  const balance = wallet.data?.ongoingBalanceCents ?? 0
  const hasAllowance = currentPlan && (remaining === null || (remaining ?? 0) > 0)
  // Show the current funding source; a zero wallet beside a funded plan is noise.
  const showPlan = Boolean(balance >= 0 && hasAllowance)
  const amount = showPlan ? (remaining === null ? 'Unlimited' : formatAmount(remaining ?? 0)) : formatAmount(balance)
  const used = typeof total === 'number' && typeof remaining === 'number' ? Math.max(0, total - remaining) : null
  const percentUsed =
    used !== null && typeof total === 'number' && total > 0 ? Math.min(100, Math.round((used / total) * 100)) : null
  const status = failed
    ? 'Balance unavailable'
    : !ready
      ? 'Loading billing…'
      : warning?.level === 'overdrawn'
        ? 'Wallet overdrawn'
        : warning?.level === 'empty'
          ? 'No balance remaining'
          : warning && !showPlan
            ? 'Below auto-reload threshold'
            : null
  const note = status ?? (ready && !showPlan && currentPlan && !hasAllowance ? 'Plan used up · using wallet' : null)
  const attention = ready && warning && (!showPlan || warning.level === 'empty')

  const compactAmount = remaining === null && showPlan ? amount : `${amount} left`
  const funding = showPlan ? `${currentPlan?.planName} · ${compactAmount}` : `Wallet · ${amount} balance`
  const tooltip = [
    ready && funding,
    ready && showPlan && percentUsed !== null && `${percentUsed}% used`,
    note,
    'View billing',
  ]
    .filter(Boolean)
    .join(' · ')

  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <Link
          to={RoutePath.BILLING}
          aria-label={ready ? `View billing and balance, ${compactAmount}` : 'View billing and balance'}
          className="relative flex h-10 min-w-10 items-center justify-center gap-2 rounded-[9px] px-3 text-sidebar-foreground hover:bg-control-hover focus-visible:outline focus-visible:outline-2 focus-visible:outline-ring"
        >
          <NavigationIcon name="billing" selected={false} />
          {ready && (
            <span className="hidden max-w-[148px] truncate text-body font-semibold min-[1380px]:inline">
              {compactAmount}
            </span>
          )}
          {attention && <span className="absolute right-1 top-1 size-1.5 bg-warning" />}
        </Link>
      </TooltipTrigger>
      <TooltipContent side="bottom">{tooltip}</TooltipContent>
    </Tooltip>
  )
}
