/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import type { SecretMetadata } from '@/api/secret-types'
import { useSearchShortcut } from '@/contexts/BoxSearchShortcut'
import { ResourceFilter, ResourceFilterEmptyState } from './ResourceLayout'
import { secretPresets } from './secretPresets'
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from './ui/dropdown-menu'
import { LockKeyhole, MoreHorizontal, X } from './ui/icon'
import { Sheet, SheetContent, SheetDescription, SheetTitle, SheetTrigger } from './ui/sheet'

function SecretDetails({ secret }: { secret: SecretMetadata }) {
  const preset = secret.hosts.length === 1 && secretPresets.find((item) => item.host === secret.hosts[0])
  return (
    <Sheet>
      <SheetTrigger className="flex items-center gap-3 text-left font-semibold after:absolute after:inset-0 focus-visible:underline">
        {preset ? (
          <img src={`/providers/${preset.name}.svg`} alt="" className="size-5 shrink-0 dark:invert" />
        ) : (
          <LockKeyhole aria-hidden className="size-5 shrink-0 text-muted-foreground" />
        )}
        {secret.name}
      </SheetTrigger>
      <SheetContent className="w-full max-w-md overflow-y-auto">
        <SheetTitle className="break-all pr-8">{secret.name}</SheetTitle>
        <SheetDescription>How Boxes use this credential</SheetDescription>
        <dl className="mt-6 grid gap-2 break-all text-body [&_dd]:mb-3 [&_dd]:font-mono [&_dt]:text-muted-foreground">
          <dt>ID</dt>
          <dd>{secret.id}</dd>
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
        </dl>
      </SheetContent>
    </Sheet>
  )
}

interface Props {
  secrets: SecretMetadata[]
  search: string
  onSearch: (value: string) => void
  busy: boolean
  onDelete?: (secret: SecretMetadata) => void
}

export function SecretTable({ secrets, search, onSearch, busy, onDelete }: Props) {
  const { tools, shortcutEnabled } = useSearchShortcut()
  const query = search.trim().toLowerCase()
  const matches = secrets.filter(({ name, hosts }) =>
    [name, ...hosts].some((value) => value.toLowerCase().includes(query)),
  )
  function clear() {
    onSearch('')
    tools.current?.querySelector('input')?.focus()
  }
  return (
    <>
      <div ref={tools}>
        <ResourceFilter
          label="Search secrets"
          placeholder="Search this page by name or host"
          className="md:w-[360px]"
          value={search}
          onChange={onSearch}
          count={
            search ? (
              <button aria-label="Clear search" onClick={clear} className="grid size-6 place-items-center">
                <X className="size-4" />
              </button>
            ) : (
              shortcutEnabled && <kbd className="rounded bg-muted px-2 py-1">/</kbd>
            )
          }
        />
      </div>
      {!matches.length ? (
        <ResourceFilterEmptyState title="No matching secrets on this page" onClear={clear} />
      ) : (
        <div className="overflow-hidden rounded-control border">
          <table aria-label="Secrets" className="block w-full table-fixed text-left text-body md:table">
            <thead className="sr-only bg-muted/40 text-muted-foreground md:not-sr-only">
              <tr className="[&_th]:px-4 [&_th]:py-3 [&_th]:font-medium">
                <th scope="col">Secret</th>
                <th scope="col">Allowed hosts</th>
                <th scope="col">Request headers</th>
                {onDelete && (
                  <th scope="col" className="w-16">
                    <span className="sr-only">Actions</span>
                  </th>
                )}
              </tr>
            </thead>
            <tbody className="block divide-y md:table-row-group md:border-t">
              {matches.map((secret) => (
                <tr
                  key={secret.id}
                  className="relative block cursor-pointer break-all px-4 py-3 hover:bg-muted/40 focus-within:bg-muted/40 md:table-row md:[&_td]:px-4 md:[&_td]:py-2"
                >
                  <td className="block py-2 pr-10 md:table-cell">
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
                  {onDelete && (
                    <td className="absolute right-2 top-2 md:static md:table-cell">
                      <DropdownMenu>
                        <DropdownMenuTrigger
                          aria-label={`Actions for ${secret.name}`}
                          disabled={busy}
                          className="relative z-10 grid size-9 place-items-center rounded-control hover:bg-muted"
                        >
                          <MoreHorizontal className="size-5" />
                        </DropdownMenuTrigger>
                        <DropdownMenuContent align="end">
                          <DropdownMenuItem className="text-destructive" onSelect={() => onDelete(secret)}>
                            Delete
                          </DropdownMenuItem>
                        </DropdownMenuContent>
                      </DropdownMenu>
                    </td>
                  )}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </>
  )
}
