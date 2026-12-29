/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ConsoleBrand } from '@/assets/Logo'
import { RoutePath } from '@/enums/RoutePath'
import { readSidebarExpanded } from '@/lib/sidebar'
import { ListFilter, Search } from './ui/icon'
import { boxFilterLabel, boxSearchPlaceholder } from './BoxTable/filterLabels'
import { LoadingStatus } from './LoadingStatus'

/** This fallback also runs outside BrowserRouter. Never render an account or a URL parameter here. */
export default function LoadingFallback() {
  const { pathname, search } = window.location
  if (pathname !== RoutePath.DASHBOARD && !pathname.startsWith(RoutePath.DASHBOARD + '/')) {
    return (
      <div className="grid min-h-svh place-items-center px-4">
        <LoadingStatus title="Loading your session…" offerHelp />
      </div>
    )
  }

  const boxes = pathname.replace(/\/$/, '') === RoutePath.BOXES && new URLSearchParams(search).get('onboarding') !== '1'
  return (
    <div className="workspace min-h-svh" data-sidebar={readSidebarExpanded() ? 'open' : 'closed'}>
      <div className="workspace-navigation" aria-hidden="true">
        <div className="workspace-identity max-lg:ml-10">
          <div className="console-identity">
            <ConsoleBrand />
          </div>
        </div>
      </div>
      <div className="workspace-content box-workspace flex-1">
        {boxes && (
          <div className="box-toolbar" aria-hidden="true">
            <span className="resource-title">Boxes</span>
            <div className="box-tools box-entry-labels">
              <span className="resource-filter console-input-surface text-muted-foreground">
                <Search className="size-4 shrink-0" />
                <span className="font-sans text-body">{boxSearchPlaceholder}</span>
              </span>
              <span className="box-filter-toggle">
                <ListFilter className="size-4" />
                {boxFilterLabel}
              </span>
            </div>
          </div>
        )}
        <LoadingStatus title={boxes ? 'Loading Boxes…' : 'Loading workspace…'} offerHelp />
      </div>
    </div>
  )
}
