import { TabIcon } from '@/components/ui/TabIcon'
import { ResourceErrorState, ResourceErrorNotice, ResourceLoadingState } from '@/components/ResourceLayout'
/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { AutomaticTopUp, OrganizationWallet } from '@/billing-api/types/OrganizationWallet'
import { AsciiButton, AsciiChip, Panel, PanelNote, SectionTitle } from '@/components/ascii'
import { BalanceThresholdBanner } from '@/components/billing/BalanceLowBanner'
import { DEFAULT_PAGE_SIZE } from '@/constants/Pagination'
import { InvoicesTable } from '@/components/Invoices'
import { WalletTransactionsTable } from '@/components/WalletTransactions'
import { Input } from '@/components/ui/input'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { Spinner } from '@/components/ui/spinner'
import { useRedeemCouponMutation } from '@/hooks/mutations/useRedeemCouponMutation'
import { useRemovePaymentMethodMutation } from '@/hooks/mutations/useRemovePaymentMethodMutation'
import { useSetDefaultPaymentMethodMutation } from '@/hooks/mutations/useSetDefaultPaymentMethodMutation'
import { useSetAutomaticTopUpMutation } from '@/hooks/mutations/useSetAutomaticTopUpMutation'
import { useTopUpWalletMutation } from '@/hooks/mutations/useTopUpWalletMutation'
import { openCheckout, useConnectCard } from '@/hooks/useConnectCard'
import {
  useBillingWritePending,
  useOwnerBillingPortalUrlQuery,
  useOwnerInvoicesQuery,
  useOwnerPaymentMethodsQuery,
  useOwnerPlanQuery,
  useOwnerWalletTransactionsQuery,
  useOwnerWalletQuery,
} from '@/hooks/queries/billingQueries'
import { useOrganizations } from '@/hooks/useOrganizations'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { useLatestRequest } from '@/hooks/useLatestRequest'
import { cn, formatAmount } from '@/lib/utils'
import { ArrowUpRight, ChevronDown } from '@/components/ui/icon'
import { OrganizationUserRoleEnum } from '@boxlite-ai/api-client'
import { useCallback, useEffect, useState } from 'react'
import { NumericFormat } from 'react-number-format'
import { useAuth } from 'react-oidc-context'
import { toast } from 'sonner'
import { PaymentMethodsPanel } from './PaymentMethodsPanel'
import { CreditUsage } from './CreditUsage'
import { WalletCouponClaim } from './WalletCouponClaim'

/** Commerce rejects anything smaller, so the form says so before the round trip. */
export const MIN_TOP_UP_DOLLARS = 10
const MAX_TOP_UP_DOLLARS = 1_000_000

function autoReloadError({ thresholdAmount, targetAmount }: AutomaticTopUp): string | null {
  if (thresholdAmount === 0 && targetAmount === 0) return null
  if (thresholdAmount < 0 || targetAmount < 0) return 'Amounts cannot be negative.'
  if (thresholdAmount > MAX_TOP_UP_DOLLARS || targetAmount > MAX_TOP_UP_DOLLARS) return 'Maximum amount is $1,000,000.'
  if (Math.round(targetAmount * 100) - Math.round(thresholdAmount * 100) < MIN_TOP_UP_DOLLARS * 100)
    return 'Reload to at least $10 above the threshold.'
  return null
}

/**
 * What an unconfigured auto-reload starts at, so switching it on is one click
 * rather than a policy decision the user has to invent.
 */
const DEFAULT_AUTO_RELOAD: AutomaticTopUp = { thresholdAmount: 20, targetAmount: 100 }

/**
 * Validates whether a top-up amount meets requirements.
 * Whether Top up can run, and why not when it cannot.
 *
 * @param amountDollars - The amount in dollars to validate, or undefined
 * @returns Object with enabled flag and optional reason string when disabled
 */
export function topUpGate(amountDollars: number | undefined): { enabled: boolean; reason: string | null } {
  if (!amountDollars) {
    return { enabled: false, reason: null }
  }
  if (amountDollars < MIN_TOP_UP_DOLLARS) {
    return { enabled: false, reason: `Minimum top-up is $${MIN_TOP_UP_DOLLARS}.` }
  }
  if (amountDollars > MAX_TOP_UP_DOLLARS) return { enabled: false, reason: 'Maximum top-up is $1,000,000.' }
  return { enabled: true, reason: null }
}

