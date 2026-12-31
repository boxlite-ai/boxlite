/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import type { ReactNode } from 'react'
import { ConsoleUsageEnabled, useConsoleAnalytics } from '@/hooks/useConsoleAnalytics'

export function ConsoleTrackerFixture({
  children,
  organizationId = 'org-1',
  subject,
}: {
  children: ReactNode
  organizationId?: string
  subject?: string
}) {
  useConsoleAnalytics(organizationId, new Date(0).toISOString(), subject)
  return <ConsoleUsageEnabled.Provider value>{children}</ConsoleUsageEnabled.Provider>
}
