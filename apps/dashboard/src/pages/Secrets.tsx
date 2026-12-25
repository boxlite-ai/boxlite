/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { OrganizationRolePermissionsEnum as Permission } from '@boxlite-ai/api-client'
import type { SecretMetadata, SecretSpec } from '@/api/secret-types'
import { BoxliteError } from '@/api/errors'
import { AsciiButton } from '@/components/ascii'
import { CreateSecretDialog, creationError } from '@/components/CreateSecretDialog'
import { ResourceEmptyState, ResourceErrorState, ResourceLoadingState } from '@/components/ResourceLayout'
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogTitle } from '@/components/ui/dialog'
import { LockKeyhole, Plus } from '@/components/ui/icon'
import { SecretTable } from '@/components/SecretTable'
import { useApi } from '@/hooks/useApi'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'

const statusOf = (error: unknown) => (error instanceof BoxliteError ? error.statusCode : undefined)
const denied = 'You do not have permission to perform this action.'

function OrganizationSecrets({ org, canRead, canWrite }: { org: string; canRead: boolean; canWrite: boolean }) {
  const api = useApi()
  const [tokens, setTokens] = useState<string[]>([])
  const queryClient = useQueryClient()
  const listKey = ['organization-secrets', org]
  const token = tokens.at(-1)
  const list = useQuery({
    queryKey: [...listKey, token],
    queryFn: ({ signal }) => api.listOrganizationSecrets(org, token, signal),
    enabled: canRead,
    placeholderData: undefined,
    gcTime: 0,
    staleTime: 0,
    retry: false,
  })
  const [search, setSearch] = useState('')
  const [creating, setCreating] = useState(false)
  const [target, setTarget] = useState<Pick<SecretMetadata, 'id' | 'name'> | null>(null)
  const [busy, setBusy] = useState(false)
  const [notice, setNotice] = useState('')

  function refresh() {
    setTokens([])
    // A pending first load can otherwise be reused after the write.
    const filters = { queryKey: listKey }
    void queryClient.cancelQueries(filters).then(() => queryClient.invalidateQueries(filters))
  }
  async function create(spec: SecretSpec) {
    if (!canWrite || busy) return
    setBusy(true)
    setNotice('')
    try {
      await api.createOrganizationSecret(org, spec)
      setSearch('')
      setCreating(false)
      setNotice('Secret created.')
      refresh()
    } catch (error) {
      const status = statusOf(error)
      setNotice(creationError(error))
      if (status !== 400 && status !== 403 && status !== 409) refresh()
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
      setTarget(null)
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
          setTarget(null)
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

  const next = list.data?.next_page_token
  return (
    <main className="page-container space-y-4 pt-4 md:pt-[23px]">
      <header className="resource-page-header justify-between md:items-start">
        <div>
          <h1 className="resource-title">Secrets</h1>
          <p className="mt-1 text-body text-muted-foreground">Manage credentials for your Boxes.</p>
        </div>
        {canWrite && (
          <AsciiButton
            variant="primary"
            className="h-11 md:h-[38px]"
            disabled={busy}
            onClick={() => {
              setNotice('')
              setCreating(true)
            }}
          >
            <Plus />
            Create secret
          </AsciiButton>
        )}
      </header>
      {!target && !creating && notice && <p role="status">{notice}</p>}
      {!canRead ? (
        <ResourceEmptyState title="Permission required to view secrets" icon={<LockKeyhole />} />
      ) : list.isError ? (
        <ResourceErrorState
          title={
            statusOf(list.error) === 403 ? 'Permission required to view secrets' : 'Secret list temporarily unavailable'
          }
          onRetry={() => void list.refetch()}
        />
      ) : list.isPending ? (
        <ResourceLoadingState title="Loading secrets…" />
      ) : (
        <>
          {list.data.secrets.length === 0 && (
            <ResourceEmptyState
              title={token || next ? 'No secrets on this page' : 'No secrets yet.'}
              icon={<LockKeyhole />}
            />
          )}
          {list.data.secrets.length > 0 && (
            <SecretTable
              secrets={list.data.secrets}
              search={search}
              onSearch={setSearch}
              busy={busy}
              onDelete={
                canWrite
                  ? ({ id, name }) => {
                      setNotice('')
                      setTarget({ id, name })
                    }
                  : undefined
              }
            />
          )}
        </>
      )}
      {canRead && (tokens.length > 0 || next) && (
        <nav className="flex gap-2" aria-label="Secret pages">
          <AsciiButton disabled={!tokens.length} onClick={() => setTokens(tokens.slice(0, -1))}>
            Previous page
          </AsciiButton>
          <AsciiButton disabled={!next || list.isError} onClick={() => next && setTokens([...tokens, next])}>
            Next page
          </AsciiButton>
        </nav>
      )}
      {creating && (
        <CreateSecretDialog busy={busy} error={notice} onClose={() => setCreating(false)} onCreate={create} />
      )}
      {target && (
        <Dialog open onOpenChange={(open) => !open && setTarget(null)}>
          <DialogContent>
            <DialogTitle>Delete {target.name}?</DialogTitle>
            <DialogDescription>This permanently removes this secret from the organization.</DialogDescription>
            {notice && <p role="alert">{notice}</p>}
            <DialogFooter>
              <AsciiButton onClick={() => setTarget(null)}>Cancel</AsciiButton>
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
    authenticatedUserOrganizationMember,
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
  const systemAdmin = authenticatedUserOrganizationMember?.isSystemAdmin === true
  const canRead = systemAdmin || authenticatedUserHasPermission(Permission.READ_SECRETS)
  const canWrite = systemAdmin || authenticatedUserHasPermission(Permission.WRITE_SECRETS)
  return (
    <OrganizationSecrets
      key={`${selectedOrganization.id}:${canRead}:${canWrite}`}
      org={selectedOrganization.id}
      canRead={canRead}
      canWrite={canWrite}
    />
  )
}
