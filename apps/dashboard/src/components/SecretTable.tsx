/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { useState } from 'react'
import { useSearchShortcut } from '@/contexts/BoxSearchShortcut'
import type { SecretMetadata } from '@/api/secret-types'
import { secretVariable } from '@/lib/secret-variable'
import { AsciiButton } from './ascii'
import { CopyButton } from './CopyButton'
import { ResourceIdentity, ResourceFilter, ResourceFilterEmptyState } from './ResourceLayout'
import { secretPresets, validHost } from './secretPresets'
import { SecretIcon } from './SecretTemplates'
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from './ui/dropdown-menu'
import { MoreHorizontal, Trash2, X } from './ui/icon'
import { Sheet, SheetContent, SheetDescription, SheetTitle, SheetTrigger } from './ui/sheet'

function SecretDetails({ secret }: { secret: SecretMetadata }) {
  const preset =
    secret.hosts.length === 1
      ? secretPresets.find((item) => item.hostSuffix !== '' && validHost(item, secret.hosts[0]))
      : undefined
  const icon = <SecretIcon template={preset ?? 'custom'} />
  const variable = secretVariable(secret.name)
  return (
    <Sheet>
      <SheetTrigger className="min-h-8 max-w-full text-left after:absolute after:inset-0 focus-visible:underline">
        <ResourceIdentity icon={icon}>
          <span className="break-all font-mono text-body font-semibold">{secret.name}</span>
        </ResourceIdentity>
      </SheetTrigger>
      <SheetContent
        className="w-full max-w-md overflow-y-auto [overflow-wrap:anywhere]"
        onOpenAutoFocus={(event) => {
          event.preventDefault()
          if (event.target instanceof HTMLElement) event.target.focus()
        }}
      >
        <SheetTitle className="flex items-center gap-3 pr-8">
          {icon}
          {secret.name}
        </SheetTitle>
        <SheetDescription className="mt-2">Attach this secret when you create a Box.</SheetDescription>
        <section className="my-6 border-y py-5">
          <h3 className="text-body font-semibold">Environment variable</h3>
          <div className="my-2 flex items-center justify-between gap-2 rounded-control border bg-muted/40 py-1 pl-3 pr-1">
            <code className="select-all text-meta">{variable}</code>
            <CopyButton value={variable} tooltipText="Copy variable name" size="icon" />
          </div>
          <p className="text-body leading-relaxed text-muted-foreground">
            This variable holds a placeholder. Include the configured header in HTTPS requests to an allowed host.
            BoxLite replaces only existing headers.
          </p>
        </section>
        <dl className="grid gap-2 text-body [&_dd]:mb-3 [&_dd]:font-mono [&_dd]:text-meta [&_dt]:font-semibold">
          <dt>Allowed hosts</dt>
          <dd>
            {secret.hosts.map((host, index) => (
              <div key={index}>{host}</div>
            ))}
          </dd>
          <dt>Request headers</dt>
          <dd>
            {Object.entries(secret.headers).map(([name, template]) => (
              <div key={name} className="whitespace-pre-wrap">
                {name}: {template}
              </div>
            ))}
          </dd>
          <dt>Guest placeholder</dt>
          <dd>{secret.placeholder}</dd>
          <dt>ID</dt>
          <dd>{secret.id}</dd>
        </dl>
      </SheetContent>
    </Sheet>
  )
}

export function useSecretSearch(secrets: SecretMetadata[], paginated: boolean) {
  const [search, onSearch] = useState('')
  const { tools, shortcutEnabled } = useSearchShortcut()
  const query = search.trim().toLowerCase()
  const matches = secrets.filter(({ name, hosts }) =>
    [name, ...hosts].some((value) => value.toLowerCase().includes(query)),
  )
  function clear() {
    onSearch('')
    tools.current?.querySelector('input')?.focus()
  }
  return {
    matches,
    clear,
    tools,
    reset: () => onSearch(''),
    filter: secrets.length > 0 && (
      <ResourceFilter
        label="Search secrets"
        placeholder={paginated ? 'Search this page' : 'Search by name or host'}
        value={search}
        onChange={onSearch}
        count={
          search ? (
            <button aria-label="Clear search" onClick={clear} className="app-icon-action size-6">
              <X className="size-4" />
            </button>
          ) : (
            shortcutEnabled && <kbd className="rounded bg-muted px-2 py-1">/</kbd>
          )
        }
      />
    ),
  }
}