/** No discount on the multiplier's numeric(5,4) grid, where basis points are exact. */
const LIST_PRICE_BASIS_POINTS = 10_000

/**
 * The whole percent a top-up is discounted by, read from the wallet's
 * multiplier: `'0.7000'` → `'30%'`. Fractions round down (`'0.8765'` →
 * `'12%'`), so the label never exceeds the rate and never outgrows the
 * ribbon. Integer basis points keep `'0.8000'` at 20%, where float math gives
 * 19%. `null` means nothing to show: no discount, one under 1%, or a value
 * outside (0, 1).
 */
export function topUpDiscountPercent(
  wallet: Pick<OrganizationWallet, 'usageChargeMultiplier'>,
  creditCents = LIST_PRICE_BASIS_POINTS,
): string | null {
  const match = /^(\d+)(?:\.(\d{1,4}))?$/.exec(wallet.usageChargeMultiplier ?? '')
  if (!match) {
    return null
  }
  const paysBasisPoints = Number(match[1]) * LIST_PRICE_BASIS_POINTS + Number((match[2] ?? '').padEnd(4, '0'))
  if (paysBasisPoints < 1 || paysBasisPoints >= LIST_PRICE_BASIS_POINTS) {
    return null
  }
  // Stripe charges at least 50 cents. Round the charge up before computing the effective discount.
  const chargedCents = Math.max(50, Math.ceil((creditCents * paysBasisPoints) / LIST_PRICE_BASIS_POINTS))
  const offPercent = Math.floor(((creditCents - chargedCents) * 100) / creditCents)
  return offPercent > 0 ? `${offPercent}%` : null
}

/**
 * Ensures the current page stays within valid bounds when total pages change.
 * Keep the requested page inside a total that shrinks under it.
 *
 * @param page - Current page number
 * @param totalPages - Total number of available pages
 * @param setPage - Function to update the page number
 */
function useClampPage(page: number, totalPages: number, setPage: (page: number) => void) {
  useEffect(() => {
    if (totalPages > 0 && page > totalPages) {
      setPage(totalPages)
    }
  }, [page, totalPages, setPage])
}

/**
 * Renders pagination controls for navigating between pages.
 * Hidden on the first page when no further pages are known. Later pages retain
 * Previous during failed requests, when the total is temporarily unknown.
 *
 * @param props - Component props
 * @param props.page - Current page number
 * @param props.totalPages - Total number of pages
 * @param props.onPage - Callback to update page number, receives updater function
 * @returns Pagination controls or null if not needed
 */
function Pager({
  page,
  totalPages,
  onPage,
}: {
  page: number
  totalPages: number
  onPage: (next: (current: number) => number) => void
}) {
  if (totalPages <= 1 && page <= 1) {
    return null
  }

  return (
    <div className="flex items-center justify-end gap-3 border-b border-border/40 py-3 font-sans text-meta text-muted-foreground">
      <span>
        Page {page}
        {totalPages > 0 && ` of ${totalPages}`}
      </span>
      <AsciiButton onClick={() => onPage((current) => Math.max(1, current - 1))} disabled={page <= 1}>
        ← Previous
      </AsciiButton>
      <AsciiButton onClick={() => onPage((current) => Math.min(totalPages, current + 1))} disabled={page >= totalPages}>
        Next →
      </AsciiButton>
    </div>
  )
}

/**
 * The two money histories, as peers under one tab strip.
 *
 * They were stacked: billing history, then a folded credit ledger under it.
 * Each holds 25 rows a page, so whichever came first pushed the other off the
 * screen, and the fold — added so a grant would not be read as a charge —
 * buried the ledger where nothing suggested it existed.
 *
 * Tabs answer both. Only one table is ever on screen, so neither crowds the
 * other, and a grant can never sit beside a charge at equal weight — a
 * stronger separation than the fold gave, since a fold could be opened. Each
 * label carries its own size, so the ledger announces itself without being
 * opened.
 */
