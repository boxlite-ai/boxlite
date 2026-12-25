/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { lazy, Suspense, useRef, useLayoutEffect } from 'react'
import { generatePath } from 'react-router-dom'
import { type Box, BoxState, NetworkMode, OrganizationRolePermissionsEnum as Permission } from '@boxlite-ai/api-client'
import {
  AlertCircle,
  ArrowUpRight,
  ChevronUp,
  ChevronDown,
  Check,
  Copy,
  Maximize2,
  Minimize2,
  Play,
  RotateCcw,
  Square,
  SquareTerminal,
  X,
} from '@/components/ui/icon'
import { BoxStatusIndicator } from '@/components/boxes/box-presentation'
import { duration } from '@/components/boxes/BoxLifecycle'
import { useCopyToClipboard } from '@/hooks/useCopyToClipboard'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { useRegions } from '@/hooks/useRegions'
import { useAuditLogsQuery } from '@/hooks/queries/useAuditLogsQuery'
import { RoutePath } from '@/enums/RoutePath'
import { getBoxDisplayName, getBoxPublicIdLabel, getBoxRouteId } from '@/lib/box-identity'
import { getRelativeTimeString } from '@/lib/utils'
import { isRecoverable, isStartable, isStoppable } from '@/lib/utils/box'
import type { BoxTableProps } from './types'
import { BoxUsage } from './BoxUsage'
import { useRefreshFocus } from './useRefreshFocus'

const Terminal = lazy(() =>
  import('@/components/boxes/BoxTerminal').then((module) => ({ default: module.BoxTerminal })),
)
const Metrics = lazy(() =>
  import('@/components/boxes/BoxMetricsTab').then((module) => ({ default: module.BoxMetricsTab })),
)
type Tab = 'Overview' | 'Metrics' | 'Audit' | 'Terminal'

interface InspectorProps extends Pick<BoxTableProps, 'handleStart' | 'handleStop' | 'handleRecover'> {
  box: Box
  index: number
  total: number
  tab: Tab
  setTab: (tab: Tab) => void
  isPageLocked: boolean
  busy: boolean
  expanded: boolean
  onMove: (delta: number) => void
  onExpand: () => void
  onClose: () => void
}

function policy(seconds: number | undefined, suffix: string) {
  if (seconds == null || !Number.isSafeInteger(seconds) || seconds < 0) return 'Not available'
  return seconds === 0 ? 'Disabled' : `After ${duration(seconds)} ${suffix}`
}

function outboundPolicy(box: Box) {
  const policy = box.network?.outbound
  if (policy?.mode === NetworkMode.DISABLED) return 'Outbound disabled'
  if (policy?.mode !== NetworkMode.ENABLED) return 'Not available'
  return policy.allow_net.length ? 'Restricted outbound' : 'Unrestricted outbound'
}

function Overview({ box, onOpenMetrics }: { box: Box; onOpenMetrics: () => void }) {
  const { getRegionName } = useRegions()
  return (
    <>
      <BoxUsage box={box} onOpenMetrics={onOpenMetrics} />
      <section>
        <h3>Configuration</h3>
        <dl>
          <dt>Image</dt>
          <dd>{box.image ?? '—'}</dd>
          <dt>Region</dt>
          <dd>{getRegionName(box.target) ?? box.target ?? '—'}</dd>
          <dt>Disk</dt>
          <dd>{box.disk ?? '—'} GiB</dd>
          <dt>Network</dt>
          <dd>{outboundPolicy(box)}</dd>
        </dl>
      </section>
      <section>
        <h3>Lifecycle</h3>
        <dl>
          <dt>Created</dt>
          <dd title={box.createdAt}>{getRelativeTimeString(box.createdAt, '—').relativeTimeString}</dd>
          <dt>Auto-stop</dt>
          <dd>{policy(box.autoStop, 'idle')}</dd>
          <dt>Auto-delete</dt>
          <dd>{policy(box.autoDelete, 'idle if stopped')}</dd>
        </dl>
      </section>
    </>
  )
}

function RecentAudit({ box }: { box: Box }) {
  const { data, isLoading, error, refetch } = useAuditLogsQuery({
    page: 1,
    pageSize: 10,
    target: { type: 'box', id: box.id },
  })
  if (isLoading) return <p role="status">Loading audit events…</p>
  if (error)
    return (
      <p role="alert">
        Could not load audit events.{' '}
        <button className="underline" onClick={() => void refetch()}>
          Retry
        </button>
      </p>
    )
  return (
    <>
      {data?.items.length ? (
        <ol className="grid gap-4">
          {data.items.map((event) => (
            <li key={event.id} className="text-meta">
              <strong>{event.action}</strong>
              <div className="mt-1 text-muted-foreground">
                {event.actorEmail} · {getRelativeTimeString(event.createdAt).relativeTimeString}
              </div>
              {event.errorMessage && <p className="text-destructive">{event.errorMessage}</p>}
            </li>
          ))}
        </ol>
      ) : (
        <p>No audit events for this Box.</p>
      )}
      <a
        className="mt-4 inline-block text-primary hover:underline"
        href={generatePath(RoutePath.BOX_AUDIT, { boxId: encodeURIComponent(getBoxRouteId(box)) })}
      >
        View full audit log
      </a>
    </>
  )
}

