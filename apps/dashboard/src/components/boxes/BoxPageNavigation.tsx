/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { RoutePath } from '@/enums/RoutePath'
import { TabsNav, TabsNavLink } from '@/components/ui/tabs'
import { TabIcon } from '@/components/ui/TabIcon'
import { cn } from '@/lib/utils'
import { useEffect, useRef } from 'react'
import { generatePath, Link } from 'react-router-dom'

export type BoxView = 'overview' | 'terminal' | 'metrics' | 'logs' | 'audit'

export function BoxPageNavigation({
  boxId,
  current,
  showAuditLogs,
  className,
}: {
  boxId: string
  current: BoxView
  /** Audit needs the read:audit_logs permission. */
  showAuditLogs: boolean
  className?: string
}) {
  const navRef = useRef<HTMLElement>(null)

  useEffect(() => {
    const nav = navRef.current
    if (!nav) return
    const keepCurrentVisible = () => {
      const active = nav.querySelector<HTMLElement>('a[aria-current="page"]')
      if (!active) return
      const navRect = nav.getBoundingClientRect()
      const tabRect = active.getBoundingClientRect()
      if (tabRect.left < navRect.left) {
        nav.scrollLeft += tabRect.left - navRect.left
      } else if (tabRect.right > navRect.right) {
        nav.scrollLeft += tabRect.right - navRect.right
      }
    }
    keepCurrentVisible()
    if (typeof ResizeObserver === 'undefined') return
    const observer = new ResizeObserver(keepCurrentVisible)
    observer.observe(nav)
    return () => observer.disconnect()
  }, [current, showAuditLogs])

  return (
    <TabsNav
      ref={navRef}
      aria-label="Box pages"
      className={cn(
        'max-w-full overflow-x-auto overflow-y-hidden max-[460px]:justify-between max-[460px]:gap-1 max-[460px]:[&_a]:px-1 max-[460px]:[&_a]:text-meta max-[460px]:[&_.tab-icon]:hidden',
        className,
      )}
    >
      {(
        [
          { page: 'overview', label: 'Overview', path: RoutePath.BOX_DETAILS, icon: 'overview' },
          { page: 'terminal', label: 'Terminal', path: RoutePath.BOX_TERMINAL, icon: 'terminal' },
          { page: 'metrics', label: 'Metrics', path: RoutePath.BOX_METRICS, icon: 'chart' },
          { page: 'logs', label: 'Logs', path: RoutePath.BOX_LOGS, icon: 'list' },
          { page: 'audit', label: 'Audit', path: RoutePath.BOX_AUDIT, icon: 'document' },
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
