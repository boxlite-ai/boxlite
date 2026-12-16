/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { InsufficientBalanceError } from '../errors/insufficient-balance.error'
import { noEffect } from '../../common/replay-no-effect'
import { isB2000Stage } from './b2000-stage'

/** One snapshot per API process. Request admission is synchronous. */
export class BillingAdmission {
  private blocked = new Set<string>()

  isBlocked(organizationId: string): boolean {
    return !isB2000Stage() && this.blocked.has(organizationId)
  }

  assertAllowed(organizationId: string): void {
    if (this.isBlocked(organizationId)) throw noEffect(new InsufficientBalanceError())
  }

  replace(organizationIds: readonly string[]): void {
    this.blocked = new Set(organizationIds)
  }
}

export const billingAdmission = new BillingAdmission()
