/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { lazy, startTransition, Suspense, type MouseEvent, useRef, useLayoutEffect } from 'react'
import { generatePath, useLinkClickHandler } from 'react-router-dom'
import { type Box, BoxState, OrganizationRolePermissionsEnum as Permission } from '@boxlite-ai/api-client'
import {
  AlertCircle,
  ArrowUpRight,
  ChevronUp,
  ChevronDown,
  Check,
  Copy,
  Play,
  RotateCcw,
  Square,
  SquareTerminal,
  X,
} from '@/components/ui/icon'
import { BoxStatusIndicator } from '@/components/boxes/box-presentation'
import { MacCodex } from '@/components/agents/MacCodex'
import { BoxResourceIcon } from '@/components/ResourceStateIcon'
import { useCopyToClipboard } from '@/hooks/useCopyToClipboard'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { RoutePath } from '@/enums/RoutePath'
import { getBoxDisplayName, getBoxPublicIdLabel, getBoxRouteId } from '@/lib/box-identity'
import { isRecoverable, isStartable, isStoppable, outboundPolicyState } from '@/lib/utils/box'
import type { BoxTableProps } from './types'
import { useRefreshFocus } from './useRefreshFocus'

const Terminal = lazy(() =>
  import('@/components/boxes/BoxTerminal').then((module) => ({ default: module.BoxTerminal })),
)

interface InspectorProps extends Pick<BoxTableProps, 'handleStart' | 'handleStop' | 'handleRecover'> {
  box: Box
  index: number
  total: number
  terminalOpen: boolean
  onToggleTerminal: () => void
  isPageLocked: boolean
  busy: boolean
  onMove: (delta: number) => void
  onClose: () => void
}

const outboundLabels = {
  disabled: 'Outbound disabled',
  unknown: 'Not available',
  restricted: 'Restricted outbound',
  empty: 'Enabled · No user rules',
}

export function BoxInspector({
  box,
  index,
  total,
  onMove,
  onClose,
  isPageLocked,
  busy: operationBusy,
  terminalOpen,
  onToggleTerminal,
  handleStart,
  handleStop,
  handleRecover,
}: InspectorProps) {
  const { authenticatedUserHasPermission: can } = useSelectedOrganization()
  const write = can(Permission.WRITE_BOXES)
  const name = getBoxDisplayName(box)
  const detailPath = generatePath(RoutePath.BOX_DETAILS, { boxId: encodeURIComponent(getBoxRouteId(box)) })
  const open = useLinkClickHandler(detailPath, { state: { fromInspector: true } })
  const detailsLink = {
    href: detailPath,
    onClick(event: MouseEvent<HTMLAnchorElement>) {
      if (!event.defaultPrevented) startTransition(() => open(event))
    },
  }
  const id = getBoxPublicIdLabel(box)
  const [copied, copy] = useCopyToClipboard({ timeout: 1300 })
  const refreshFocus = useRefreshFocus(isPageLocked, box.id)
  const busy = isPageLocked || operationBusy
  const scroll = useRef<HTMLElement>(null)
  useLayoutEffect(() => {
    if (scroll.current) scroll.current.scrollTop = 0
  }, [box.id])
  return (
    <aside ref={scroll} className={terminalOpen ? 'box-inspector' : 'box-selection'} aria-label="Box details">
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
        <span className="ml-1 mr-auto whitespace-nowrap tabular-nums min-[775px]:min-w-14" aria-live="polite">
          {index + 1} of {total}
        </span>
        <a
          {...detailsLink}
          className="mr-1 inline-flex min-h-8 items-center gap-1 whitespace-nowrap rounded-inset px-2 text-meta font-semibold text-primary hover:bg-muted"
        >
          <span>Open full page</span>
          <ArrowUpRight aria-hidden="true" />
        </a>
        <button type="button" aria-label="Close details" title="Close details" onClick={onClose}>
          <X />
        </button>
      </div>
      <div className="box-panel-body">
        <div className="box-panel-summary flex flex-wrap items-center gap-x-3.5 gap-y-2">
          <h2 tabIndex={-1} className="flex min-w-0 items-center gap-2 font-mono text-section font-semibold">
            <BoxResourceIcon box={box} className="size-6 shrink-0" />
            <a {...detailsLink} title="Open full Box details" className="min-w-0 hover:underline">
              {name}
            </a>
          </h2>
          <BoxStatusIndicator box={box} />
          <span className="text-meta text-muted-foreground">
            {outboundLabels[outboundPolicyState(box.network?.outbound)]}
          </span>
        </div>
        <div className="box-id">
          <span>{name === id ? 'Box ID' : id}</span>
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
          <div className="box-fault col-span-full">
            <AlertCircle className="mt-0.5 size-4 shrink-0" />
            <span>{box.errorReason}</span>
          </div>
        )}
        <div className="box-panel-actions col-start-2 row-start-1 row-end-3" {...refreshFocus}>
          {isStoppable(box) && (
            <button
              type="button"
              aria-expanded={terminalOpen}
              disabled={busy && !terminalOpen}
              onClick={onToggleTerminal}
            >
              <SquareTerminal />
              {terminalOpen ? 'Close terminal' : 'Terminal'}
            </button>
          )}
          {write && isStoppable(box) && !operationBusy && <MacCodex target={{ boxId: box.id, locked: isPageLocked }} />}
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
        {terminalOpen && (
          <Suspense fallback={<p role="status">Connecting to terminal…</p>}>
            <Terminal key={box.id} boxId={box.id} boxName={name} className="box-inline-terminal" />
          </Suspense>
        )}
      </div>
    </aside>
  )
}
