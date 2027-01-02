/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { BoxResourceIcon } from '@/components/ResourceStateIcon'
import { useEffect, useState } from 'react'
import { keepPreviousData, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link, generatePath } from 'react-router-dom'
import {
  ResourceFilterEmptyState,
  ResourceLoadingState,
  ResourceErrorState,
  ResourceErrorNotice,
  ResourceFilter,
  ResourceIdentity,
} from '@/components/ResourceLayout'
import { ResourcePagination } from '@/components/ResourcePagination'
import { BoxStatusIndicator } from '@/components/boxes/box-presentation'
import { Tooltip, TooltipContent, TooltipTrigger } from '@/components/ui/tooltip'
import { RoutePath } from '@/enums/RoutePath'
import { useApi } from '@/hooks/useApi'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { useNotificationSocket } from '@/hooks/useNotificationSocket'
import { useRetryAfter } from '@/hooks/useRetryAfter'
import { timeAgo } from '@/lib/format'
import { isTransitioning } from '@/lib/utils/box'
import { CiRunnerEmptyState } from './CiRunnerEmptyState'
import { CapacitySummary } from './CapacitySummary'

export function RunnersPanel() {
  const api = useApi()
  const cache = useQueryClient()
  const { notificationSocket } = useNotificationSocket()
  const { selectedOrganization } = useSelectedOrganization()
  const organization = selectedOrganization!.id
  const [page, setPage] = useState(1)
  const [filter, setFilter] = useState('')
  const name = filter.trim()
  const { waiting, run } = useRetryAfter('ci-runners', organization)
  const runners = useQuery({
    queryKey: ['ci-runners', organization, name, page],
    queryFn: ({ signal }) => run(() => api.getCiRunners(organization, page, 25, name || undefined, signal)),
    enabled: !waiting,
    placeholderData: keepPreviousData,
    retry: false,
    staleTime: 10000,
    refetchInterval: (query) => {
      if (query.state.error || !notificationSocket?.connected) return 5000
      return query.state.data?.items.some(isTransitioning) ? 3000 : 10000
    },
  })
  useEffect(() => {
    if (!notificationSocket) return
    const queryKey = ['ci-runners', organization]
    let timer: ReturnType<typeof setTimeout> | undefined
    let reading = false
    let again = false
    let disposed = false
    const refresh = () => {
      if (reading) again = true
      else timer ??= setTimeout(read, 500)
    }
    const read = async () => {
      timer = undefined
      reading = true
      // A poll that started before the event can miss the change. Join it and queue one more read.
      again = cache.isFetching({ queryKey }) > 0
      await cache.invalidateQueries({ queryKey }, { cancelRefetch: false })
      reading = false
      if (again && !disposed) refresh()
    }
    const events = ['box.created', 'box.state.updated', 'box.desired-state.updated', 'connect', 'disconnect']
    events.forEach((event) => notificationSocket.on(event, refresh))
    return () => {
      disposed = true
      clearTimeout(timer)
      // Canceling a poll can restore a cached result that predates the event.
      if (timer !== undefined || reading) void cache.invalidateQueries({ queryKey, refetchType: 'none' })
      events.forEach((event) => notificationSocket.off(event, refresh))
    }
  }, [notificationSocket, cache, organization])
  useEffect(() => {
    if (runners.data && !runners.isPlaceholderData && page > Math.max(1, runners.data.totalPages))
      setPage(Math.max(1, runners.data.totalPages))
  }, [runners.data, runners.isPlaceholderData, page])
  const hasInventory = runners.data !== undefined
  const empty = hasInventory && !runners.isPlaceholderData && !runners.data.items.length
  const clearFilter = () => {
    setFilter('')
    setPage(1)
  }
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="resource-toolbar">
        <ResourceFilter
          label="Filter runners"
          value={filter}
          onChange={(value) => {
            setFilter(value)
            setPage(1)
          }}
          maxLength={128}
          disabled={runners.isPending && !waiting}
          count={runners.isPending || runners.isPlaceholderData ? '…' : (runners.data?.total ?? '—')}
        />
        {runners.data?.capacity && <CapacitySummary capacity={runners.data.capacity} />}
      </div>
      <div className="resource-content scroll-edge mt-[14px]" aria-busy={runners.isFetching}>
        {(runners.isError || waiting) && hasInventory && (
          <ResourceErrorNotice
            title="Unable to refresh runners. Showing previously loaded data. Retrying automatically…"
            retrying={runners.isFetching}
            waiting={waiting}
            onRetry={() => void runners.refetch()}
          />
        )}
        {!!runners.data?.items.length && (
          <table className="record-table resource-table w-full table-fixed text-left font-sans text-body">
            <colgroup>
              <col className="w-[23%]" />
              <col className="w-[14%]" />
              <col />
              <col className="w-[80px]" />
              <col className="w-[80px]" />
              <col className="w-[80px]" />
              <col className="w-[110px]" />
              <col className="w-[96px]" />
            </colgroup>
            <thead className="border-b border-border">
              <tr>
                {['Name', 'Box ID', 'Image', 'CPU', 'Memory', 'Disk', 'Status', 'Created'].map((title) => (
                  <th key={title} scope="col">
                    {title}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {runners.data?.items.map((box) => (
                <tr
                  key={box.id}
                  className="record-row border-b border-border/60 transition-colors hover:bg-accent/40 focus-within:bg-accent/40"
                >
                  <td>
                    <ResourceIdentity icon={<BoxResourceIcon box={box} />}>
                      <Link
                        className="resource-link"
                        title={box.name}
                        to={generatePath(RoutePath.BOX_DETAILS, { boxId: box.id })}
                      >
                        {box.name}
                      </Link>
                    </ResourceIdentity>
                  </td>
                  <td data-field="Box ID" className="font-mono text-muted-foreground">
                    <span className="block truncate" title={box.id}>
                      {box.id}
                    </span>
                  </td>
                  <td data-field="Image" className="font-mono text-muted-foreground">
                    <span className="block truncate" title={box.image}>
                      {box.image || '—'}
                    </span>
                  </td>
                  <td data-field="CPU" className="font-mono text-muted-foreground md:whitespace-nowrap">
                    {box.cpu ?? '—'} vCPU
                  </td>
                  <td data-field="Memory" className="font-mono text-muted-foreground md:whitespace-nowrap">
                    {box.memory ?? '—'} GiB
                  </td>
                  <td data-field="Disk" className="font-mono text-muted-foreground md:whitespace-nowrap">
                    {box.disk ?? '—'} GiB
                  </td>
                  <td data-field="Status">
                    {box.errorReason ? (
                      <Tooltip>
                        <TooltipTrigger asChild>
                          <span
                            tabIndex={0}
                            className="inline-flex focus-visible:outline focus-visible:outline-2 focus-visible:outline-foreground"
                          >
                            <BoxStatusIndicator box={box} />
                          </span>
                        </TooltipTrigger>
                        <TooltipContent className="max-w-sm break-words">{box.errorReason}</TooltipContent>
                      </Tooltip>
                    ) : (
                      <BoxStatusIndicator box={box} />
                    )}
                  </td>
                  <td data-field="Created" className="font-mono text-muted-foreground">
                    {box.createdAt ? timeAgo(box.createdAt) : '—'}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
        {!hasInventory &&
          (runners.isError || waiting ? (
            <ResourceErrorState
              title="Runners could not be loaded"
              retrying={runners.isFetching}
              waiting={waiting}
              onRetry={() => void runners.refetch()}
            />
          ) : (
            <ResourceLoadingState title="Loading runners…" />
          ))}
        {empty &&
          (name ? (
            <ResourceFilterEmptyState title={`No runners match “${name}”.`} onClear={clearFilter} />
          ) : (
            <CiRunnerEmptyState />
          ))}
      </div>
      {(!!runners.data?.total || page > 1) && (
        <ResourcePagination
          pageIndex={page - 1}
          pageSize={25}
          pageCount={runners.isPlaceholderData ? 0 : (runners.data?.totalPages ?? 0)}
          totalItems={runners.isPlaceholderData ? 0 : (runners.data?.total ?? 0)}
          isPagingLocked={runners.isFetching}
          isPageFetching={runners.isFetching && runners.isPlaceholderData}
          showPageSizeSelector={false}
          itemRangeLabel={
            runners.isPlaceholderData ? 'Loading runners…' : runners.data ? `${runners.data.total} runners` : 'Runners'
          }
          onPaginationChange={({ pageIndex }) => setPage(pageIndex + 1)}
        />
      )}
    </div>
  )
}
