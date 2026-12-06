/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { InsufficientBalanceError } from '../errors/insufficient-balance.error'
import { noEffect } from '../../common/replay-no-effect'

/** One snapshot per API process. Request admission and stream registration are synchronous. */
export class BillingAdmission {
  private blocked = new Set<string>()
  private readonly streams = new Map<string, Set<() => void>>()

  isBlocked(organizationId: string): boolean {
    return this.blocked.has(organizationId)
  }

  assertAllowed(organizationId: string): void {
    if (this.isBlocked(organizationId)) throw noEffect(new InsufficientBalanceError())
  }

  replace(organizationIds: readonly string[]): void {
    const blocked = new Set(organizationIds)
    this.blocked = blocked
    for (const [org, streams] of this.streams) {
      if (!blocked.has(org)) continue
      this.streams.delete(org)
      for (const close of streams) close()
    }
  }

  register(organizationId: string, close: () => void): () => void {
    this.assertAllowed(organizationId)
    const streams = this.streams.get(organizationId) ?? new Set<() => void>()
    this.streams.set(organizationId, streams)
    streams.add(close)
    return () => {
      streams.delete(close)
      if (streams.size === 0 && this.streams.get(organizationId) === streams) this.streams.delete(organizationId)
    }
  }
}

export const billingAdmission = new BillingAdmission()
