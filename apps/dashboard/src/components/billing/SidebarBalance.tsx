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

function useBillingSummary() {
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
  const ready = !failed && wallet.isSuccess && plan.isSuccess && !wallet.isPlaceholderData && !plan.isPlaceholderData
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
  const tooltip = [ready && funding, ready && showPlan && percentUsed !== null && `${percentUsed}% used`, note]
    .filter(Boolean)
    .join(' · ')
  return { amount: ready ? compactAmount : undefined, attention, tooltip }
}

/** Billing stays reachable even when the selected organization has no visible balance. */
export function SidebarBalance({ active = false }: { active?: boolean }) {
  const summary = useBillingSummary()
  const link = (
    <Link
      to={RoutePath.BILLING}
      aria-current={active ? 'page' : undefined}
      aria-label={summary?.amount ? `Billing, ${summary.amount}` : 'Billing'}
      data-replay-label="Billing"
      className="console-nav billing-link w-full"
    >
      <span className="inline-flex items-center gap-[inherit]">
        <NavigationIcon name="billing" selected={active} />
        Billing
      </span>
      {summary?.amount && (
        <span className="ml-auto inline-flex items-center gap-1 text-meta font-medium tabular-nums tracking-tight text-muted-foreground [overflow-wrap:anywhere]">
          {summary.attention && <span aria-hidden="true" className="size-1.5 shrink-0 rounded-full bg-warning" />}
          {summary.amount}
        </span>
      )}
    </Link>
  )
  if (!summary) return link
  return (
    <Tooltip>
      <TooltipTrigger asChild>{link}</TooltipTrigger>
      <TooltipContent side="right" className="max-w-[calc(100vw-24px)]">
        {summary.tooltip}
      </TooltipContent>
    </Tooltip>
  )
}
