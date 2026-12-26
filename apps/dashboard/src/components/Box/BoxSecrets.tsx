/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { useState } from 'react'
import { useInfiniteQuery, useQueryClient } from '@tanstack/react-query'
import { OrganizationRolePermissionsEnum as Permission } from '@boxlite-ai/api-client'
import type { SecretSpec } from '@/api/secret-types'
import { AsciiButton, BRAND, PanelNote } from '@/components/ascii'
import { CreateSecretDialog, creationError } from '@/components/CreateSecretDialog'
import { ResourceIdentity } from '@/components/ResourceLayout'
import { SavedSecretIcon } from '@/components/SecretTemplates'
import { X } from '@/components/ui/icon'
import { Input } from '@/components/ui/input'
import { useApi } from '@/hooks/useApi'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'

export type Choice = Pick<SecretSpec, 'name' | 'hosts'>

export function useBoxSecrets(open: boolean, prefillSecret?: Choice) {
  const {
    selectedOrganization,
    organizationMembersStatus,
    authenticatedUserOrganizationMember,
    authenticatedUserHasPermission,
  } = useSelectedOrganization()
  const admin = authenticatedUserOrganizationMember?.isSystemAdmin
  const org =
    open && organizationMembersStatus === 'ready' && (admin || authenticatedUserHasPermission(Permission.READ_SECRETS))
      ? selectedOrganization?.id
      : undefined
  const write = Boolean(org && (admin || authenticatedUserHasPermission(Permission.WRITE_SECRETS)))
  const [draft, setDraft] = useState(() => ({
    org,
    write,
    items: org && prefillSecret ? [{ name: prefillSecret.name, hosts: prefillSecret.hosts }] : [],
  }))
  if (draft.org !== org || draft.write !== write) setDraft({ org, write, items: [] })
  function update(items: Choice[]) {
    setDraft((current) => (current === draft ? { ...draft, items } : current))
  }
  return { ...draft, update }
}

export function BoxSecrets({ selection }: { selection: ReturnType<typeof useBoxSecrets> }) {
  const { org, write, items, update } = selection
  const [expanded, setExpanded] = useState(false)
  const remove = (name: string) => update(items.filter((item) => item.name !== name))
  if (!org) return null
  return (
    <div className="flex flex-col gap-[11px] border-t border-border pt-5">
      <div className="flex items-center justify-between gap-3">
        <div className="form-field-label">
          <span style={{ color: BRAND }}>▸</span> Secrets
        </div>
        <AsciiButton size="sm" aria-expanded={expanded} onClick={() => setExpanded(!expanded)}>
          {expanded ? 'Done' : '+ Add secret'}
        </AsciiButton>
      </div>
      {items.map(({ name, hosts }) => (
        <div className="flex items-center justify-between gap-2" key={name}>
          <SecretLabel name={name} hosts={hosts} />
          <AsciiButton
            size="sm"
            className="max-sm:size-10 max-sm:p-0"
            aria-label={'Remove ' + name}
            onClick={() => remove(name)}
          >
            <X aria-hidden className="sm:hidden" />
            <span className="hidden sm:inline">Remove</span>
          </AsciiButton>
        </div>
      ))}
      {(expanded || items.length > 0) && (
        <PanelNote>
          Any process in this Box can use selected secrets on the listed hosts.
          {items.length > 0 && ' A reused name may resolve to a different secret or hosts at creation.'}
        </PanelNote>
      )}
      {expanded && (
        <Picker
          org={org}
          write={write}
          items={items}
          toggle={({ name, hosts }) =>
            items.some((item) => item.name === name) ? remove(name) : update([...items, { name, hosts }])
          }
          onCreated={({ name, hosts }) => {
            update([...items.filter((item) => item.name !== name), { name, hosts }])
            setExpanded(false)
          }}
        />
      )}
    </div>
  )
}