export function BoxInspector({
  box,
  index,
  total,
  expanded,
  onMove,
  onExpand,
  onClose,
  isPageLocked,
  busy: operationBusy,
  tab,
  setTab,
  handleStart,
  handleStop,
  handleRecover,
}: InspectorProps) {
  const { authenticatedUserHasPermission: can } = useSelectedOrganization()
  const write = can(Permission.WRITE_BOXES)
  const audit = can(Permission.READ_AUDIT_LOGS)
  const name = getBoxDisplayName(box)
  const id = getBoxPublicIdLabel(box)
  const [copied, copy] = useCopyToClipboard({ timeout: 1300 })
  const expandLabel = expanded ? 'Restore panel' : 'Expand details'
  const refreshFocus = useRefreshFocus(isPageLocked, box.id)
  const busy = isPageLocked || operationBusy
  const scroll = useRef<HTMLElement>(null)
  useLayoutEffect(() => {
    if (scroll.current) scroll.current.scrollTop = 0
  }, [box.id])
  const terminal = tab === 'Terminal' && isStoppable(box)
  const tabs: Tab[] = ['Overview']
  if (terminal) tabs.push('Terminal')
  tabs.push('Metrics')
  if (audit) tabs.push('Audit')
  const current = tabs.includes(tab) ? tab : 'Overview'
  return (
    <aside ref={scroll} className="box-inspector" aria-label="Box details">
      <div className="box-panel-bar">
        <button
          type="button"
          aria-label="Previous Box"
          title="Previous Box"
          {...refreshFocus}
          disabled={isPageLocked || index === 0}
          onClick={() => onMove(-1)}
        >
          <ChevronUp />
        </button>
        <button
          type="button"
          aria-label="Next Box"
          title="Next Box"
          {...refreshFocus}
          disabled={isPageLocked || index + 1 === total}
          onClick={() => onMove(1)}
        >
          <ChevronDown />
        </button>
        <span className="ml-1 mr-auto tabular-nums" aria-live="polite">
          {index + 1} of {total}
        </span>
        <button type="button" className="box-expand" aria-label={expandLabel} title={expandLabel} onClick={onExpand}>
          {expanded ? <Minimize2 /> : <Maximize2 />}
        </button>
        <button type="button" aria-label="Close details" title="Close details" onClick={onClose}>
          <X />
        </button>
      </div>
      <div className="box-panel-body">
        <div className="flex flex-wrap items-center gap-x-3.5 gap-y-2">
          <h2 tabIndex={-1}>
            <a
              title="Open full Box details"
              className="inline-flex items-center gap-1 hover:underline"
              href={generatePath(RoutePath.BOX_DETAILS, { boxId: encodeURIComponent(getBoxRouteId(box)) })}
            >
              <span>{name}</span>
              <ArrowUpRight className="size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
            </a>
          </h2>
          <BoxStatusIndicator box={box} />
        </div>
        <div className="box-id">
          <span>{id}</span>
          {box.id && (
            <button
              type="button"
              title="Copy Box ID"
              aria-label={copied === id ? 'Copied Box ID' : 'Copy Box ID'}
              onClick={() => void copy(id)}
            >
              {copied === id ? <Check /> : <Copy />}
            </button>
          )}
        </div>
        {box.state === BoxState.ERROR && box.errorReason && (
          <div className="box-fault">
            <AlertCircle className="mt-0.5 size-4 shrink-0" />
            <span>{box.errorReason}</span>
          </div>
        )}
        <div className="box-panel-actions" {...refreshFocus}>
          {isStoppable(box) && (
            <button type="button" disabled={busy} onClick={() => setTab('Terminal')}>
              <SquareTerminal />
              Terminal
            </button>
          )}
          {write && isStoppable(box) && (
            <button type="button" disabled={busy} onClick={() => handleStop(box.id)}>
              <Square />
              Stop
            </button>
          )}
          {write && isStartable(box) && (
            <button type="button" disabled={busy} onClick={() => handleStart(box.id)}>
              <Play />
              Start
            </button>
          )}
          {write && isRecoverable(box) && (
            <button type="button" disabled={busy} onClick={() => handleRecover(box.id)}>
              <RotateCcw />
              Recover
            </button>
          )}
        </div>
        <div className="box-detail-tabs" role="group" aria-label="Detail view">
          {tabs.map((value) => (
            <button key={value} type="button" aria-pressed={value === current} onClick={() => setTab(value)}>
              {value}
            </button>
          ))}
        </div>
        {current === 'Overview' ? (
          <Overview box={box} onOpenMetrics={() => setTab('Metrics')} />
        ) : current === 'Metrics' ? (
          <>
            <Suspense fallback={<p role="status">Loading metrics…</p>}>
              <Metrics boxId={box.id} compact={!expanded} />
            </Suspense>
            <a
              className="mt-4 inline-block text-primary hover:underline"
              href={generatePath(RoutePath.BOX_METRICS, { boxId: encodeURIComponent(getBoxRouteId(box)) })}
            >
              View full metrics
            </a>
          </>
        ) : current === 'Audit' ? (
          <RecentAudit box={box} />
        ) : (
          <Suspense fallback={<p role="status">Connecting to terminal…</p>}>
            <Terminal key={box.id} boxId={box.id} boxName={name} className="box-inline-terminal" />
          </Suspense>
        )}
      </div>
    </aside>
  )
}
