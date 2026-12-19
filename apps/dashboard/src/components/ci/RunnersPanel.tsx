/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { ArrowUpRight } from '@/components/ui/icon'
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
  const runners = useQuery({
    queryKey: ['ci-runners', organization, name, page],
    queryFn: () => (name ? api.getCiRunners(organization, page, 25, name) : api.getCiRunners(organization, page, 25)),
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
    const refresh = () => {
      void cache.invalidateQueries({ queryKey: ['ci-runners', organization] })
    }
    const events = ['box.created', 'box.state.updated', 'box.desired-state.updated', 'connect', 'disconnect']
    events.forEach((event) => notificationSocket.on(event, refresh))
    return () => {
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
          disabled={runners.isPending}
          count={runners.isPending || runners.isPlaceholderData ? '…' : (runners.data?.total ?? '—')}
        />
        {runners.data?.capacity && <CapacitySummary capacity={runners.data.capacity} />}
      </div>
      <div className="resource-content scroll-edge mt-[14px]" aria-busy={runners.isFetching}>
        {runners.isError && hasInventory && (
          <ResourceErrorNotice
            title="Unable to refresh runners. Showing previously loaded data. Retrying automatically…"
            retrying={runners.isFetching}
            onRetry={() => void runners.refetch()}
          />
        )}
        {!!runners.data?.items.length && (
          <table className="resource-table w-full min-w-[960px] table-fixed text-left font-sans text-body [&_td]:px-3 [&_th]:px-3">
            <colgroup>
              <col />
              <col className="w-[13%]" />
              <col className="w-[28%] xl:w-1/4" />
              <col span={3} className="w-[7%]" />
              <col className="w-28 xl:w-[9%]" />
              <col className="w-[88px] xl:w-[8%]" />
            </colgroup>
            <thead className="border-b border-border">
              <tr>
                {['Name', 'Box ID', 'GitHub Run', 'CPU', 'Memory', 'Disk', 'Status', 'Created'].map((title) => (
                  <th key={title}>{title}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {runners.data?.items.map((box) => (
                <tr
                  key={box.id}
                  className="border-b border-border/60 transition-colors hover:bg-accent/40 focus-within:bg-accent/40"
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
                  <td className="font-mono text-muted-foreground">
                    <span className="block truncate" title={box.id}>
                      {box.id}
                    </span>
                  </td>
                  <td className="font-mono text-muted-foreground">
                    {box.githubRun ? (
                      <a
                        className="group inline-flex max-w-full items-center gap-1.5 rounded-sm align-middle hover:underline focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2"
                        href={`https://github.com/${box.githubRun.repository}/actions/runs/${box.githubRun.id}`}
                        target="_blank"
                        rel="noopener noreferrer"
                        aria-label={`${box.githubRun.repository}:${box.githubRun.id}`}
                        title={`${box.githubRun.repository}:${box.githubRun.id}`}
                      >
                        <span className="flex min-w-0 items-baseline">
                          <span className="truncate">{box.githubRun.repository}</span>
                          <span className="shrink-0 text-foreground">:{box.githubRun.id}</span>
                        </span>
                        <ArrowUpRight
                          aria-hidden="true"
                          className="size-3.5 shrink-0 text-muted-foreground group-hover:text-foreground"
                        />
                      </a>
                    ) : (
                      '—'
                    )}
                  </td>
                  <td className="whitespace-nowrap font-mono text-muted-foreground">{box.cpu ?? '—'} vCPU</td>
                  <td className="whitespace-nowrap font-mono text-muted-foreground">{box.memory ?? '—'} GiB</td>
                  <td className="whitespace-nowrap font-mono text-muted-foreground">{box.disk ?? '—'} GiB</td>
                  <td>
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
                  <td className="font-mono text-muted-foreground">{box.createdAt ? timeAgo(box.createdAt) : '—'}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
        {!hasInventory &&
          (runners.isError ? (
            <ResourceErrorState
              title="Runners could not be loaded"
              retrying={runners.isFetching}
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
