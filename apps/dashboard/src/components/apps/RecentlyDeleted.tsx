/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ResourceErrorNotice, ResourceErrorState } from '@/components/ResourceLayout'
import { useAppsScope } from '@/lib/apps/client'
import { usePurgeApp, useRestoreApp } from '@/hooks/mutations/useAppMutations'
import { useDeletedApps } from '@/hooks/queries/useAppsQuery'
import { relTime, relFuture } from '@/lib/apps/format'
import type { DeletedApp } from '@/lib/apps/types'
import { handleApiError } from '@/lib/error-handling'
import { useState } from 'react'
import { toast } from 'sonner'
import { GridHeader, GridRow, HoverActions, SectionTitle } from './spec'
import { ToolButton } from './SubNav'
import { useConfirm } from './confirm'

// Retained Apps can be restored before their purge date or permanently removed now.

const GRID = 'grid-cols-[minmax(0,1.4fr)_minmax(0,1fr)_minmax(0,1.4fr)_180px] gap-3'

export function RecentlyDeleted() {
  const { canDelete, canWrite } = useAppsScope()
  const { data: deleted = [], isLoadingError, isRefetchError, refetch, isFetching } = useDeletedApps()
  const restore = useRestoreApp()
  const purge = usePurgeApp()
  const [confirm, confirmElement] = useConfirm()
  const [busy, setBusy] = useState<{ name: string; action: 'restore' | 'delete' } | null>(null)
  const retry = { onRetry: () => void refetch(), retrying: isFetching }
  if (isLoadingError) return <ResourceErrorState title="Could not load recently deleted apps" {...retry} />
  if (!isRefetchError && deleted.length === 0) return null
  const runRestore = async (app: DeletedApp) => {
    if (Date.parse(app.purgeAfter) <= Date.now()) {
      toast.error(`Could not restore ${app.name}`, { description: 'The retention period has ended.' })
      return
    }
    setBusy({ name: app.name, action: 'restore' })
    try {
      await restore.mutateAsync(app.name)
      toast.success(`${app.name} restored`, { description: 'The app is back in your Apps list.' })
    } catch (error) {
      handleApiError(error, `Could not restore ${app.name}`)
    } finally {
      setBusy(null)
    }
  }
  const runDelete = async (name: string) => {
    const ok = await confirm({
      title: `Permanently delete ${name}?`,
      body: `Permanently removes ${name}, all its environments and retained data. This cannot be undone.`,
      confirmLabel: 'Delete permanently',
      danger: true,
      typeToConfirm: name,
    })
    if (!ok) return
    setBusy({ name, action: 'delete' })
    try {
      await purge.mutateAsync(name)
      toast.success(`${name} permanently deleted`)
    } catch (error) {
      handleApiError(error, `Could not permanently delete ${name}`)
    } finally {
      setBusy(null)
    }
  }
  return (
    <>
      <section className="mt-8" aria-label="Recently deleted">
        <SectionTitle title="Recently deleted" count={deleted.length || undefined} />
        {isRefetchError && <ResourceErrorNotice title="Could not refresh recently deleted apps." {...retry} />}
        {deleted.length > 0 && (
          <div>
            <GridHeader className="record-head" grid={GRID} columns={['Name', 'Deleted', 'Scheduled deletion', '']} />
            {deleted.map((app) => {
              const expired = Date.parse(app.purgeAfter) <= Date.now()
              return (
                <GridRow key={app.name} grid={GRID} className="record-row">
                  <span className="truncate text-muted-foreground">{app.name}</span>
                  <span
                    data-field="Deleted"
                    className="text-muted-foreground"
                    title={new Date(app.deletedAt).toLocaleString('en-US')}
                  >
                    {relTime(app.deletedAt)}
                  </span>
                  <span data-field="Scheduled deletion" className="text-foreground" title={app.purgeAfter}>
                    {new Date(app.purgeAfter).toLocaleString('en-US', { dateStyle: 'medium', timeStyle: 'short' })} ·{' '}
                    {relFuture(app.purgeAfter)}
                  </span>
                  <HoverActions className="record-actions">
                    <ToolButton
                      disabled={!canWrite || !!busy || expired || isRefetchError}
                      loading={busy?.name === app.name && busy.action === 'restore'}
                      label={`Restore ${app.name}`}
                      title={
                        expired ? 'The retention period has ended; this App can no longer be restored.' : undefined
                      }
                      onClick={() => void runRestore(app)}
                    >
                      Restore
                    </ToolButton>
                    <ToolButton
                      danger
                      disabled={!canDelete || !!busy || isRefetchError}
                      loading={busy?.name === app.name && busy.action === 'delete'}
                      label={`Delete ${app.name}`}
                      onClick={() => void runDelete(app.name)}
                    >
                      Delete
                    </ToolButton>
                  </HoverActions>
                </GridRow>
              )
            })}
          </div>
        )}
      </section>
      {confirmElement}
    </>
  )
}
