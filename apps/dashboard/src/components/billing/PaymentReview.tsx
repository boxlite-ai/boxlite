/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { Button } from '@/components/ui/button'
import { DEFAULT_PAGE_SIZE } from '@/constants/Pagination'
import {
  useBillingWritePending,
  useOwnerInvoicesQuery,
  useOwnerPlanQuery,
  useOwnerWalletQuery,
} from '@/hooks/queries/billingQueries'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { clearPaymentWarning, readPaymentWarning, type PaymentWarning } from '@/lib/plan-payment'
import { useQueryClient } from '@tanstack/react-query'
import { useEffect, useState } from 'react'

function HistoryAcknowledgement({ organizationId, onReview }: { organizationId: string; onReview: () => void }) {
  const client = useQueryClient()
  const invoices = useOwnerInvoicesQuery(1, DEFAULT_PAGE_SIZE)
  const { refetch } = invoices
  const [checked, setChecked] = useState(false)
  useEffect(() => {
    let active = true
    async function refreshHistory() {
      // With no cached invoices, refetch alone can join a read started before the payment settled.
      const queryKey = queryKeys.billing.invoices(organizationId, 'all', 1, DEFAULT_PAGE_SIZE)
      await client.cancelQueries({ queryKey, exact: true })
      if (!active) return
      await refetch()
      if (active) setChecked(true)
    }
    void refreshHistory()
    return () => {
      active = false
    }
  }, [client, organizationId, refetch])
  return (
    <Button
      size="sm"
      variant="outline"
      disabled={!checked || !invoices.isSuccess || invoices.isPlaceholderData || invoices.isFetching}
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
  const pending = useBillingWritePending('plan', organizationId)
  useEffect(() => {
    if (pending) return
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
  }, [refreshPlan, refreshWallet, userId, organizationId, planId, attempt, pending])
  const current = readPaymentWarning(warning)
  if (cleared || current?.attempt !== attempt) return null
  return (
    <div role="alert" className="mt-4 flex flex-wrap items-center gap-3 border border-border p-4 text-body">
      <div className="flex-1 min-w-0">
        <h2 className="font-semibold">{pending ? 'Payment in progress' : 'Payment unconfirmed'}</h2>
        {pending
          ? 'Wait for the payment request to finish before reviewing the result.'
          : current.status === 409
            ? 'Check the existing invoice in Billing history before changing plans.'
            : 'Check the payment status in Billing history before changing plans.'}
      </div>
      {showHistory && !pending && wallet.isSuccess && !wallet.isPlaceholderData ? (
        <HistoryAcknowledgement
          organizationId={organizationId}
          onReview={() => setCleared(clearPaymentWarning(warning))}
        />
      ) : (
        <Button size="sm" variant="outline" disabled={showHistory} onClick={onHistory}>
          Review billing history
        </Button>
      )}
    </div>
  )
}
