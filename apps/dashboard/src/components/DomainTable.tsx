/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import type { ReactNode } from 'react'
import { generatePath, Link } from 'react-router-dom'
import type { HeldDomain } from '@/api/domain-types'
import { RoutePath } from '@/enums/RoutePath'
import { cn } from '@/lib/utils'
import { AsciiButton } from '@/components/ascii'
import { Copy, Trash2 } from '@/components/ui/icon'
import { copyToClipboard } from '@/lib/copy-text'
import { toast } from 'sonner'

type DomainActionsProps = { hostname: string; replaced?: boolean; onDelete?: () => void }

function DomainActions({ hostname, replaced, onDelete }: DomainActionsProps) {
  return (
    <td className="whitespace-nowrap px-2 py-3 text-right max-sm:col-start-4 max-sm:row-span-2 max-sm:row-start-1">
      <AsciiButton
        variant="quiet"
        size="icon"
        aria-label={`Copy ${hostname}`}
        title="Copy domain"
        onClick={async () => {
          if (await copyToClipboard(hostname)) toast.success('Domain copied')
          else toast.error('Could not copy domain. Select the hostname and copy it manually.')
        }}
      >
        <Copy className="size-3.5" />
      </AsciiButton>
      {onDelete && (
        <AsciiButton
          variant="quiet-danger"
          size="icon"
          aria-label={replaced ? `Delete replaced configuration for ${hostname}` : `Delete ${hostname}`}
          title={replaced ? 'Delete replaced configuration' : 'Delete domain'}
          onClick={onDelete}
        >
          <Trash2 className="size-3.5" />
        </AsciiButton>
      )}
    </td>
  )
}

export function DomainTable({ children, hidden }: { children: ReactNode; hidden?: boolean }) {
  return (
    <table
      className={cn(
        'resource-table w-full table-fixed text-left font-sans text-body sm:min-w-[640px]',
        hidden && 'hidden',
      )}
    >
      <colgroup className="max-sm:hidden">
        <col className="w-[32%]" />
        <col className="w-[16%]" />
        <col className="w-[26%]" />
        <col className="w-[10%]" />
        <col className="w-[16%]" />
      </colgroup>
      <thead className="border-b border-border text-meta text-muted-foreground">
        <tr className="max-sm:flex max-sm:justify-between max-sm:bg-muted">
          {['Domain', 'Target type', 'Associated with', 'Port', 'Actions'].map((column) => (
            <th
              key={column}
              scope="col"
              className={cn(
                'h-11 px-4 py-3 font-medium',
                column === 'Actions' ? 'text-right' : column !== 'Domain' && 'max-sm:sr-only',
              )}
            >
              {column}
            </th>
          ))}
        </tr>
      </thead>
      <tbody>{children}</tbody>
    </table>
  )
}

export function DomainRow({
  hostname,
  target,
  replaced,
  showAppEnvironment,
  onDelete,
  children,
}: DomainActionsProps & {
  target: HeldDomain['target']
  showAppEnvironment?: boolean
  children: ReactNode
}) {
  return (
    <tr className="border-b border-border/60 transition-colors hover:bg-accent/40 focus-within:bg-accent/40 max-sm:grid max-sm:min-h-16 max-sm:grid-cols-[auto_minmax(0,1fr)_auto_auto] max-sm:items-center max-sm:gap-x-2 max-sm:gap-y-1 max-sm:px-4 max-sm:py-3 max-sm:[&>td]:p-0">
      <td className="px-4 py-3 font-semibold text-foreground max-sm:col-span-3 max-sm:min-w-0">{children}</td>
      <td className="px-4 py-3 text-muted-foreground">
        {replaced ? 'Replaced' : target ? (target.type === 'box' ? 'Box' : 'App') : 'Unbound'}
      </td>
      <td className={cn('truncate px-4 py-3 font-mono text-muted-foreground', !target && 'max-sm:hidden')}>
        {target?.type === 'box' ? (
          <Link
            to={generatePath(RoutePath.BOX_DETAILS, {
              boxId: encodeURIComponent(target.box),
            })}
            className="text-foreground underline underline-offset-4 hover:text-brand focus-visible:outline focus-visible:outline-2 focus-visible:outline-brand"
          >
            {target.box}
          </Link>
        ) : target?.type === 'app' ? (
          `${target.app}${showAppEnvironment && target.environment ? ` · ${target.environment}` : ''}`
        ) : (
          '—'
        )}
      </td>
      <td
        className={cn(
          'px-4 py-3 font-mono tabular-nums text-muted-foreground',
          target?.type !== 'box' && 'max-sm:hidden',
        )}
      >
        {target?.type === 'box' ? target.port : '—'}
      </td>
      <DomainActions hostname={hostname} replaced={replaced} onDelete={onDelete} />
    </tr>
  )
}
