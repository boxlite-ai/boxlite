/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import type { AccountFactsService } from '../src/analytics/services/account-facts.service'

/** Transport tests cover events without the daily account facts, which have their own database suite. */
export const noAccountFacts = {
  async attach(_userId: string, deliver: () => Promise<boolean>) {
    await deliver()
  },
  async identifyOrganization() {},
  async identifyPlan() {},
} as unknown as AccountFactsService
