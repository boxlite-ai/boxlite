/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { Button } from '@/components/ui/button'
import { DEFAULT_PAGE_SIZE } from '@/constants/Pagination'
import { useOwnerInvoicesQuery, useOwnerPlanQuery, useOwnerWalletQuery } from '@/hooks/queries/billingQueries'
import { clearPaymentWarning, type PaymentWarning } from '@/lib/plan-payment'
import { useEffect, useState } from 'react'

function HistoryAcknowledgement({ onReview }: { onReview: () => void }) {
  const invoices = useOwnerInvoicesQuery(1, DEFAULT_PAGE_SIZE)
  return (
    <Button
      size="sm"
      variant="outline"
      disabled={!invoices.isSuccess || invoices.isPlaceholderData || invoices.isFetching}
      onClick={onReview}
    >
      I reviewed billing history
    </Button>
  )
}

/** Reloading an interrupted checkout can refresh account data but cannot submit a payment. */
export function PaymentReview({
  warning,
  showHistory,
  onHistory,
}: {
  warning: PaymentWarning
  showHistory: boolean
  onHistory: () => void
}) {
  const plan = useOwnerPlanQuery()
  const wallet = useOwnerWalletQuery()
  const [cleared, setCleared] = useState(false)
  const { refetch: refreshPlan } = plan
  const { refetch: refreshWallet } = wallet
  const { userId, organizationId, planId, attempt } = warning
  useEffect(() => {
    let active = true
    void Promise.all([refreshPlan(), refreshWallet()]).then(([current, balance]) => {
      if (!active || !current.isSuccess || !balance.isSuccess || current.isPlaceholderData || balance.isPlaceholderData)
        return
      const paid = current.data
      if (
        paid?.status === 'active' &&
        paid.planId === planId &&
        (!paid.trial || paid.trial.conversionState === 'succeeded')
      ) {
        setCleared(clearPaymentWarning({ userId, organizationId, planId, attempt }))
      }
    })
    return () => {
      active = false
    }
  }, [refreshPlan, refreshWallet, userId, organizationId, planId, attempt])
  if (cleared) return null
  return (
    <div role="alert" className="mt-4 flex flex-wrap items-center gap-3 border border-border p-4 text-body">
      <div className="flex-1 min-w-0">
        <h2 className="font-semibold">Payment unconfirmed</h2>
        {warning.status === 409
          ? 'Check the existing invoice in Billing history before changing plans.'
          : 'Check the payment status in Billing history before changing plans.'}
      </div>
      {showHistory && wallet.isSuccess && !wallet.isPlaceholderData ? (
        <HistoryAcknowledgement onReview={() => setCleared(clearPaymentWarning(warning))} />
      ) : (
        <Button size="sm" variant="outline" onClick={onHistory}>
          Review billing history
        </Button>
      )}
    </div>
  )
}
