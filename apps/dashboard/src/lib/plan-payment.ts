/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { BoxliteError } from '@/api/errors'
import { rememberPlanUpgrade, type PendingPlanUpgrade } from '@/lib/pending-plan-upgrade'
import { isAxiosError } from 'axios'
import { toast } from 'sonner'

type Selection = Omit<PendingPlanUpgrade, 'expiresAt'>
type Account = Pick<Selection, 'userId' | 'organizationId'>

// Only a pending card setup can authorize a submission. This separate record
// blocks every target in this account until the previous outcome is known.
export type PaymentWarning = Account & { planId: string; attempt: string; status?: number }

function key({ userId, organizationId }: Account) {
  return 'boxlite.billing.payment.' + JSON.stringify([userId, organizationId])
}

export function readPaymentWarning(account: Account): PaymentWarning | null {
  try {
    const stored = sessionStorage.getItem(key(account))
    if (!stored) return null
    const { planId, attempt, status } = JSON.parse(stored)
    if (typeof planId === 'string' && typeof attempt === 'string') return { ...account, planId, attempt, status }
  } catch {
    // A new purchase still requires a successful write and readback.
  }
  return null
}

export function clearPaymentWarning(warning: PaymentWarning) {
  try {
    if (readPaymentWarning(warning)?.attempt !== warning.attempt) return false
    sessionStorage.removeItem(key(warning))
    return true
  } catch {
    return false
  }
}

export async function submitPlanPayment(
  selection: Selection,
  needsCard: boolean,
  submit: () => Promise<string | undefined>,
  isCurrent: () => boolean = () => true,
) {
  const { userId, organizationId, planId } = selection
  const warning = { userId, organizationId, planId, attempt: crypto.randomUUID() }
  if (readPaymentWarning(warning)) throw new BoxliteError('Review your last payment in Billing before continuing.')
  try {
    sessionStorage.setItem(key(warning), JSON.stringify(warning))
    if (readPaymentWarning(warning)?.attempt !== warning.attempt) throw new Error()
  } catch {
    throw new BoxliteError('Enable session storage to continue. No payment request was sent.')
  }

  try {
    const url = await submit()
    if (!url) {
      clearPaymentWarning(warning)
      return
    }
    const checkout = new URL(url)
    if (checkout.protocol !== 'https:') throw new BoxliteError('Invalid payment redirect.')
    // A bank challenge also returns a URL. It must never arm a second purchase.
    if (needsCard && checkout.origin === 'https://checkout.stripe.com' && checkout.pathname.startsWith('/c/pay/')) {
      if (isCurrent() && !rememberPlanUpgrade(selection))
        toast.info('After verifying your card, return to Plans to finish subscribing.')
      clearPaymentWarning(warning)
    }
    return url
  } catch (error) {
    const cause = error instanceof Error ? error.cause : error
    const status = isAxiosError(cause) ? cause.response?.status : undefined
    if (status && [400, 401, 403, 404, 422].includes(status)) clearPaymentWarning(warning)
    if (status === 409 && readPaymentWarning(warning)?.attempt === warning.attempt) {
      try {
        sessionStorage.setItem(key(warning), JSON.stringify({ ...warning, status }))
      } catch {
        // The original warning remains in place.
      }
    }
    throw error
  }
}
