/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { PaymentBrand } from './PaymentBrand'
import type { PaymentMethod } from '@/billing-api'
import { AsciiButton, Panel, SectionTitle } from '@/components/ascii'
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '@/components/ui/alert-dialog'
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from '@/components/ui/dropdown-menu'
import { MoreHorizontal, Plus } from '@/components/ui/icon'
import { ResourceErrorNotice, ResourceLoadingState } from '@/components/ResourceLayout'
import { Spinner } from '@/components/ui/spinner'
import { useState } from 'react'

type PaymentMethodsPanelProps = {
  paymentMethods: PaymentMethod[]
  isLoading: boolean
  isError: boolean
  isUpdating: boolean
  onRetry: () => void
  isAddLoading: boolean
  onAdd: () => void
  onSetDefault: (paymentMethodId: string) => void
  onRemove: (paymentMethodId: string) => void
}

type PaymentMethodDisplay = {
  brand: string
  cardNumber: string
  expiry: string | null
}

function paymentMethodDisplay(details: Record<string, unknown>): PaymentMethodDisplay {
  const brand =
    typeof details.brand === 'string' && /^[a-z0-9 -]{1,24}$/i.test(details.brand.trim())
      ? details.brand.trim().toUpperCase()
      : 'CARD'
  const last4 = typeof details.last4 === 'string' && /^\d{4}$/.test(details.last4) ? details.last4 : null
  const expMonth = details.expMonth
  const expYear = details.expYear
  const hasExpiry =
    typeof expMonth === 'number' &&
    Number.isInteger(expMonth) &&
    expMonth >= 1 &&
    expMonth <= 12 &&
    typeof expYear === 'number' &&
    Number.isInteger(expYear) &&
    expYear >= 0

  return {
    brand,
    cardNumber: last4 ? `•••• ${last4}` : 'Saved card',
    expiry: hasExpiry ? `exp ${String(expMonth).padStart(2, '0')}/${String(expYear).padStart(2, '0').slice(-2)}` : null,
  }
}

function AddCardButton({ isLoading, onClick }: { isLoading: boolean; onClick: () => void }) {
  return (
    <AsciiButton className="h-11 w-full sm:h-9 sm:w-auto" onClick={onClick} disabled={isLoading}>
      {isLoading ? <Spinner /> : <Plus className="size-3.5" strokeWidth={2.4} />}
      Add payment method
    </AsciiButton>
  )
}

/** Lists saved cards with set-default and remove actions; adding a card stays available in every state. */
export function PaymentMethodsPanel({
  paymentMethods,
  isLoading,
  isError,
  isUpdating,
  onRetry,
  isAddLoading,
  onAdd,
  onSetDefault,
  onRemove,
}: PaymentMethodsPanelProps) {
  const [pendingRemovalId, setPendingRemovalId] = useState<string | null>(null)
  // Resolved against the current list: a card that became the default or
  // disappeared while the dialog was open closes it for good.
  const pendingRemoval =
    !isError && !isUpdating && paymentMethods.find((method) => method.id === pendingRemovalId && !method.isDefault)
  if (pendingRemovalId && !pendingRemoval) setPendingRemovalId(null)
  const removalDisplay = pendingRemoval ? paymentMethodDisplay(pendingRemoval.details) : null
  // The default card leads; the rest keep the API's order (sort is stable).
  const orderedMethods = [...paymentMethods].sort((a, b) => Number(b.isDefault) - Number(a.isDefault))

  return (
    <section className="flex min-w-0 flex-col">
      <SectionTitle title="Payment methods" />

      <Panel className="flex flex-1 flex-col divide-y divide-border">
        {isLoading ? (
          <div className="px-[22px] py-5">
            <ResourceLoadingState title="Loading payment methods…" />
          </div>
        ) : isError ? (
          <div className="px-[22px] py-5">
            <ResourceErrorNotice title="Payment methods unavailable" retrying={isUpdating} onRetry={onRetry} />
          </div>
        ) : paymentMethods.length > 0 ? (
          <ul aria-label="Saved payment methods" className="w-full divide-y divide-border">
            {orderedMethods.map((method) => {
              const display = paymentMethodDisplay(method.details)
              return (
                <li key={method.id} className="flex items-center justify-between gap-2 px-4 py-4 sm:px-5">
                  <div className="min-w-0">
                    <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-2">
                      <PaymentBrand brand={display.brand} />
                      <span className="font-mono text-em tabular-nums text-foreground">{display.cardNumber}</span>
                      {display.expiry && (
                        <span className="font-mono text-meta tabular-nums text-muted-foreground">{display.expiry}</span>
                      )}
                      {method.isDefault && (
                        <span className="rounded-inset bg-selection px-2 py-0.5 text-meta font-medium text-selection-foreground">
                          Default
                        </span>
                      )}
                    </div>
                    {method.isDefault && (
                      <p className="mt-3 font-sans text-meta text-muted-foreground">
                        Your default card is used for subscription renewals and top-ups.
                      </p>
                    )}
                  </div>
                  {!method.isDefault && (
                    <DropdownMenu>
                      <DropdownMenuTrigger asChild>
                        <AsciiButton
                          variant="quiet"
                          size="icon"
                          aria-label={`Actions for ${display.brand} ${display.cardNumber}`}
                          disabled={isUpdating}
                        >
                          <MoreHorizontal className="h-4 w-4" />
                        </AsciiButton>
                      </DropdownMenuTrigger>
                      <DropdownMenuContent align="end">
                        <DropdownMenuItem
                          disabled={isUpdating}
                          className="cursor-pointer"
                          onSelect={() => onSetDefault(method.id)}
                        >
                          Set as default
                        </DropdownMenuItem>
                        <DropdownMenuItem
                          className="cursor-pointer text-destructive-foreground"
                          disabled={isUpdating}
                          onSelect={() => setPendingRemovalId(method.id)}
                        >
                          Remove
                        </DropdownMenuItem>
                      </DropdownMenuContent>
                    </DropdownMenu>
                  )}
                </li>
              )
            })}
          </ul>
        ) : null}

        <div className="mt-auto flex flex-wrap items-center justify-between gap-3 p-4 sm:p-5">
          <div className="min-w-0">
            {!isLoading && !isError && paymentMethods.length === 0 && (
              <p className="mb-1 font-sans text-body text-muted-foreground">No cards on file yet.</p>
            )}
            <p className="font-sans text-meta text-muted-foreground">
              Adding a card places a temporary $0.50 verification hold, refunded automatically.
            </p>
          </div>
          <AddCardButton isLoading={isAddLoading} onClick={onAdd} />
        </div>
      </Panel>

      <AlertDialog open={!!pendingRemoval} onOpenChange={(open) => !open && setPendingRemovalId(null)}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>
              Remove {removalDisplay?.brand} {removalDisplay?.cardNumber}?
            </AlertDialogTitle>
            <AlertDialogDescription>The card will no longer be available for charges.</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>Cancel</AlertDialogCancel>
            <AlertDialogAction onClick={() => pendingRemoval && onRemove(pendingRemoval.id)}>Remove</AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </section>
  )
}
