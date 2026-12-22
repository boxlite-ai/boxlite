import {
  ResourceFilter,
  ResourceLoadingState,
  ResourceErrorState,
  ResourceErrorNotice,
} from '@/components/ResourceLayout'
/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { CheckpointCreateDialog } from '@/components/CheckpointCreateDialog'
import { useCheckpointCapabilities } from '@/hooks/queries/useCheckpointCapabilities'
import { OrganizationSuspendedError } from '@/api/errors'
import { AsciiButton } from '@/components/ascii'
import { CreateBoxDialog } from '@/components/Box/CreateBoxDialog'
import { BoxTable } from '@/components/BoxTable'
import { LayoutDashboard, List, Plus } from '@/components/ui/icon'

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
import { Button } from '@/components/ui/button'
import { DEFAULT_PAGE_SIZE } from '@/constants/Pagination'
import { RoutePath } from '@/enums/RoutePath'
import { useApi } from '@/hooks/useApi'
import { deleteBoxViaBoxApi, formatLifecycleSeconds, startBoxViaBoxApi, stopBoxViaBoxApi } from '@/lib/cloudBox'
import { useConfig } from '@/hooks/useConfig'
import { useNotificationSocket } from '@/hooks/useNotificationSocket'
import {
  DEFAULT_BOX_SORTING,
  getBoxesQueryKey,
  BoxFilters,
  BoxQueryParams,
  BoxSorting,
  useBoxes,
} from '@/hooks/useBoxes'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { createBulkActionToast } from '@/lib/bulk-action-toast'
import { handleApiError } from '@/lib/error-handling'
import {
  mergeOnboardingProgress,
  ONBOARDING_PROGRESS_EVENT,
  readOnboardingProgress,
  type OnboardingProgress,
} from '@/lib/onboarding-progress'
import { getBoxRouteId } from '@/lib/box-identity'
import { pluralize } from '@/lib/utils'
import {
  OrganizationRolePermissionsEnum,
  OrganizationUserRoleEnum,
  Box,
  BoxDesiredState,
  BoxState,
} from '@boxlite-ai/api-client'
import { QueryKey, useQuery, useQueryClient } from '@tanstack/react-query'
import React, { useCallback, useEffect, useMemo, useState } from 'react'
import { useAuth } from 'react-oidc-context'
import { generatePath, useNavigate } from 'react-router-dom'
import { usePageTitle } from '@/hooks/usePageTitle'
import { getBoxDisplayName } from '@/lib/box-identity'
import { toast } from 'sonner'