function SecretLabel({ name, hosts }: Choice) {
  return (
    <ResourceIdentity icon={<SavedSecretIcon hosts={hosts} />}>
      <span className="grid min-w-0 gap-0.5 font-mono [overflow-wrap:anywhere]">
        <strong className="text-body font-semibold">{name}</strong>
        <span className="text-meta text-muted-foreground">{hosts.join(', ')}</span>
      </span>
    </ResourceIdentity>
  )
}

function Picker({
  org,
  write,
  items,
  toggle,
  onCreated,
}: {
  org: string
  write: boolean
  items: Choice[]
  toggle: (choice: Choice) => void
  onCreated: (choice: Choice) => void
}) {
  const api = useApi()
  const client = useQueryClient()
  const [search, setSearch] = useState('')
  const [creating, setCreating] = useState(false)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const list = useInfiniteQuery({
    queryKey: ['organization-secrets', org, 'box-picker', 'pages'],
    initialPageParam: undefined as string | undefined,
    queryFn: ({ pageParam, signal }) => api.listOrganizationSecrets(org, pageParam, signal),
    getNextPageParam: (page) => page.next_page_token || undefined,
    placeholderData: undefined,
    retry: false,
    staleTime: 0,
    gcTime: 0,
  })
  const options = list.data?.pages.flatMap((page) => page.secrets) ?? []
  const results = options.filter(({ name, hosts }) =>
    [name, ...hosts].some((value) => value.toLowerCase().includes(search.trim().toLowerCase())),
  )
  async function create(spec: SecretSpec) {
    if (!write || busy) return
    setBusy(true)
    setError('')
    try {
      await api.createOrganizationSecret(org, spec)
      onCreated({ name: spec.name, hosts: spec.hosts })
    } catch (cause) {
      setError(creationError(cause))
    } finally {
      setBusy(false)
      const filters = { queryKey: ['organization-secrets', org] }
      void client.cancelQueries(filters).then(() => client.invalidateQueries(filters))
    }
  }
  return (
    <div className="grid min-w-0 gap-2 rounded-control border border-border p-3">
      <Input
        type="search"
        aria-label="Search secrets"
        placeholder="Search by name or host"
        value={search}
        onChange={(event) => setSearch(event.target.value)}
      />
      {list.isPending ? (
        <p role="status">Loading secrets…</p>
      ) : list.isError ? (
        <div role="alert">
          Could not load secrets.{' '}
          <AsciiButton onClick={() => void (list.isFetchNextPageError ? list.fetchNextPage() : list.refetch())}>
            Retry
          </AsciiButton>
        </div>
      ) : (
        <div className="-mx-3 max-h-52 overflow-y-auto">
          {!results.length && (
            <p className="px-3" role="status">
              {options.length ? 'No matching secrets.' : 'No secrets yet.'}
            </p>
          )}
          {results.map(({ id, name, hosts }) => (
            <label
              key={id}
              className="resource-list-row flex cursor-pointer items-center justify-between gap-2 last:border-b-0 has-[:checked]:bg-selection max-sm:px-2"
            >
              <SecretLabel name={name} hosts={hosts} />
              <input
                type="checkbox"
                className="size-4 shrink-0 accent-brand"
                checked={items.some((item) => item.name === name)}
                onChange={() => toggle({ name, hosts })}
              />
            </label>
          ))}
        </div>
      )}
      {list.hasNextPage && !list.isError && (
        <AsciiButton disabled={list.isFetching} onClick={() => void list.fetchNextPage()}>
          Load more secrets
        </AsciiButton>
      )}
      {write && (
        <AsciiButton
          onClick={() => {
            setError('')
            setCreating(true)
          }}
        >
          Create new secret
        </AsciiButton>
      )}
      {creating && (
        <CreateSecretDialog fromBox busy={busy} error={error} onCreate={create} onClose={() => setCreating(false)} />
      )}
    </div>
  )
}
