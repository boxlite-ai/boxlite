/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

export const REFERRAL_CODE_PARAM = 'referral-code'
export const REFERRAL_CODE_HEADER = 'X-BoxLite-Referral-Code'

const REFERRAL_CODE_PATTERN = /^[ABCDEFGHJKLMNPQRSTUVWXYZ23456789]{10}$/

export function readReferralCode(params: URLSearchParams): string | undefined {
  const values = params.getAll(REFERRAL_CODE_PARAM)
  if (values.length !== 1) return undefined

  const code = values[0].trim().toUpperCase()
  return REFERRAL_CODE_PATTERN.test(code) ? code : undefined
}
