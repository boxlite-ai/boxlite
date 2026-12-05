/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import type { ReactNode } from 'react'
import { useConsoleAnalytics } from '@/hooks/useConsoleAnalytics'

export function ConsoleTrackerFixture({
  children,
  organizationId = 'org-1',
}: {
  children: ReactNode
  organizationId?: string
}) {
  useConsoleAnalytics(organizationId, new Date(0).toISOString())
  return children
}