function MoneyHistorySection() {
  const [tab, setTab] = useState('invoices')

  const [invoicePage, setInvoicePage] = useState(1)
  const invoicesQuery = useOwnerInvoicesQuery(invoicePage, DEFAULT_PAGE_SIZE)
  const invoiceTotalPages = invoicesQuery.data?.totalPages ?? 0
  useClampPage(invoicePage, invoiceTotalPages, setInvoicePage)

  const [creditPage, setCreditPage] = useState(1)
  const transactionsQuery = useOwnerWalletTransactionsQuery(creditPage, DEFAULT_PAGE_SIZE)
  const creditTotalPages = transactionsQuery.data?.totalPages ?? 0
  useClampPage(creditPage, creditTotalPages, setCreditPage)

  return (
    <section className="col-span-full min-w-0">
      <Tabs value={tab} onValueChange={setTab} className="w-full gap-0">
        <TabsList
          variant="underline"
          aria-label="Payment history"
          className="overflow-x-auto overflow-y-hidden max-sm:gap-3 max-sm:[&_svg]:hidden"
        >
          <TabsTrigger value="invoices">
            <TabIcon name="document" />
            Billing history
            <Count value={invoicesQuery.data?.totalItems} />
          </TabsTrigger>
          <TabsTrigger value="credits">
            <TabIcon name="credits" />
            Credit activity
            <Count value={transactionsQuery.data?.totalItems} />
          </TabsTrigger>
        </TabsList>

        <TabsContent value="invoices" className="mt-5">
          {invoicesQuery.isError && invoicesQuery.data === undefined ? (
            <ResourceErrorState
              title="Could not load billing history"
              retrying={invoicesQuery.isFetching}
              onRetry={() => void invoicesQuery.refetch()}
            />
          ) : (
            <>
              {invoicesQuery.isError && (
                <ResourceErrorNotice
                  title="Could not refresh billing history. Showing previously loaded data."
                  retrying={invoicesQuery.isFetching}
                  onRetry={() => void invoicesQuery.refetch()}
                />
              )}
              <InvoicesTable data={invoicesQuery.data?.items ?? []} loading={invoicesQuery.isLoading} />
            </>
          )}
          <Pager page={invoicePage} totalPages={invoiceTotalPages} onPage={setInvoicePage} />
          <PanelNote>Amounts charged to your payment method.</PanelNote>
        </TabsContent>

        <TabsContent value="credits" className="mt-5">
          {transactionsQuery.isError && transactionsQuery.data === undefined ? (
            <ResourceErrorState
              title="Could not load credit activity"
              retrying={transactionsQuery.isFetching}
              onRetry={() => void transactionsQuery.refetch()}
            />
          ) : (
            <>
              {transactionsQuery.isError && (
                <ResourceErrorNotice
                  title="Could not refresh credit activity. Showing previously loaded data."
                  retrying={transactionsQuery.isFetching}
                  onRetry={() => void transactionsQuery.refetch()}
                />
              )}
              <WalletTransactionsTable
                data={transactionsQuery.data?.items ?? []}
                loading={transactionsQuery.isLoading}
              />
            </>
          )}
          <Pager page={creditPage} totalPages={creditTotalPages} onPage={setCreditPage} />
          <PanelNote>Wallet credits and debits include top-ups, grants, usage and expirations.</PanelNote>
        </TabsContent>
      </Tabs>
    </section>
  )
}

/** A tab's own size, so neither history has to be opened to be sized up. */
function Count({ value }: { value?: number }) {
  if (value === undefined) {
    return null
  }
  return <span className="ml-2 font-normal tabular-nums text-muted-foreground">{value}</span>
}

/**
 * Main wallet section component displaying balance, payment methods, billing history, and credit activity.
 * Manages state for top-ups, auto-reload settings, and coupon redemption.
 *
 * @param linkCouponCode - Reward code provided by the shareable coupon link.
 * @param onCouponClaimAccepted - Removes the accepted reward code from the URL.
 * @returns The complete wallet section component
 */
