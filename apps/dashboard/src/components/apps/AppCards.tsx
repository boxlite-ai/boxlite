/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from '@/components/ui/dropdown-menu'
import { ArrowUpRight, Plus, Trash2 } from '@/components/ui/icon'
import { actorName, appStatusOf, capitalize, relTime, VISIBILITY_LABEL } from '@/lib/apps/format'
import { useOpenApp } from '@/lib/apps/open'
import { AppImage } from '@/lib/apps/download'
import type { AppSummary } from '@/lib/apps/types'
import { cn } from '@/lib/utils'
import { useState } from 'react'
import { MoreButton, StatusBadge } from './spec'
import { Link, generatePath } from 'react-router-dom'
import { Button } from '@/components/ui/button'
import { AppHostingIllustration } from './AppHostingIllustration'
import { AgentLogos } from './AgentLogos'
import { RoutePath } from '@/enums/RoutePath'

const GRID = 'grid grid-cols-1 gap-4 lg:grid-cols-2 2xl:grid-cols-3'

export function AppCards({
  apps,
  onRowClick,
  onDelete,
  onCreate,
  cannotCreate,
}: {
  apps: AppSummary[]
  onRowClick: (app: AppSummary) => void
  onDelete?: (app: AppSummary) => void
  onCreate?: () => void
  cannotCreate?: string | null
}) {
  const openApp = useOpenApp()
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      {apps.length === 0 ? (
        <section className="flex flex-1 flex-col items-center justify-center gap-4 px-6 py-6 text-center">
          <AppHostingIllustration className="max-h-52 max-w-md" />
          <div className="space-y-3">
            <h2 className="font-display text-section font-semibold">Create your first app</h2>
            <p className="text-body leading-relaxed text-muted-foreground">Build and deploy your app with a prompt.</p>
          </div>
          <div className="flex flex-wrap items-center justify-center gap-x-5 gap-y-3 py-2">
            <p className="text-meta text-muted-foreground">Works well with your coding agent</p>
            <AgentLogos className="gap-5 [&>svg]:size-5" />
          </div>
          {onCreate && (
            <Button type="button" onClick={onCreate}>
              <Plus className="size-3.5" aria-hidden="true" /> New app
            </Button>
          )}
          {cannotCreate && <p className="max-w-lg text-body text-muted-foreground">{cannotCreate}</p>}
        </section>
      ) : (
        <div className={GRID}>
          {apps.map((app) => {
            const status = appStatusOf(app.status)
            return (
              <article
                key={app.id}
                className="group relative min-w-0 rounded-surface border border-border bg-card transition-colors hover:border-muted-foreground/60"
              >
                <AppPreview key={app.previewSrc || app.id} app={app} />
                <div className="space-y-3 p-5">
                  <div className="flex min-w-0 items-start justify-between gap-3">
                    <h2 className="min-w-0 truncate font-sans text-body font-semibold" title={app.name}>
                      <Link
                        to={generatePath(RoutePath.APP_DETAILS, { appId: app.id })}
                        aria-label={`Open ${app.name}`}
                        className="rounded-inset outline-none after:absolute after:inset-0 after:rounded-surface focus-visible:ring-2 focus-visible:ring-brand focus-visible:ring-offset-2 focus-visible:ring-offset-card"
                      >
                        {app.name}
                      </Link>
                    </h2>
                    <StatusBadge label={status.label} color={status.color} />
                  </div>
                  <div className="min-w-0 space-y-1">
                    <div className="truncate font-mono text-meta text-muted-foreground" title={app.url ?? undefined}>
                      {app.status === 'draft' || !app.url ? (
                        <span className="font-sans">
                          {app.status === 'draft' ? 'Not published' : 'URL unavailable'}
                        </span>
                      ) : (
                        app.url.replace(/^https?:\/\//, '').replace(/\/$/, '')
                      )}
                    </div>
                    <div className="font-sans text-meta text-muted-foreground">
                      {capitalize(VISIBILITY_LABEL[app.visibility])}
                      {app.environments > 1 && ` · ${app.environments} environments`}
                    </div>
                  </div>
                  {app.progress && <p className="break-words text-meta text-warning">{app.progress}</p>}
                  {app.attention && !app.progress && (
                    <p className="break-words text-meta text-destructive">{app.attention}</p>
                  )}
                  {app.status === 'draft' && !!app.liveIn?.length && (
                    <p className="break-words text-meta text-muted-foreground">Running in {app.liveIn.join(', ')}</p>
                  )}
                </div>
                <div className="flex min-w-0 items-center justify-between gap-3 border-t border-border px-5 py-3">
                  <div
                    className="min-w-0 truncate font-sans text-meta text-muted-foreground"
                    title={
                      app.lastDeploy
                        ? `Last deployment ${app.lastDeploy.releaseId} · ${relTime(app.lastDeploy.at)} · ${actorName(app.lastDeploy.by, { short: true })}`
                        : undefined
                    }
                  >
                    {app.lastDeploy ? (
                      <>
                        {app.lastDeploy.releaseId} · {relTime(app.lastDeploy.at)}
                      </>
                    ) : (
                      'No deployments yet'
                    )}
                  </div>
                  <div className="relative z-10 flex shrink-0 items-center gap-2">
                    {app.url && app.status !== 'draft' && app.lastDeploy && (
                      <button
                        type="button"
                        onClick={() => void openApp(app.id, 'main')}
                        aria-label={`Open app ${app.name} in a new tab`}
                        className="inline-flex items-center gap-1.5 font-sans text-meta text-muted-foreground outline-none hover:text-foreground focus-visible:ring-2 focus-visible:ring-brand"
                      >
                        Open app <ArrowUpRight className="size-4" />
                      </button>
                    )}
                    <DropdownMenu>
                      <DropdownMenuTrigger asChild>
                        <MoreButton />
                      </DropdownMenuTrigger>
                      <DropdownMenuContent align="end" className="min-w-48 font-sans">
                        <DropdownMenuItem className="cursor-pointer" onClick={() => onRowClick(app)}>
                          Open app page
                        </DropdownMenuItem>
                        <DropdownMenuItem
                          variant="destructive"
                          className="cursor-pointer"
                          disabled={!onDelete}
                          onClick={() => onDelete?.(app)}
                        >
                          <Trash2 className="size-4" />
                          Delete
                        </DropdownMenuItem>
                      </DropdownMenuContent>
                    </DropdownMenu>
                  </div>
                </div>
              </article>
            )
          })}
        </div>
      )}
      {apps.length > 0 && (
        <div className="resource-footer mt-auto">
          Showing {apps.length} {apps.length === 1 ? 'app' : 'apps'}
        </div>
      )}
    </div>
  )
}

/** Keep the fallback visible until the authenticated screenshot has actually loaded. */
function AppPreview({ app }: { app: AppSummary }) {
  const [loaded, setLoaded] = useState(false)
  return (
    <div className="relative flex aspect-video items-center justify-center overflow-hidden rounded-t-surface border-b border-border bg-muted/20">
      <AppHostingIllustration
        compact
        draft={app.status === 'draft'}
        className="absolute inset-[18%] size-[64%] opacity-80"
      />
      {app.previewSrc && (
        <AppImage
          path={app.previewSrc}
          alt=""
          loading="lazy"
          onLoad={() => setLoaded(true)}
          onError={() => setLoaded(false)}
          className={cn(
            'absolute inset-0 size-full object-cover object-top',
            !loaded && 'opacity-0',
            app.status === 'sleeping' && 'grayscale',
          )}
        />
      )}
    </div>
  )
}
