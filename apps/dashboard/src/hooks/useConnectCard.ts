/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { createElement, useCallback } from 'react'
import { toast } from 'sonner'
import { clearPendingPlanUpgrade } from '@/lib/pending-plan-upgrade'
import { useFetchOwnerCheckoutUrlQuery, useIsOwnerCheckoutUrlFetching } from './queries/billingQueries'

export function openCheckout(popup: Window | null, url: string) {
  if (popup && !popup.closed) {
    popup.location.href = url
    return
  }
  toast.info('Continue on Stripe', {
    description: 'The checkout tab could not be opened.',
    action: createElement(
      'a',
      {
        href: url,
        target: '_blank',
        rel: 'noopener noreferrer',
        className: 'font-medium underline underline-offset-4',
      },
      'Open Stripe',
    ),
    duration: Infinity,
    closeButton: true,
  })
}

export function useConnectCard() {
  const fetchCheckoutUrl = useFetchOwnerCheckoutUrlQuery()
  const isPending = useIsOwnerCheckoutUrlFetching()

  const connectCard = useCallback(async () => {
    clearPendingPlanUpgrade()
    const newWindow = window.open('', '_blank')
    try {
      const url = await fetchCheckoutUrl()
      openCheckout(newWindow, url)
    } catch (error) {
      newWindow?.close()
      toast.error('Failed to fetch checkout url', {
        description: String(error),
      })
    }
  }, [fetchCheckoutUrl])

  return { connectCard, isPending }
}
