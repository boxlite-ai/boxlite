/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Button } from '@/components/ui/button'
import { StatCard } from '@/components/ascii'
import { AppCards } from '@/components/apps/AppCards'
import { useMenuReturnFocus } from '@/components/apps/confirm'
import { CreateAppDialog } from '@/components/apps/CreateAppDialog'
import { RecentlyDeleted } from '@/components/apps/RecentlyDeleted'
import { OrganizationScope } from '@/components/apps/OrganizationScope'
import { deleteAppBody, toastDeleted } from '@/components/apps/deleteCopy'
import { AppletAgentGuideLink } from '@/components/apps/spec'
import {
  ResourceErrorNotice,
  ResourceErrorState,
  ResourceFilter,
  ResourceFilterEmptyState,
  ResourceLoadingState,
} from '@/components/ResourceLayout'
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '@/components/ui/alert-dialog'
import { Plus } from '@/components/ui/icon'
import { RoutePath } from '@/enums/RoutePath'
import { useAppMutation, useRestoreApp } from '@/hooks/mutations/useAppMutations'
import { useAppsQuery } from '@/hooks/queries/useAppsQuery'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import type { AppSummary } from '@/lib/apps/types'
import { useAppsScope } from '@/lib/apps/client'
import { handleApiError } from '@/lib/error-handling'
import { useMemo, useState } from 'react'
import { generatePath, useNavigate } from 'react-router-dom'
import { toast } from 'sonner'

// Same rule as Boxes: with a handful of apps the table already says what the cards would.
const FLEET_THRESHOLD = 10

const Apps: React.FC = () => {
  usePageTitle('Applet')
  const { canWrite, canDelete } = useAppsScope()
  const { selectedOrganization } = useSelectedOrganization()
  const navigate = useNavigate()
  const appsQuery = useAppsQuery()
  const { data: apps = [], isFetching, refetch } = appsQuery
  const mutation = useAppMutation()
  const restore = useRestoreApp()
  const [filter, setFilter] = useState('')
  const [createOpen, setCreateOpen] = useState(false)
  const cannotCreate = !canWrite
    ? 'You need App write permission to create Apps.'
    : selectedOrganization?.suspended
      ? `${selectedOrganization.name} is suspended: ${selectedOrganization.suspensionReason}`
      : null
  const [toDelete, setToDelete] = useState<AppSummary | null>(null)
  const menuFocus = useMenuReturnFocus()

  const visible = useMemo(() => {
    const needle = filter.trim().toLowerCase()
    if (!needle) return apps
    return apps.filter((app) => app.name.includes(needle) || (app.url ?? '').includes(needle))
  }, [apps, filter])

  const isEmpty = appsQuery.data?.length === 0
  const retry = { onRetry: () => void refetch(), retrying: isFetching, waiting: appsQuery.waiting }

  const live = apps.filter((app) => app.status === 'live' || app.status === 'degraded').length
  const sleeping = apps.filter((app) => app.status === 'sleeping').length
  const attention = apps.filter((app) => app.status === 'failed').length

  return (
    <div className="resource-page flex-1">
      <header className="resource-page-header mb-0">
        <h1 className="resource-title">Applet</h1>
        <AppletAgentGuideLink />
        {!isEmpty && (
          <>
            <ResourceFilter
              label="Filter apps"
              value={filter}
              onChange={setFilter}
              count={appsQuery.data ? visible.length : '—'}
              disabled={!appsQuery.data}
            />
            <Button
              type="button"
              className="h-11 md:h-[38px]"
              onClick={() => setCreateOpen(true)}
              disabled={!!cannotCreate}
              title={cannotCreate ?? undefined}
            >
              <Plus className="size-3.5" aria-hidden="true" /> New app
            </Button>
          </>
        )}
      </header>
      {!isEmpty && cannotCreate && <p className="text-right text-body text-muted-foreground">{cannotCreate}</p>}

      {apps.length >= FLEET_THRESHOLD && (
        <div className="grid grid-cols-3 gap-3">
          <StatCard label="total apps" value={String(apps.length)} sub="all states" />
          <StatCard label="live" value={String(live)} sub="serving" live={live > 0} />
          <StatCard
            label={attention > 0 ? 'need attention' : 'sleeping'}
            value={String(attention > 0 ? attention : sleeping)}
            sub={attention > 0 ? 'failed' : 'wake on request'}
          />
        </div>
      )}

      {appsQuery.isRefetchError && <ResourceErrorNotice title="Could not refresh apps." {...retry} />}
      {appsQuery.isLoadingError || (appsQuery.waiting && !appsQuery.data) ? (
        <ResourceErrorState title="Could not load apps" {...retry} />
      ) : appsQuery.isPending ? (
        <ResourceLoadingState title="Loading apps…" />
      ) : apps.length > 0 && visible.length === 0 ? (
        <ResourceFilterEmptyState title="No app matches your filter" onClear={() => setFilter('')} />
      ) : (
        <AppCards
          apps={visible}
          onRowClick={(app) => navigate(generatePath(RoutePath.APP_DETAILS, { appId: app.id }))}
          onDelete={
            canDelete
              ? (app) => {
                  menuFocus.remember()
                  setToDelete(app)
                }
              : undefined
          }
          onCreate={cannotCreate ? undefined : () => setCreateOpen(true)}
          cannotCreate={cannotCreate}
        />
      )}

      <RecentlyDeleted />

      <CreateAppDialog
        open={createOpen}
        onOpenChange={setCreateOpen}
        onCreated={(app) => {
          toast.success(`${app.name} is ready for your agent`)
          navigate(`${generatePath(RoutePath.APP_DETAILS, { appId: app.id })}?tab=overview`)
        }}
      />

      <AlertDialog open={!!toDelete} onOpenChange={(open) => !open && setToDelete(null)}>
        <AlertDialogContent className="font-sans" onCloseAutoFocus={menuFocus.restore}>
          <AlertDialogHeader>
            <AlertDialogTitle>Delete {toDelete?.name}?</AlertDialogTitle>
            <AlertDialogDescription asChild className="text-body">
              <div>{toDelete && deleteAppBody(toDelete.name)}</div>
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>Cancel</AlertDialogCancel>
            <AlertDialogAction
              variant="destructive"
              onClick={async () => {
                const target = toDelete
                setToDelete(null)
                if (!target) return
                try {
                  await mutation.mutateAsync({ kind: 'delete', appId: target.id })
                  toastDeleted(target.name, canWrite ? (name) => restore.mutateAsync(name) : undefined)
                } catch (error) {
                  handleApiError(error, 'Failed to delete app')
                }
              }}
            >
              Delete
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </div>
  )
}

export default function AppsPage() {
  return (
    <OrganizationScope>
      <Apps />
    </OrganizationScope>
  )
}
