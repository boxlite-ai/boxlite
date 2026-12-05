/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { RoutePath } from '@/enums/RoutePath'
import { TabsNav, TabsNavLink } from '@/components/ui/tabs'
import { TabIcon } from '@/components/ui/TabIcon'
import { generatePath, Link } from 'react-router-dom'

export type BoxView = 'overview' | 'terminal' | 'audit'

export function BoxPageNavigation({
  boxId,
  current,
  showAuditLogs,
  className,
}: {
  boxId: string
  current: BoxView
  /** Audit Logs needs the read:audit_logs permission. */
  showAuditLogs: boolean
  className?: string
}) {
  return (
    <TabsNav aria-label="Box pages" className={className}>
      {(
        [
          { page: 'overview', label: 'Overview', path: RoutePath.BOX_DETAILS, icon: 'overview' },
          { page: 'terminal', label: 'Terminal', path: RoutePath.BOX_TERMINAL, icon: 'terminal' },
          { page: 'audit', label: 'Audit Logs', path: RoutePath.BOX_AUDIT_LOGS, icon: 'document' },
        ] as const
      )
        .filter(({ page }) => showAuditLogs || page !== 'audit')
        .map(({ page, label, path, icon }) => (
          <TabsNavLink key={page} active={current === page} asChild>
            <Link to={generatePath(path, { boxId })}>
              <TabIcon name={icon} />
              {label}
            </Link>
          </TabsNavLink>
        ))}
    </TabsNav>
  )
}
