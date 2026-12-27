/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { type Box, OrganizationRolePermissionsEnum as Permission } from '@boxlite-ai/api-client'
import { useQuery } from '@tanstack/react-query'
import { CopyButton } from '@/components/CopyButton'
import { Button } from '@/components/ui/button'
import { useApi } from '@/hooks/useApi'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { secretVariable } from '@/lib/secret-variable'
import { BoxDetailHeading } from './BoxDetailFields'

export function BoxSecretBindings({ box }: { box: Pick<Box, 'id' | 'organizationId'> }) {
  const {
    selectedOrganization,
    organizationMembersStatus,
    authenticatedUserOrganizationMember: member,
    authenticatedUserHasPermission: can,
  } = useSelectedOrganization()
  if (
    organizationMembersStatus !== 'ready' ||
    !member?.userId ||
    !box.id ||
    !box.organizationId ||
    box.organizationId !== selectedOrganization?.id ||
    box.organizationId !== member.organizationId ||
    (!member.isSystemAdmin && !can(Permission.READ_SECRETS))
  )
    return null

  return (
    <section
      aria-label="Attached secrets"
      className="ph-no-capture min-w-0 rounded-surface border border-border bg-card px-4 pb-3 pt-2 text-body"
    >
      <BoxDetailHeading title="Attached secrets" />
      <Bindings orgId={box.organizationId} userId={member.userId} boxId={box.id} />
    </section>
  )
}

function Bindings({ orgId, userId, boxId }: { orgId: string; userId: string; boxId: string }) {
  const api = useApi()
  const query = useQuery({
    queryKey: ['boxSecretBindings', orgId, userId, boxId],
    queryFn: ({ signal }) => api.getBoxSecretBindings(orgId, boxId, signal),
    placeholderData: undefined,
    staleTime: 0,
    gcTime: 0,
    retry: false,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  })
  // A quick revisit can beat cache eviction. Wait for a fresh authorization check.
  if (!query.isFetchedAfterMount || query.isPending || query.isFetching)
    return <p role="status">Loading attached secrets…</p>
  if (query.isError)
    return (
      <div role="alert" className="flex flex-wrap items-center justify-between gap-2">
        Could not load attached secrets.
        <Button variant="outline" size="sm" onClick={() => void query.refetch()}>
          Retry
        </Button>
      </div>
    )
  if (!query.data.length) return <p className="text-muted-foreground">No secrets attached.</p>

  return (
    <ul className="divide-y divide-border/35 [overflow-wrap:anywhere]">
      {query.data.map(({ name, hosts, headerNames }, index) => {
        const variable = secretVariable(name)
        return (
          <li key={index} className="space-y-1 py-2 first:pt-0 last:pb-0">
            <h3 className="font-mono font-semibold">{name}</h3>
            <dl className="grid grid-cols-1 items-baseline gap-x-3 gap-y-1 min-[390px]:grid-cols-[auto_minmax(0,1fr)] [&_dd]:font-mono [&_dt]:text-muted-foreground">
              <dt>Guest variable</dt>
              <dd className="flex items-center gap-1">
                <code>{variable}</code>
                <CopyButton value={variable} tooltipText="Copy variable name" size="icon-sm" />
              </dd>
              <dt>Allowed hosts</dt>
              <dd>{hosts.join(', ') || 'Not specified'}</dd>
              <dt>Request headers</dt>
              <dd>{headerNames.join(', ') || 'Not specified'}</dd>
            </dl>
          </li>
        )
      })}
    </ul>
  )
}