interface Props {
  matches: SecretMetadata[]
  clear: () => void
  onNewBox?: (id: string, trigger: HTMLButtonElement) => void
  busy: boolean
  onDelete?: (secret: SecretMetadata) => void
}

export function SecretTable({ matches, clear, onNewBox, busy, onDelete }: Props) {
  const actions = onNewBox || onDelete
  return (
    <div className="resource-content scroll-edge">
      {!matches.length ? (
        <ResourceFilterEmptyState title="No matching secrets on this page" onClear={clear} />
      ) : (
        <div className="min-w-0">
          <table
            aria-label="Secrets"
            className="block w-full table-fixed text-left text-meta md:resource-table md:table"
          >
            <thead className="sr-only border-y md:not-sr-only">
              <tr>
                <th scope="col">Name</th>
                <th scope="col" className="w-[35%]">
                  Allowed hosts
                </th>
                <th scope="col">Request headers</th>
                {actions && (
                  <th scope="col" className="w-40 text-right">
                    Actions
                  </th>
                )}
              </tr>
            </thead>
            <tbody className="block md:table-row-group">
              {matches.map((secret) => (
                <tr
                  key={secret.id}
                  className="relative block cursor-pointer break-all border-b border-border/60 py-3 hover:bg-accent/40 focus-within:bg-accent/40 max-md:[&_td+td]:mt-1 md:table-row"
                >
                  <td className="block max-md:pr-32 md:table-cell">
                    <SecretDetails secret={secret} />
                  </td>
                  <td className="block text-muted-foreground md:table-cell">
                    <span className="mr-2 md:hidden">Allowed hosts</span>
                    <span className="font-mono">{secret.hosts[0]}</span>
                    {secret.hosts.length > 1 && (
                      <span className="ml-2 inline-block rounded bg-muted px-1.5 text-meta">
                        +{secret.hosts.length - 1}
                      </span>
                    )}
                  </td>
                  <td className="block text-muted-foreground md:table-cell">
                    <span className="mr-2 md:hidden">Request headers</span>
                    <span className="font-mono">{Object.keys(secret.headers).join(', ')}</span>
                  </td>
                  {actions && (
                    <td className="absolute right-0 top-2 md:static md:table-cell">
                      <div className="relative flex items-center justify-end gap-1">
                        {onNewBox && (
                          <AsciiButton
                            variant="quiet"
                            size="sm"
                            className="max-md:h-10"
                            aria-label={`New Box with ${secret.name}`}
                            data-console-action="new_box"
                            disabled={busy}
                            onClick={(event) => onNewBox(secret.id, event.currentTarget)}
                          >
                            New Box
                          </AsciiButton>
                        )}
                        {onDelete && (
                          <DropdownMenu>
                            <DropdownMenuTrigger
                              aria-label={`Actions for ${secret.name}`}
                              disabled={busy}
                              className="app-icon-action max-md:size-10"
                            >
                              <MoreHorizontal className="size-5" />
                            </DropdownMenuTrigger>
                            <DropdownMenuContent align="end">
                              <DropdownMenuItem className="text-destructive" onSelect={() => onDelete(secret)}>
                                <Trash2 aria-hidden className="size-4" /> Delete
                              </DropdownMenuItem>
                            </DropdownMenuContent>
                          </DropdownMenu>
                        )}
                      </div>
                    </td>
                  )}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </div>
  )
}