/** Lists and filters paginated Boxes, with permission-gated lifecycle actions. */
const Boxes: React.FC = () => {
  usePageTitle('Boxes')
  const api = useApi()
  const { boxApi } = api
  const { user } = useAuth()
  const userId = user?.profile.sub
  const navigate = useNavigate()
  const { notificationSocket } = useNotificationSocket()
  const config = useConfig()
  const queryClient = useQueryClient()
  const { selectedOrganization, authenticatedUserOrganizationMember, authenticatedUserHasPermission } =
    useSelectedOrganization()
  const [createBoxOpen, setCreateBoxOpen] = useState(false)
  const checkpointCapabilities = useCheckpointCapabilities()
  const [checkpointSource, setCheckpointSource] = useState<{ box: Box; organizationId: string } | null>(null)
  useEffect(() => setCheckpointSource(null), [selectedOrganization?.id])
  const [onboardingProgress, setOnboardingProgress] = useState<OnboardingProgress>(() => readOnboardingProgress(userId))

  const updateOnboardingProgress = useCallback(
    (progress: OnboardingProgress) => {
      setOnboardingProgress(mergeOnboardingProgress(userId, progress))
    },
    [userId],
  )

  useEffect(() => {
    setOnboardingProgress(readOnboardingProgress(userId))
  }, [userId])

  useEffect(() => {
    const handleOnboardingProgress = (event: Event) => {
      const progress = (event as CustomEvent<OnboardingProgress>).detail
      setOnboardingProgress(progress ?? readOnboardingProgress(userId))
    }

    window.addEventListener(ONBOARDING_PROGRESS_EVENT, handleOnboardingProgress)
    return () => window.removeEventListener(ONBOARDING_PROGRESS_EVENT, handleOnboardingProgress)
  }, [userId])

  // Pagination

  const [paginationParams, setPaginationParams] = useState({
    pageIndex: 0,
    pageSize: DEFAULT_PAGE_SIZE,
  })

  const handlePaginationChange = useCallback(({ pageIndex, pageSize }: { pageIndex: number; pageSize: number }) => {
    setPaginationParams({ pageIndex, pageSize })
  }, [])

  // Filters

  const [view, setView] = useState<'cards' | 'list'>('cards')
  const [filters, setFilters] = useState<BoxFilters>({})

  const handleFiltersChange = useCallback((filters: BoxFilters) => {
    setFilters(filters)
    setPaginationParams((prev) => ({ ...prev, pageIndex: 0 }))
  }, [])

  // Sorting

  const [sorting, setSorting] = useState<BoxSorting>(DEFAULT_BOX_SORTING)

  const handleSortingChange = useCallback((sorting: BoxSorting) => {
    setSorting(sorting)
    setPaginationParams((prev) => ({ ...prev, pageIndex: 0 }))
  }, [])

  // Boxes Data

  const queryParams = useMemo<BoxQueryParams>(
    () => ({
      page: paginationParams.pageIndex + 1, // 1-indexed
      pageSize: paginationParams.pageSize,
      filters: filters,
      sorting: sorting,
    }),
    [paginationParams, filters, sorting],
  )

  const baseQueryKey = useMemo<QueryKey>(() => getBoxesQueryKey(selectedOrganization?.id), [selectedOrganization?.id])

  const queryKey = useMemo<QueryKey>(
    () => getBoxesQueryKey(selectedOrganization?.id, queryParams),
    [selectedOrganization?.id, queryParams],
  )

  const {
    data: boxesData,
    isLoading: boxesDataIsLoading,
    isPlaceholderData: boxesDataIsPlaceholderData,
    error: boxesDataError,
    isFetching: boxesFetching,
    refetch: refetchBoxes,
  } = useBoxes(queryKey, queryParams)
  const hasBoxes = (boxesData?.items.length ?? 0) > 0 || (boxesData?.total ?? 0) > 0

  const updateBoxInCache = useCallback(
    (boxId: string, updates: Partial<Box>) => {
      queryClient.setQueryData(queryKey, (oldData: any) => {
        if (!oldData?.items) return oldData
        return {
          ...oldData,
          items: oldData.items.map((box: Box) => (box.id === boxId ? { ...box, ...updates } : box)),
        }
      })
    },
    [queryClient, queryKey],
  )

  /** Removes a cached row once; terminal events refetch totals for unknown off-page filter membership. */
  const removeBoxFromCache = useCallback(
    (boxId: string) => {
      queryClient.setQueryData(queryKey, (oldData: any) => {
        if (!oldData?.items) return oldData
        const nextItems = oldData.items.filter((box: Box) => box.id !== boxId)
        if (nextItems.length === oldData.items.length) return oldData
        return {
          ...oldData,
          items: nextItems,
          total: Math.max((oldData.total ?? nextItems.length) - 1, nextItems.length),
        }
      })
    },
    [queryClient, queryKey],
  )

  const markAllBoxQueriesAsStale = useCallback(
    async (shouldRefetchActiveQueries = false) => {
      queryClient.invalidateQueries({
        queryKey: baseQueryKey,
        refetchType: shouldRefetchActiveQueries ? 'active' : 'none',
      })
      queryClient.invalidateQueries({ queryKey: ['boxesCount'], refetchType: 'active' })
    },
    [queryClient, baseQueryKey],
  )

  /**
   * Aborts all outgoing refetches for the provided key.
   *
   * Useful for preventing refetches from overwriting optimistic updates.
   *
   * @param queryKey
   */
  const cancelQueryRefetches = useCallback(
    async (queryKey: QueryKey) => {
      queryClient.cancelQueries({ queryKey })
    },
    [queryClient],
  )

  // Go to previous page if there are no items on the current page

  useEffect(() => {
    if (boxesData?.items.length === 0 && paginationParams.pageIndex > 0) {
      setPaginationParams((prev) => ({
        ...prev,
        pageIndex: prev.pageIndex - 1,
      }))
    }
  }, [boxesData?.items.length, paginationParams.pageIndex])

  // Ephemeral Box States

  const [boxIsLoading, setBoxIsLoading] = useState<Record<string, boolean>>({})
  const [boxStateIsTransitioning, setBoxStateIsTransitioning] = useState<Record<string, boolean>>({}) // display transition animation

  // Manual Refreshing

  // Delete Box Dialog

  const [boxToDelete, setBoxToDelete] = useState<string | null>(null)
  const deleteDialogBox = boxesData?.items.find((item) => item.id === boxToDelete)
  const deleteDialogBoxName = deleteDialogBox ? getBoxDisplayName(deleteDialogBox) : (boxToDelete ?? '')
  const [showDeleteDialog, setShowDeleteDialog] = useState(false)

  const performBoxStateOptimisticUpdate = useCallback(
    (boxId: string, newState: BoxState) => {
      updateBoxInCache(boxId, { state: newState })
    },
    [updateBoxInCache],
  )

  const revertBoxStateOptimisticUpdate = useCallback(
    (boxId: string, previousState?: BoxState) => {
      if (!previousState) {
        return
      }

      updateBoxInCache(boxId, { state: previousState })
    },
    [updateBoxInCache],
  )

  // Subscribe to Box Events

  useEffect(() => {
    const handleBoxCreatedEvent = () => {
      updateOnboardingProgress({ boxCreated: true })

      const isFirstPage = paginationParams.pageIndex === 0
      const isDefaultFilters = Object.keys(filters).length === 0
      const isDefaultSorting =
        sorting.field === DEFAULT_BOX_SORTING.field && sorting.direction === DEFAULT_BOX_SORTING.direction

      const shouldRefetchActiveQueries = isFirstPage && isDefaultFilters && isDefaultSorting

      markAllBoxQueriesAsStale(shouldRefetchActiveQueries)
    }

    const handleBoxStateUpdatedEvent = (data: { box: Box; oldState: BoxState; newState: BoxState }) => {
      // warm pool boxes
      if (data.oldState === data.newState && data.newState === BoxState.STARTED) {
        handleBoxCreatedEvent()
        return
      }

      let updatedState = data.newState

      // error | destroyed should be displayed as destroyed in the UI
      if (data.box.desiredState === BoxDesiredState.DESTROYED && data.newState === BoxState.ERROR) {
        updatedState = BoxState.DESTROYED
      }

      if (updatedState === BoxState.DESTROYED) {
        removeBoxFromCache(data.box.id)
      } else {
        performBoxStateOptimisticUpdate(data.box.id, updatedState)
      }

      markAllBoxQueriesAsStale(updatedState === BoxState.DESTROYED)
    }

    const handleBoxDesiredStateUpdatedEvent = (data: {
      box: Box
      oldDesiredState: BoxDesiredState
      newDesiredState: BoxDesiredState
    }) => {
      // error | destroyed should be displayed as destroyed in the UI

      if (data.newDesiredState !== BoxDesiredState.DESTROYED) {
        return
      }

      if (data.box.state !== BoxState.ERROR) {
        return
      }

      removeBoxFromCache(data.box.id)

      markAllBoxQueriesAsStale(true)
    }

    if (!notificationSocket) {
      return
    }

    notificationSocket.on('box.created', handleBoxCreatedEvent)
    notificationSocket.on('box.state.updated', handleBoxStateUpdatedEvent)
    notificationSocket.on('box.desired-state.updated', handleBoxDesiredStateUpdatedEvent)

    return () => {
      notificationSocket.off('box.created', handleBoxCreatedEvent)
      notificationSocket.off('box.state.updated', handleBoxStateUpdatedEvent)
      notificationSocket.off('box.desired-state.updated', handleBoxDesiredStateUpdatedEvent)
    }
  }, [
    filters,
    markAllBoxQueriesAsStale,
    notificationSocket,
    paginationParams.pageIndex,
    performBoxStateOptimisticUpdate,
    removeBoxFromCache,
    sorting.direction,
    sorting.field,
    updateOnboardingProgress,
  ])

  useEffect(() => {
    if (hasBoxes && !onboardingProgress.boxCreated) {
      updateOnboardingProgress({ boxCreated: true })
    }
  }, [hasBoxes, onboardingProgress.boxCreated, updateOnboardingProgress])

  // Box Action Handlers

  const handleStart = async (id: string) => {
    setBoxIsLoading((prev) => ({ ...prev, [id]: true }))
    setBoxStateIsTransitioning((prev) => ({ ...prev, [id]: true }))

    const boxToStart = boxesData?.items.find((s) => s.id === id)
    const previousState = boxToStart?.state

    await cancelQueryRefetches(queryKey)
    performBoxStateOptimisticUpdate(id, BoxState.STARTING)

    try {
      if (!selectedOrganization?.id) throw new Error('Missing organization')
      await startBoxViaBoxApi(api, selectedOrganization.id, id)
      toast.success(`Starting ${boxToStart ? getBoxDisplayName(boxToStart) : id}…`)
      await markAllBoxQueriesAsStale()
    } catch (error) {
      handleApiError(error, 'Failed to start box', {
        action:
          error instanceof OrganizationSuspendedError &&
          config.billingApiUrl &&
          authenticatedUserOrganizationMember?.role === OrganizationUserRoleEnum.OWNER ? (
            <Button variant="secondary" onClick={() => navigate(RoutePath.BILLING)}>
              Go to billing
            </Button>
          ) : undefined,
      })
      revertBoxStateOptimisticUpdate(id, previousState)
    } finally {
      setBoxIsLoading((prev) => ({ ...prev, [id]: false }))
      setTimeout(() => {
        setBoxStateIsTransitioning((prev) => ({ ...prev, [id]: false }))
      }, 2000)
    }
  }

  const handleRecover = async (id: string) => {
    setBoxIsLoading((prev) => ({ ...prev, [id]: true }))
    setBoxStateIsTransitioning((prev) => ({ ...prev, [id]: true }))

    const boxToRecover = boxesData?.items.find((s) => s.id === id)
    const previousState = boxToRecover?.state

    await cancelQueryRefetches(queryKey)
    performBoxStateOptimisticUpdate(id, BoxState.STARTING)

    try {
      await boxApi.recoverBox(id, selectedOrganization?.id)
      toast.success('Box recovered. Restarting...')
      await markAllBoxQueriesAsStale()
    } catch (error) {
      handleApiError(error, 'Failed to recover box')
      revertBoxStateOptimisticUpdate(id, previousState)
    } finally {
      setBoxIsLoading((prev) => ({ ...prev, [id]: false }))
      setTimeout(() => {
        setBoxStateIsTransitioning((prev) => ({ ...prev, [id]: false }))
      }, 2000)
    }
  }

  const handleStop = async (id: string) => {
    setBoxIsLoading((prev) => ({ ...prev, [id]: true }))
    setBoxStateIsTransitioning((prev) => ({ ...prev, [id]: true }))

    const boxToStop = boxesData?.items.find((s) => s.id === id)
    const previousState = boxToStop?.state

    await cancelQueryRefetches(queryKey)
    performBoxStateOptimisticUpdate(id, BoxState.STOPPING)

    try {
      if (!selectedOrganization?.id) throw new Error('Missing organization')
      await stopBoxViaBoxApi(api, selectedOrganization.id, id)
      toast.success(
        `Stopping ${boxToStop ? getBoxDisplayName(boxToStop) : id}…`,
        boxToStop?.autoDelete !== undefined && boxToStop.autoDelete > 0
          ? {
              description: `This box will be deleted automatically in ${formatLifecycleSeconds(boxToStop.autoDelete)} unless it is started again.`,
            }
          : undefined,
      )
      await markAllBoxQueriesAsStale()
    } catch (error) {
      handleApiError(error, 'Failed to stop box')
      revertBoxStateOptimisticUpdate(id, previousState)
    } finally {
      setBoxIsLoading((prev) => ({ ...prev, [id]: false }))
      setTimeout(() => {
        setBoxStateIsTransitioning((prev) => ({ ...prev, [id]: false }))
      }, 2000)
    }
  }

  const handleDelete = async (id: string) => {
    setBoxIsLoading((prev) => ({ ...prev, [id]: true }))
    setBoxStateIsTransitioning((prev) => ({ ...prev, [id]: true }))

    const boxToDelete = boxesData?.items.find((s) => s.id === id)
    const previousState = boxToDelete?.state

    await cancelQueryRefetches(queryKey)
    performBoxStateOptimisticUpdate(id, BoxState.DESTROYING)

    try {
      if (!selectedOrganization?.id) throw new Error('Missing organization')
      await deleteBoxViaBoxApi(api, selectedOrganization.id, id)
      setBoxToDelete(null)
      setShowDeleteDialog(false)
      removeBoxFromCache(id)

      toast.success(`Deleting ${boxToDelete ? getBoxDisplayName(boxToDelete) : id}…`)

      await markAllBoxQueriesAsStale()
    } catch (error) {
      handleApiError(error, 'Failed to delete box')
      revertBoxStateOptimisticUpdate(id, previousState)
    } finally {
      setBoxIsLoading((prev) => ({ ...prev, [id]: false }))
      setTimeout(() => {
        setBoxStateIsTransitioning((prev) => ({ ...prev, [id]: false }))
      }, 2000)
    }
  }

  // todo(rpavlini): we should refactor this and move to react-query mutations
  const executeBulkAction = useCallback(
    async ({
      ids,
      actionName,
      optimisticState,
      apiCall,
      toastMessages,
    }: {
      ids: string[]
      actionName: string
      optimisticState: BoxState
      apiCall: (id: string) => Promise<unknown>
      toastMessages: {
        successTitle: string
        errorTitle: string
        warningTitle: string
        canceledTitle: string
      }
    }) => {
      await cancelQueryRefetches(queryKey)

      const previousStatesById = new Map((boxesData?.items ?? []).map((box) => [box.id, box.state]))

      let isCancelled = false
      let processedCount = 0
      let successCount = 0
      let failureCount = 0
      const successfulIds: string[] = []

      const totalLabel = pluralize(ids.length, 'box', 'boxes')
      const onCancel = () => {
        isCancelled = true
      }

      const bulkToast = createBulkActionToast(`${actionName} 0 of ${totalLabel}.`, {
        action: { label: 'Cancel', onClick: onCancel },
      })

      try {
        for (const id of ids) {
          if (isCancelled) break

          processedCount += 1
          bulkToast.loading(`${actionName} ${processedCount} of ${totalLabel}.`, {
            action: { label: 'Cancel', onClick: onCancel },
          })

          setBoxIsLoading((prev) => ({ ...prev, [id]: true }))
          setBoxStateIsTransitioning((prev) => ({ ...prev, [id]: true }))
          performBoxStateOptimisticUpdate(id, optimisticState)

          try {
            await apiCall(id)
            successCount += 1
            successfulIds.push(id)
          } catch (error) {
            failureCount += 1
            revertBoxStateOptimisticUpdate(id, previousStatesById.get(id))
            console.error(`${actionName} box failed`, id, error)
          } finally {
            setBoxIsLoading((prev) => ({ ...prev, [id]: false }))
            setTimeout(() => {
              setBoxStateIsTransitioning((prev) => ({ ...prev, [id]: false }))
            }, 2000)
          }
        }

        await markAllBoxQueriesAsStale()
        bulkToast.result({ successCount, failureCount }, toastMessages)
      } catch (error) {
        console.error(`${actionName} boxes failed`, error)
        bulkToast.error(`${actionName} boxes failed.`)
      }

      return { successCount, failureCount, successfulIds }
    },
    [
      cancelQueryRefetches,
      queryKey,
      boxesData?.items,
      performBoxStateOptimisticUpdate,
      revertBoxStateOptimisticUpdate,
      removeBoxFromCache,
      markAllBoxQueriesAsStale,
    ],
  )

  const handleBulkStart = (ids: string[]) =>
    executeBulkAction({
      ids,
      actionName: 'Starting',
      optimisticState: BoxState.STARTING,
      apiCall: (id) => {
        if (!selectedOrganization?.id) throw new Error('Missing organization')
        return startBoxViaBoxApi(api, selectedOrganization.id, id)
      },
      toastMessages: {
        successTitle: `${pluralize(ids.length, 'box', 'boxes')} started.`,
        errorTitle: `Failed to start ${pluralize(ids.length, 'box', 'boxes')}.`,
        warningTitle: 'Failed to start some boxes.',
        canceledTitle: 'Start canceled.',
      },
    })

  const handleBulkStop = (ids: string[]) =>
    executeBulkAction({
      ids,
      actionName: 'Stopping',
      optimisticState: BoxState.STOPPING,
      apiCall: (id) => {
        if (!selectedOrganization?.id) throw new Error('Missing organization')
        return stopBoxViaBoxApi(api, selectedOrganization.id, id)
      },
      toastMessages: {
        successTitle: `${pluralize(ids.length, 'box', 'boxes')} stopped.`,
        errorTitle: `Failed to stop ${pluralize(ids.length, 'box', 'boxes')}.`,
        warningTitle: 'Failed to stop some boxes.',
        canceledTitle: 'Stop canceled.',
      },
    })

  const handleBulkDelete = async (ids: string[]) => {
    const result = await executeBulkAction({
      ids,
      actionName: 'Deleting',
      optimisticState: BoxState.DESTROYING,
      apiCall: (id) => {
        if (!selectedOrganization?.id) throw new Error('Missing organization')
        return deleteBoxViaBoxApi(api, selectedOrganization.id, id)
      },
      toastMessages: {
        successTitle: `${pluralize(ids.length, 'box', 'boxes')} deleted.`,
        errorTitle: `Failed to delete ${pluralize(ids.length, 'box', 'boxes')}.`,
        warningTitle: 'Failed to delete some boxes.',
        canceledTitle: 'Delete canceled.',
      },
    })
    result.successfulIds.forEach(removeBoxFromCache)
  }

  // Only the fresh, unfiltered organization total can route an empty workspace to Quickstart.
  const orgId = selectedOrganization?.id

  const totalBoxesQuery = useQuery({
    queryKey: ['boxesCount', orgId, 'all'],
    queryFn: async () => (await boxApi.listBoxesPaginated(orgId, 1, 1)).data.total,
    enabled: !!orgId,
    staleTime: 10_000,
    // Boxes made through the SDK or Quickstart leave no trace in this cache, so recount on every visit.
    refetchOnMount: 'always',
  })
  // An organization with no Boxes, running or stopped, gets Quickstart instead of an empty table.
  // Only a count fetched successfully during this visit decides; a cached zero may predate the first Box.
  const noBoxes =
    totalBoxesQuery.isFetchedAfterMount &&
    totalBoxesQuery.isSuccess &&
    !totalBoxesQuery.isFetching &&
    totalBoxesQuery.data === 0
  useEffect(() => {
    if (noBoxes) navigate(RoutePath.QUICKSTART, { replace: true })
  }, [noBoxes, navigate])

  if (noBoxes) return null

  return (
    <main className="box-workspace flex h-[var(--app-content-height)] min-h-0 flex-col">
      <div className="box-masthead">
        <h1>Boxes</h1>
        {authenticatedUserHasPermission(OrganizationRolePermissionsEnum.WRITE_BOXES) && (
          <CreateBoxDialog
            open={createBoxOpen}
            onOpenChange={setCreateBoxOpen}
            onCreated={() => {
              updateOnboardingProgress({ boxCreated: true })
            }}
          >
            <AsciiButton
              variant="primary"
              className="box-create"
              type="button"
              title="New Box"
              data-console-action="new_box"
            >
              <Plus className="size-3.5" strokeWidth={2.4} />
              New Box
            </AsciiButton>
          </CreateBoxDialog>
        )}
      </div>

      <div className="box-toolbar">
        <ResourceFilter
          label="Search by name or ID"
          placeholder="Search by name or ID"
          value={filters.idOrName ?? ''}
          onChange={(value) => handleFiltersChange({ ...filters, idOrName: value || undefined })}
          count={filters.idOrName ? (boxesDataIsPlaceholderData ? '—' : (boxesData?.total ?? '—')) : null}
        />
        <div
          className="hidden shrink-0 gap-0.5 rounded-[10px] border p-0.5 md:flex"
          role="group"
          aria-label="Box layout"
        >
          {(
            [
              ['cards', LayoutDashboard],
              ['list', List],
            ] as const
          ).map(([layout, Icon]) => (
            <button
              key={layout}
              type="button"
              aria-label={layout === 'cards' ? 'Card view' : 'List view'}
              title={layout === 'cards' ? 'Card view' : 'List view'}
              aria-pressed={layout === view}
              onClick={() => setView(layout)}
              className="flex h-9 w-10 items-center justify-center rounded-[7px] text-muted-foreground hover:text-primary aria-pressed:bg-muted aria-pressed:text-primary"
            >
              <Icon className="size-[18px]" />
            </button>
          ))}
        </div>
      </div>

      <div className="resource-content">
        {boxesData === undefined ? (
          boxesDataError ? (
            <ResourceErrorState
              title="Could not load Boxes"
              retrying={boxesFetching}
              onRetry={() => void refetchBoxes()}
            />
          ) : (
            <ResourceLoadingState title="Loading Boxes…" />
          )
        ) : (
          <>
            {boxesDataError && (
              <ResourceErrorNotice
                title="Could not refresh Boxes. Showing previously loaded data."
                retrying={boxesFetching}
                onRetry={() => void refetchBoxes()}
              />
            )}
            <BoxTable
              view={view}
              onCreateCheckpoint={
                checkpointCapabilities.data?.checkpoints_enabled && selectedOrganization
                  ? (box) => setCheckpointSource({ box, organizationId: selectedOrganization.id })
                  : undefined
              }
              boxIsLoading={boxIsLoading}
              boxStateIsTransitioning={boxStateIsTransitioning}
              handleStart={handleStart}
              handleStop={handleStop}
              handleDelete={(id: string) => {
                setBoxToDelete(id)
                setShowDeleteDialog(true)
              }}
              handleBulkDelete={handleBulkDelete}
              handleBulkStart={handleBulkStart}
              handleBulkStop={handleBulkStop}
              data={boxesData?.items || []}
              loading={boxesDataIsLoading}
              isPageFetching={boxesDataIsPlaceholderData}
              onRowClick={(box: Box) => {
                navigate(generatePath(RoutePath.BOX_DETAILS, { boxId: getBoxRouteId(box) }))
              }}
              pageCount={boxesData?.totalPages || 0}
              totalItems={boxesData?.total || 0}
              onPaginationChange={handlePaginationChange}
              pagination={{
                pageIndex: paginationParams.pageIndex,
                pageSize: paginationParams.pageSize,
              }}
              sorting={sorting}
              onSortingChange={handleSortingChange}
              filters={filters}
              onFiltersChange={handleFiltersChange}
              handleRecover={handleRecover}
            />
          </>
        )}
      </div>

      {checkpointSource && checkpointSource.organizationId === selectedOrganization?.id && (
        <CheckpointCreateDialog
          key={`${checkpointSource.organizationId}:${checkpointSource.box.id}`}
          box={checkpointSource.box}
          onClose={() => setCheckpointSource(null)}
        />
      )}
      {boxToDelete && (
        <AlertDialog
          open={showDeleteDialog}
          onOpenChange={(isOpen) => {
            setShowDeleteDialog(isOpen)
            if (!isOpen) {
              setBoxToDelete(null)
            }
          }}
        >
          <AlertDialogContent>
            <AlertDialogHeader>
              <AlertDialogTitle>{`Delete “${deleteDialogBoxName}”?`}</AlertDialogTitle>
              <AlertDialogDescription>
                The Box and everything on its disk are removed. This cannot be undone.
              </AlertDialogDescription>
            </AlertDialogHeader>
            <AlertDialogFooter>
              <AlertDialogCancel>Cancel</AlertDialogCancel>
              <AlertDialogAction
                variant="destructive"
                onClick={() => handleDelete(boxToDelete)}
                disabled={boxIsLoading[boxToDelete]}
              >
                {boxIsLoading[boxToDelete] ? 'Deleting…' : 'Delete'}
              </AlertDialogAction>
            </AlertDialogFooter>
          </AlertDialogContent>
        </AlertDialog>
      )}
    </main>
  )
}

export default Boxes
