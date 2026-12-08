/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { OrganizationRolePermissionsEnum as Permission } from '@boxlite-ai/api-client'
import type { SecretMetadata, SecretSpec } from '@/api/secret-types'
import { BoxliteError } from '@/api/errors'
import { AsciiButton } from '@/components/ascii'
import { CreateSecretDialog } from '@/components/CreateSecretDialog'
import TooltipButton from '@/components/TooltipButton'
import { ResourceEmptyState, ResourceErrorState, ResourceLoadingState } from '@/components/ResourceLayout'
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogTitle } from '@/components/ui/dialog'
import { ChevronRight, KeyRound, Plus, Trash } from '@/components/ui/icon'
import { useApi } from '@/hooks/useApi'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'

const statusOf = (error: unknown) => (error instanceof BoxliteError ? error.statusCode : undefined)
const denied = 'You do not have permission to perform this action.'

const creationErrors: Record<number, string> = {
  400: 'Check the secret fields, allowed hosts and header templates.',
  403: denied,
  409: 'A secret with this name already exists in this organization.',
  503: 'The secret service is temporarily unavailable.',
}

function OrganizationSecrets({ org, canRead, canWrite }: { org: string; canRead: boolean; canWrite: boolean }) {
  const api = useApi()
  const [tokens, setTokens] = useState<string[]>([])
  const [revision, setRevision] = useState(0)
  const token = tokens.at(-1)
  const list = useQuery({
    queryKey: ['organization-secrets', org, token, revision],
    queryFn: ({ signal }) => api.listOrganizationSecrets(org, token, signal),
    enabled: canRead,
    placeholderData: undefined,
    gcTime: 0,
    staleTime: 0,
    retry: false,
  })
  const [dialog, setDialog] = useState<'create' | Pick<SecretMetadata, 'id' | 'name'> | null>(null)
  const target = dialog === 'create' ? null : dialog
  const [busy, setBusy] = useState(false)
  const [notice, setNotice] = useState('')

  // A completed write starts a fresh first page only in its originating view.
  function refresh() {
    setTokens([])
    setRevision((value) => value + 1)
  }
  function showDialog(next: typeof dialog) {
    setNotice('')
    setDialog(next)
  }
  async function create(spec: SecretSpec) {
    if (!canWrite || busy) return
    setBusy(true)
    setNotice('')
    try {
      await api.createOrganizationSecret(org, spec)
      setDialog(null)
      setNotice('Secret created.')
      if (canRead) refresh()
    } catch (error) {
      setNotice(creationErrors[statusOf(error) ?? 0] ?? 'Secret creation could not be confirmed.')
    } finally {
      setBusy(false)
    }
  }
  async function remove() {
    if (!target || !canWrite || busy) return
    setBusy(true)
    setNotice('')
    try {
      await api.deleteOrganizationSecret(org, target.id)
      setDialog(null)
      setNotice('Secret deleted.')
      refresh()
    } catch (error) {
      switch (statusOf(error)) {
        case 409:
          setNotice('A Box still references this secret. Stopped Boxes retain their references until destroyed.')
          break
        case 403:
          setNotice(denied)
          break
        case 404:
          setNotice('This secret is no longer available.')
          setDialog(null)
          refresh()
          break
        default:
          setNotice('Deletion could not be confirmed. The list is refreshing. You can retry this secret ID.')
          refresh()
      }
    } finally {
      setBusy(false)
    }
  }

  const columns = `sm:grid-cols-[minmax(0,2fr)_minmax(0,3fr)] sm:gap-x-6 ${canWrite ? 'pr-14' : 'pr-4'}`
  const next = list.data?.next_page_token
  return (
    <main className="page-container space-y-5 pt-5 lg:pt-[26px]">
      <header className="resource-page-header flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="font-display text-page font-semibold">Secrets</h1>
          <p className="mt-1 text-body text-muted-foreground">Credentials your Boxes use to call external hosts.</p>
        </div>
        {canWrite && (
          <AsciiButton variant="primary" disabled={busy} onClick={() => showDialog('create')}>
            <Plus />
            Create secret
          </AsciiButton>
        )}
      </header>
      {!dialog && notice && <p role="status">{notice}</p>}
      {!canRead ? (
        <ResourceEmptyState title="Permission required to view secrets" icon={<KeyRound />} />
      ) : list.isError ? (
        <ResourceErrorState
          title={
            statusOf(list.error) === 403 ? 'Permission required to view secrets' : 'Secret list temporarily unavailable'
          }
          onRetry={() => void list.refetch()}
        />
      ) : list.isPending ? (
        <ResourceLoadingState title="Loading secrets…" />
      ) : list.data.secrets.length === 0 ? (
        <ResourceEmptyState
          title={tokens.length ? 'No secrets on this page' : 'No organization secrets yet'}
          icon={<KeyRound />}
        />
      ) : (
        <section aria-label="Organization secrets" className="border-y border-border">
          <div className={`resource-list-head hidden sm:grid ${columns}`} aria-hidden="true">
            <span className="pl-6">Name</span>
            <span>Allowed hosts</span>
          </div>
          {list.data.secrets.map((secret) => (
            <div key={secret.id} className="relative border-b border-border/60 last:border-0">
              <details className="group">
                <summary
                  className={`grid ${columns} cursor-pointer list-none items-center gap-y-2 py-3.5 pl-4 hover:bg-accent/40 focus-visible:outline focus-visible:outline-2 focus-visible:outline-ring [&::-webkit-details-marker]:hidden`}
                >
                  <span className="flex min-w-0 items-center gap-2 font-mono text-body font-semibold [overflow-wrap:anywhere]">
                    <ChevronRight
                      aria-hidden="true"
                      className="size-4 shrink-0 text-muted-foreground group-open:rotate-90"
                    />
                    {secret.name}
                  </span>
                  <span className="flex min-w-0 flex-wrap items-center gap-1.5 pl-6 sm:pl-0">
                    <span className="text-meta text-muted-foreground sm:sr-only">Allowed hosts</span>
                    {secret.hosts.map((host, index) => (
                      <code
                        key={index}
                        className="max-w-full rounded-sm bg-muted px-2 py-0.5 text-meta [overflow-wrap:anywhere]"
                      >
                        {host}
                      </code>
                    ))}
                  </span>
                </summary>
                <div className="border-t border-border/60 bg-muted/30 px-4 py-4 sm:pl-10">
                  <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-2 text-meta [&>dt]:text-muted-foreground [&>dd]:font-mono [&>dd]:[overflow-wrap:anywhere]">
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
                    <dt>Secret ID</dt>
                    <dd>{secret.id}</dd>
                  </dl>
                </div>
              </details>
              {canWrite && (
                <TooltipButton
                  variant="quiet"
                  size="icon"
                  className="absolute right-3 top-2"
                  tooltipText={`Delete secret ${secret.name}`}
                  disabled={busy}
                  onClick={() => showDialog({ id: secret.id, name: secret.name })}
                >
                  <Trash aria-hidden="true" />
                </TooltipButton>
              )}
            </div>
          ))}
        </section>
      )}
      {canRead && (tokens.length > 0 || next) && (
        <nav className="flex flex-wrap items-center gap-2" aria-label="Secret pages">
          <span className="mr-auto text-meta text-muted-foreground">Page {tokens.length + 1}</span>
          <AsciiButton disabled={!tokens.length} onClick={() => setTokens(tokens.slice(0, -1))}>
            Previous page
          </AsciiButton>
          <AsciiButton disabled={!next || list.isError} onClick={() => next && setTokens([...tokens, next])}>
            Next page
          </AsciiButton>
        </nav>
      )}
      {dialog === 'create' && (
        <CreateSecretDialog busy={busy} error={notice} onClose={() => showDialog(null)} onCreate={create} />
      )}
      {target && (
        <Dialog open onOpenChange={(open) => !open && showDialog(null)}>
          <DialogContent>
            <DialogTitle>Delete {target.name}?</DialogTitle>
            <DialogDescription>This permanently removes this secret from the organization.</DialogDescription>
            {notice && <p role="alert">{notice}</p>}
            <DialogFooter>
              <AsciiButton onClick={() => showDialog(null)}>Cancel</AsciiButton>
              <AsciiButton variant="dangerSolid" disabled={busy} onClick={remove}>
                Delete secret
              </AsciiButton>
            </DialogFooter>
          </DialogContent>
        </Dialog>
      )}
    </main>
  )
}

export default function Secrets() {
  usePageTitle('Secrets')
  const {
    selectedOrganization,
    authenticatedUserHasPermission,
    organizationMembersStatus,
    refreshOrganizationMembers,
  } = useSelectedOrganization()
  if (!selectedOrganization) return <p>Select an organization to manage secrets.</p>
  if (organizationMembersStatus === 'error')
    return (
      <ResourceErrorState
        title="Could not load permissions"
        onRetry={() => void refreshOrganizationMembers().catch(() => undefined)}
      />
    )
  if (organizationMembersStatus !== 'ready') return <ResourceLoadingState title="Loading permissions…" />
  const canRead = authenticatedUserHasPermission(Permission.READ_SECRETS)
  const canWrite = authenticatedUserHasPermission(Permission.WRITE_SECRETS)
  return (
    <OrganizationSecrets
      key={`${selectedOrganization.id}:${canRead}:${canWrite}`}
      org={selectedOrganization.id}
      canRead={canRead}
      canWrite={canWrite}
    />
  )
}