export function WalletSection({
  linkCouponCode,
  onCouponClaimAccepted,
}: { linkCouponCode?: string; onCouponClaimAccepted?: () => void } = {}) {
  const {
    selectedOrganization,
    authenticatedUserOrganizationMember,
    organizationMembersStatus,
    refreshOrganizationMembers,
  } = useSelectedOrganization()
  const { organizations } = useOrganizations()
  const { user } = useAuth()
  const [reloadDraft, setReloadDraft] = useState<AutomaticTopUp>()
  const editCoupon = useLatestRequest()
  const [couponCode, setCouponCode] = useState('')
  const [redeemCouponError, setRedeemCouponError] = useState<string | null>(null)
  const [redeemCouponSuccess, setRedeemCouponSuccess] = useState<string | null>(null)
  const [oneTimeTopUpAmount, setOneTimeTopUpAmount] = useState<number | undefined>(undefined)
  const [selectedPreset, setSelectedPreset] = useState<number | null>(100)
  // Both are folded by default: one is a setting you touch once, the other a
  // one-shot action. Neither earns six rows of the panel on every visit.
  const [autoReloadOpen, setAutoReloadOpen] = useState(false)
  const [couponOpen, setCouponOpen] = useState(false)
  const walletQuery = useOwnerWalletQuery({ refetchOnMount: 'always' })
  const billingPortalUrlQuery = useOwnerBillingPortalUrlQuery()
  const paymentMethodsQuery = useOwnerPaymentMethodsQuery()
  const planQuery = useOwnerPlanQuery()

  const { connectCard, isPending: isCheckoutUrlLoading } = useConnectCard()
  const owner =
    organizationMembersStatus === 'ready' &&
    authenticatedUserOrganizationMember?.role === OrganizationUserRoleEnum.OWNER
  const wallet = owner && !walletQuery.isPlaceholderData ? walletQuery.data : undefined
  const billingPortalUrl = billingPortalUrlQuery.data
  const setAutomaticTopUpMutation = useSetAutomaticTopUpMutation()
  const redeemCouponMutation = useRedeemCouponMutation()
  const redeeming = useBillingWritePending('coupon', selectedOrganization?.id ?? '')
  const topUpWalletMutation = useTopUpWalletMutation()
  const setDefaultPaymentMethodMutation = useSetDefaultPaymentMethodMutation()
  const removePaymentMethodMutation = useRemovePaymentMethodMutation()

  const automaticTopUp = reloadDraft ?? wallet?.automaticTopUp ?? DEFAULT_AUTO_RELOAD
  const reloadError = autoReloadError(automaticTopUp)
  const saveAutomaticTopUpDisabled =
    Boolean(reloadError) ||
    setAutomaticTopUpMutation.isPending ||
    (automaticTopUp.thresholdAmount === (wallet?.automaticTopUp?.thresholdAmount ?? 0) &&
      automaticTopUp.targetAmount === (wallet?.automaticTopUp?.targetAmount ?? 0))

  const handleSetAutomaticTopUp = useCallback(async () => {
    if (!selectedOrganization || !wallet?.creditCardConnected || saveAutomaticTopUpDisabled) {
      return
    }

    try {
      await setAutomaticTopUpMutation.mutateAsync({
        organizationId: selectedOrganization.id,
        automaticTopUp,
      })
      setReloadDraft((draft) => (draft === automaticTopUp ? undefined : draft))
      toast.success('Automatic top up set successfully')
    } catch (error) {
      toast.error('Failed to set automatic top up', {
        description: String(error),
      })
    }
  }, [
    selectedOrganization,
    automaticTopUp,
    setAutomaticTopUpMutation,
    saveAutomaticTopUpDisabled,
    wallet?.creditCardConnected,
  ])

  const handleSetDefaultPaymentMethod = useCallback(
    async (paymentMethodId: string) => {
      if (!selectedOrganization) {
        return
      }

      try {
        await setDefaultPaymentMethodMutation.mutateAsync({ organizationId: selectedOrganization.id, paymentMethodId })
      } catch (error) {
        toast.error('Failed to set the default card', { description: String(error) })
      }
    },
    [selectedOrganization, setDefaultPaymentMethodMutation],
  )

  const handleRemovePaymentMethod = useCallback(
    async (paymentMethodId: string) => {
      if (!selectedOrganization) {
        return
      }

      try {
        await removePaymentMethodMutation.mutateAsync({ organizationId: selectedOrganization.id, paymentMethodId })
      } catch (error) {
        toast.error('Failed to remove the card', { description: String(error) })
      }
    },
    [selectedOrganization, removePaymentMethodMutation],
  )

  const handleRedeemCoupon = useCallback(async () => {
    if (!selectedOrganization || !couponCode.trim() || redeeming) {
      return
    }

    const isCurrent = editCoupon()
    setRedeemCouponError(null)
    setRedeemCouponSuccess(null)

    try {
      const message = await redeemCouponMutation.mutateAsync({
        organizationId: selectedOrganization.id,
        couponCode,
      })
      if (!isCurrent()) return
      toast.success(message)
      setRedeemCouponSuccess(message)
      setCouponCode('')
    } catch (error) {
      if (!isCurrent()) return
      setRedeemCouponError(String(error))
      toast.error('Coupon was not redeemed', { description: String(error) })
    }
  }, [selectedOrganization, couponCode, redeemCouponMutation, editCoupon, redeeming])

  const amount = selectedPreset ?? oneTimeTopUpAmount
  const topUp = topUpGate(amount)
  const handleTopUpWallet = useCallback(async () => {
    if (!selectedOrganization || !amount || !topUp.enabled || !wallet || topUpWalletMutation.isPending) return

    const newWindow = window.open('', '_blank')
    try {
      const result = await topUpWalletMutation.mutateAsync({
        organizationId: selectedOrganization.id,
        amountCents: Math.round(amount * 100),
      })
      openCheckout(newWindow, result.url)
    } catch (error) {
      newWindow?.close()
      toast.error('Failed to initiate top-up', {
        description: String(error),
      })
    }
  }, [selectedOrganization, amount, topUp.enabled, wallet, topUpWalletMutation])

  const cardConnected = Boolean(wallet?.creditCardConnected)
  const topUpDiscount =
    wallet && amount && topUp.enabled ? topUpDiscountPercent(wallet, Math.round(amount * 100)) : null
  // Read the indicator off the saved wallet, not the form: the form is
  // pre-filled with defaults, which would otherwise read as already on.
  const autoReloadActive =
    (wallet?.automaticTopUp?.thresholdAmount ?? 0) > 0 || (wallet?.automaticTopUp?.targetAmount ?? 0) > 0

  return (
    <div className="flex flex-col gap-8">
      {linkCouponCode && !user?.profile.email_verified && (
        <Panel className="px-[22px] py-4">Verify your email to claim coupon code {linkCouponCode}.</Panel>
      )}
      {organizationMembersStatus === 'error' && (
        <Panel className="flex flex-wrap items-center justify-between gap-3 px-[22px] py-4">
          <p role="alert">Couldn’t verify your organization role.</p>
          <AsciiButton onClick={() => void refreshOrganizationMembers().catch(() => undefined)}>
            Retry verification
          </AsciiButton>
        </Panel>
      )}
      {user?.profile.email_verified &&
        organizationMembersStatus === 'ready' &&
        (selectedOrganization && user.profile.sub && owner ? (
          <WalletCouponClaim
            key={JSON.stringify([user.profile.sub, selectedOrganization.id])}
            accountId={user.profile.sub}
            organizationId={selectedOrganization.id}
            organizationName={selectedOrganization.name}
            code={linkCouponCode}
            automatic={organizations.length === 1 && organizations[0].id === selectedOrganization.id}
            cardConnected={wallet?.creditCardConnected}
            connectCard={connectCard}
            connectingCard={isCheckoutUrlLoading}
            onAccepted={onCouponClaimAccepted}
          />
        ) : (
          linkCouponCode && <Panel className="px-[22px] py-4">Only an organization owner can claim this reward.</Panel>
        ))}
      {!linkCouponCode && organizationMembersStatus === 'ready' && !owner && (
        <p className="text-body text-muted-foreground">Only an organization owner can view the wallet.</p>
      )}
      {(organizationMembersStatus === 'loading' ||
        (owner && (walletQuery.isLoading || walletQuery.isPlaceholderData))) && (
        <ResourceLoadingState title="Loading wallet…" />
      )}
      {owner && walletQuery.isError && (
        <ResourceErrorState
          title="Could not load wallet"
          retrying={walletQuery.isFetching}
          onRetry={() => void walletQuery.refetch()}
        />
      )}

      {wallet && !walletQuery.isError && (
        <div className="grid grid-cols-1 gap-6 xl:grid-cols-[minmax(0,1.2fr)_minmax(0,1fr)]">
          <section className="flex min-w-0 flex-col">
            <SectionTitle title="Wallet balance" />
            <Panel className="flex-1 p-4 sm:p-5">
              <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                <span className="font-mono text-page font-semibold leading-none tracking-tight tabular-nums text-foreground">
                  {formatAmount(wallet.ongoingBalanceCents)}
                </span>
                <span className="font-sans text-meta text-muted-foreground">available</span>
                {billingPortalUrlQuery.isLoading ? (
                  <ResourceLoadingState title="Loading billing portal…" />
                ) : billingPortalUrlQuery.isError ? (
                  <ResourceErrorNotice
                    title="Billing information unavailable"
                    retrying={billingPortalUrlQuery.isFetching}
                    onRetry={() => void billingPortalUrlQuery.refetch()}
                  />
                ) : billingPortalUrl ? (
                  <a
                    href={`${billingPortalUrl}/customer-edit-information`}
                    target="_blank"
                    rel="noopener noreferrer"
                    className="inline-flex min-h-7 items-center gap-1 text-meta font-medium text-primary hover:underline sm:ml-auto"
                  >
                    Billing information
                    <ArrowUpRight className="size-3.5" />
                  </a>
                ) : null}
              </div>
              <p className="mt-2 text-meta text-muted-foreground">
                Available balance accounts for pending usage charges.
              </p>
              {wallet.creditGrantedCents != null && wallet.creditGrantedCents > 0 && (
                <div className="mt-4 space-y-1 text-meta">
                  <p>Promotional credit · {formatAmount(wallet.creditRemainingCents ?? 0)} remaining</p>
                  <CreditUsage
                    grantedCents={wallet.creditGrantedCents}
                    remainingCents={wallet.creditRemainingCents ?? 0}
                  />
                </div>
              )}

              <h3 className="mb-2 mt-4 border-t border-border pt-4 text-body font-semibold">Add funds</h3>
              <div className="grid grid-cols-[minmax(0,1fr)_auto] items-end gap-2">
                <div className="col-span-full grid grid-cols-4 gap-2">
                  {[25, 100, 500, 1000].map((amount) => (
                    <AsciiChip
                      key={amount}
                      selected={selectedPreset === amount}
                      aria-pressed={selectedPreset === amount}
                      className="h-11 rounded-control px-1 py-0 aria-pressed:border-primary sm:h-9"
                      onClick={() => {
                        setSelectedPreset(amount)
                        setOneTimeTopUpAmount(undefined)
                      }}
                    >
                      ${amount.toLocaleString()}
                    </AsciiChip>
                  ))}
                </div>
                <label htmlFor="customTopUpAmount" className="col-span-full text-meta font-medium">
                  Custom amount
                </label>
                <span className="inline-flex h-11 min-w-0 items-center rounded-control border border-border px-3 font-mono text-body focus-within:ring-2 focus-within:ring-ring sm:h-9">
                  <span className="text-muted-foreground">$</span>
                  <NumericFormat
                    id="customTopUpAmount"
                    placeholder="0.00"
                    aria-describedby="top-up-guidance"
                    aria-invalid={!!topUp.reason}
                    inputMode="decimal"
                    thousandSeparator
                    decimalScale={2}
                    value={oneTimeTopUpAmount ?? ''}
                    onValueChange={({ floatValue }, { source }) => {
                      if (source !== 'event') return
                      setOneTimeTopUpAmount(floatValue)
                      setSelectedPreset(null)
                    }}
                    className="w-full min-w-0 bg-transparent pl-1 tabular-nums text-foreground outline-none placeholder:text-muted-foreground"
                  />
                </span>
                <div className="relative w-full sm:ml-auto sm:w-auto">
                  <AsciiButton
                    variant="primary"
                    data-console-action="top_up_wallet"
                    onClick={handleTopUpWallet}
                    disabled={!topUp.enabled || topUpWalletMutation.isPending}
                    className={cn('h-11 w-full sm:h-9', topUpDiscount && 'pr-14')}
                  >
                    {topUpWalletMutation.isPending && <Spinner />}
                    Top up →
                  </AsciiButton>
                  {/* Clip only the ribbon so the button keeps its focus outline and accessible name. */}
                  {topUpDiscount && (
                    <span className="pointer-events-none absolute inset-0 overflow-hidden rounded-control">
                      <span
                        role="img"
                        aria-label={`${topUpDiscount} off`}
                        className="absolute right-[-12px] top-1/2 w-[80px] -translate-y-1/2 rotate-[35deg] whitespace-nowrap bg-selection py-[2px] text-center font-sans text-label font-bold leading-none tracking-normal text-selection-foreground"
                      >
                        {topUpDiscount} OFF
                      </span>
                    </span>
                  )}
                </div>
              </div>
              <p
                id="top-up-guidance"
                className={cn('mt-2 text-meta', topUp.reason ? 'text-warning-foreground' : 'text-muted-foreground')}
              >
                {topUp.reason ?? `Minimum $${MIN_TOP_UP_DOLLARS}.`} Complete payment in Stripe.
              </p>

              {/* Auto-reload stays on the page without a card, disabled and
                  labelled: hiding it is why nobody knew it existed, and it is
                  also the only thing that arms the low-balance warning. */}
              <>
                <div className="mt-4 h-px bg-border" />

                <button
                  type="button"
                  aria-expanded={autoReloadOpen}
                  aria-controls="auto-reload-settings"
                  onClick={() => setAutoReloadOpen((wasOpen) => !wasOpen)}
                  className="flex min-h-11 w-full flex-wrap items-center gap-2 py-2 text-body font-medium hover:text-primary"
                >
                  <ChevronDown aria-hidden="true" className={cn('size-4', autoReloadOpen && 'rotate-180')} />
                  Auto-reload
                  <span className="ml-auto text-meta tabular-nums text-muted-foreground">
                    {autoReloadActive && wallet.automaticTopUp
                      ? `Below $${wallet.automaticTopUp.thresholdAmount.toFixed(2)} → $${wallet.automaticTopUp.targetAmount.toFixed(2)}`
                      : 'Off'}
                  </span>
                </button>

                {autoReloadOpen && (
                  <div id="auto-reload-settings" className="mt-3 flex flex-wrap items-center justify-between gap-3">
                    <div className="flex flex-col gap-1.5">
                      <div className="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-2 font-mono text-body text-foreground">
                        <label htmlFor="thresholdAmount" className="font-sans text-meta">
                          When balance falls below
                        </label>
                        <span className="inline-flex h-9 items-center rounded-control border border-border px-2 focus-within:ring-2 focus-within:ring-ring">
                          <span className="text-muted-foreground">$</span>
                          <NumericFormat
                            id="thresholdAmount"
                            disabled={!cardConnected}
                            placeholder="0.00"
                            inputMode="decimal"
                            thousandSeparator
                            decimalScale={2}
                            aria-invalid={!!reloadError}
                            aria-describedby={reloadError ? 'reload-error' : undefined}
                            value={automaticTopUp.thresholdAmount}
                            onValueChange={({ floatValue }, { source }) => {
                              if (source === 'event')
                                setReloadDraft({ ...automaticTopUp, thresholdAmount: floatValue ?? 0 })
                            }}
                            className="w-[13ch] bg-transparent pl-1 text-right tabular-nums text-foreground outline-none"
                          />
                        </span>
                        <label htmlFor="targetAmount" className="font-sans text-meta">
                          Reload to
                        </label>
                        <span className="inline-flex h-9 items-center rounded-control border border-border px-2 focus-within:ring-2 focus-within:ring-ring">
                          <span className="text-muted-foreground">$</span>
                          <NumericFormat
                            id="targetAmount"
                            disabled={!cardConnected}
                            placeholder="0.00"
                            inputMode="decimal"
                            thousandSeparator
                            decimalScale={2}
                            aria-invalid={!!reloadError}
                            aria-describedby={reloadError ? 'reload-error' : undefined}
                            value={automaticTopUp.targetAmount}
                            onValueChange={({ floatValue }, { source }) => {
                              if (source === 'event')
                                setReloadDraft({ ...automaticTopUp, targetAmount: floatValue ?? 0 })
                            }}
                            className="w-[13ch] bg-transparent pl-1 text-right tabular-nums text-foreground outline-none"
                          />
                        </span>
                      </div>
                    </div>
                    <AsciiButton
                      data-console-action="save_auto_top_up"
                      onClick={handleSetAutomaticTopUp}
                      disabled={!cardConnected || saveAutomaticTopUpDisabled || walletQuery.isLoading || !wallet}
                      className="inline-flex items-center gap-2"
                    >
                      {setAutomaticTopUpMutation.isPending && <Spinner />} Save
                    </AsciiButton>
                    {reloadError && (
                      <p id="reload-error" className="w-full text-meta text-warning-foreground" role="alert">
                        {reloadError}
                      </p>
                    )}
                  </div>
                )}
                {autoReloadOpen &&
                  (cardConnected ? (
                    <PanelNote>
                      {!reloadError && 'Target must be at least $10 above the threshold · '}Set both to 0 to disable
                    </PanelNote>
                  ) : (
                    <p className="mt-3 text-meta text-warning-foreground">
                      Add a payment method to enable auto-reload and low-balance warnings.
                    </p>
                  ))}
              </>

              <BalanceThresholdBanner wallet={wallet} plan={planQuery.data} />

              {user?.profile.email_verified && (
                <>
                  <div className={cn('mb-2 h-px bg-border', autoReloadOpen && 'mt-4')} />

                  {/* A one-shot action with no state to summarise, so it gets a
                      link rather than a settings row — the checkout convention. */}
                  {!couponOpen ? (
                    <button
                      type="button"
                      onClick={() => setCouponOpen(true)}
                      className="min-h-8 text-meta font-medium text-primary hover:underline"
                    >
                      Have a coupon code?
                    </button>
                  ) : (
                    <div className="flex flex-wrap items-center justify-between gap-3">
                      <div className="flex flex-col gap-1.5">
                        <label htmlFor="walletCoupon" className="text-body font-medium">
                          Coupon code
                        </label>
                        {redeemCouponError ? (
                          <span role="alert" className="text-meta text-destructive-foreground">
                            {redeemCouponError}
                          </span>
                        ) : redeemCouponSuccess ? (
                          <span role="status" className="text-meta text-success-foreground">
                            {redeemCouponSuccess}
                          </span>
                        ) : (
                          <span className="font-sans text-meta text-muted-foreground">
                            Credits go to {selectedOrganization?.name ?? 'this organization'}.
                          </span>
                        )}
                      </div>
                      <div className="flex w-full items-center gap-2 sm:w-auto">
                        <Input
                          id="walletCoupon"
                          placeholder="Enter coupon code"
                          value={couponCode}
                          onChange={(e) => {
                            editCoupon()
                            setCouponCode(e.target.value)
                            setRedeemCouponError(null)
                            setRedeemCouponSuccess(null)
                          }}
                          className="h-9 w-full font-mono text-body sm:w-[200px]"
                        />
                        <AsciiButton
                          data-console-action="redeem_coupon"
                          onClick={handleRedeemCoupon}
                          disabled={!couponCode.trim() || redeeming}
                          aria-busy={redeeming}
                          className="inline-flex shrink-0 items-center gap-2"
                        >
                          {redeeming && <Spinner aria-hidden="true" />} Redeem
                        </AsciiButton>
                      </div>
                    </div>
                  )}
                </>
              )}
            </Panel>
          </section>

          <PaymentMethodsPanel
            paymentMethods={paymentMethodsQuery.data ?? []}
            isLoading={paymentMethodsQuery.isLoading}
            isError={paymentMethodsQuery.isError}
            isUpdating={paymentMethodsQuery.isChanging || paymentMethodsQuery.isFetching}
            onRetry={() => void paymentMethodsQuery.refetch()}
            isAddLoading={isCheckoutUrlLoading}
            onAdd={connectCard}
            onSetDefault={handleSetDefaultPaymentMethod}
            onRemove={handleRemovePaymentMethod}
          />
          <MoneyHistorySection key={`history-${selectedOrganization?.id ?? 'no-organization'}`} />
        </div>
      )}
    </div>
  )
}
