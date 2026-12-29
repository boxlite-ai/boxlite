/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

/** Active wallet entries. Grant and expiry times are Unix seconds. */
export interface WalletCreditDetail {
  type: 'planIncluded' | 'granted' | 'purchased'
  includeCreditCents: number
  remainingCreditCents: number
  consumedCreditCents: number
  grantedAt: number
  expiresAt?: number
}

export interface OrganizationWallet {
  /** Settled total, including subscription credits and debt. */
  balanceCents: number
  ongoingBalanceCents: number
  creditDetails?: WalletCreditDetail[]
  name: string
  creditCardConnected: boolean

  automaticTopUp?: AutomaticTopUp
  creditGrantedCents?: number
  creditRemainingCents?: number
  /**
   * The organization's top-up discount as 4-decimal text in (0, 1]:
   * `'1.0000'` is none, and below it top-ups are discounted by (1 − m), so
   * `'0.7000'` is 30% off. That holds only for a billing API that prices
   * top-ups at this multiplier. Absent reads as no discount.
   */
  usageChargeMultiplier?: string
}

export type AutomaticTopUp = {
  thresholdAmount: number
  targetAmount: number
}

export interface WalletTopUpRequest {
  amountCents: number
}

export interface PaymentUrl {
  url: string
}
