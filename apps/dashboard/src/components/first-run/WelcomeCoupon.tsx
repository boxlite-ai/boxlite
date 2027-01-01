/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { useId, useRef, useState } from 'react'
import { toast } from 'sonner'
import { AsciiButton } from '@/components/ascii'
import { Input } from '@/components/ui/input'
import { Spinner } from '@/components/ui/spinner'
import { useRedeemCouponMutation } from '@/hooks/mutations/useRedeemCouponMutation'

export function WelcomeCoupon({
  organizationId,
  pending,
  onRedeemed,
  onBack,
}: {
  organizationId: string
  pending: boolean
  onRedeemed: () => void
  onBack: () => void
}) {
  const fieldId = useId()
  const [code, setCode] = useState('')
  const redeem = useRedeemCouponMutation()
  const submitting = useRef(false)

  return (
    <form
      className="space-y-3 px-6 pb-5"
      onSubmit={(event) => {
        event.preventDefault()
        if (pending || submitting.current || !code.trim()) return
        submitting.current = true
        // The mutation refreshes Wallet even if the owner closes this form before it finishes.
        redeem.mutate(
          { organizationId, couponCode: code },
          {
            onSuccess(message) {
              toast.success(message)
              onRedeemed()
            },
            onSettled() {
              submitting.current = false
            },
          },
        )
      }}
    >
      <label htmlFor={fieldId} className="block text-body font-medium">
        Coupon code
      </label>
      <Input
        id={fieldId}
        autoFocus
        autoComplete="off"
        spellCheck={false}
        value={code}
        readOnly={pending}
        aria-invalid={redeem.isError}
        aria-describedby={redeem.isError ? fieldId + '-error' : undefined}
        onChange={(event) => {
          setCode(event.target.value)
          if (redeem.isError) redeem.reset()
        }}
      />
      {redeem.isError && (
        <p
          role="alert"
          id={fieldId + '-error'}
          className="text-meta text-destructive-foreground [overflow-wrap:anywhere]"
        >
          {redeem.error instanceof Error ? redeem.error.message : String(redeem.error)}
        </p>
      )}
      <div className="flex flex-wrap justify-end gap-2">
        <AsciiButton disabled={pending} onClick={onBack}>
          Back
        </AsciiButton>
        <AsciiButton type="submit" variant="primary" disabled={!code.trim() || pending} aria-busy={pending}>
          {pending && <Spinner aria-hidden="true" />} Redeem
        </AsciiButton>
      </div>
    </form>
  )
}
