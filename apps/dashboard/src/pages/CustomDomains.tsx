/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import React, { useEffect, useState } from 'react'
import { useIsMutating, useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { generatePath, Link } from 'react-router-dom'
import { RoutePath } from '@/enums/RoutePath'
import { useApi } from '@/hooks/useApi'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { Dialog, DialogDescription, DialogTitle } from '@/components/ui/dialog'
import { FormDialogContent, FormDialogHeader, FormDialogBody, FormDialogFooter } from '@/components/ui/form-dialog'
import { AsciiButton } from '@/components/ascii'
import { ResourceEmptyState, ResourceIdentity, StatusIndicator } from '@/components/ResourceLayout'
import { Copy, Globe, Plus } from '@/components/ui/icon'
import { DomainResourceIcon } from '@/components/ResourceStateIcon'
import { TechnicalText } from '@/components/TechnicalText'
import { Input } from '@/components/ui/input'
import { copyToClipboard } from '@/lib/copy-text'
import { toast } from 'sonner'
import type { CustomDomain, CustomDomainList, HeldDomain } from '@/api/domain-types'

const ERRORS: Record<string, string> = {
  ownership_txt_mismatch: 'The TXT record does not match this configuration. Copy the current value below.',
  traffic_cname_mismatch: 'Point the traffic CNAME to the exact platform endpoint below.',
  dns_record_missing: 'A DNS record is missing. Check the names and allow time for DNS propagation.',
  dns_unavailable: 'DNS could not be checked. Retry when you are ready.',
  certificate_dns_mismatch:
    'The certificate authorization CNAME is missing or does not match. Copy its exact name and value below; do not replace the traffic CNAME.',
  confirmation_required: 'Configure all three records, then confirm to verify DNS.',
  domain_superseded: 'A newer verified application owns this hostname. This configuration is no longer valid.',
  domain_creation_limited: 'Wait for pending resource cleanup before creating another configuration.',
  domain_already_owned: 'This hostname is already held by another organization. Release it there before retrying.',
  provider_capacity_exhausted:
    'The HTTPS service has reached capacity. Contact support; platform domain allowance is separate.',
  provider_permission_denied: 'The HTTPS service needs platform attention. Contact support.',
  provider_unavailable: 'The HTTPS service is temporarily unavailable. Return here to continue checking.',
  provider_resource_conflict: 'The HTTPS configuration needs platform attention. Contact support.',
  provider_invalid_response:
    'The HTTPS service returned an unexpected response. Contact support if checks keep failing.',
  certificate_provisioning_failed: 'HTTPS setup could not be completed. Please try again.',
  certificate_renewal_failed:
    'HTTPS certificate renewal needs attention. Contact support@boxlite.ai. Your existing configuration is retained.',
  provider_request_rejected:
    'The certificate request was rejected. Correct the reported configuration or contact support before retrying.',
  https_not_ready: 'The certificate is not yet available at every entry point. Return here to continue checking.',
  subscription_required: 'Custom domains require a Team or higher plan. Your configuration is retained.',
  subscription_not_ready:
    'Subscription eligibility could not be confirmed. Access pauses when the current grant expires.',
}

function needsDnsPreparation(domain: CustomDomain) {
  return (
    !domain.confirmed &&
    !domain.ready &&
    domain.phase !== 'superseded' &&
    domain.dnsRecords.length < 3 &&
    (!domain.errorCode || domain.errorCode === 'dns_configuration_pending')
  )
}

function DomainStatus({ domain, active }: { domain: CustomDomain; active: boolean }) {
  const label =
    domain.phase === 'superseded'
      ? 'Replaced'
      : domain.errorCode
        ? 'Needs attention'
        : domain.ready
          ? active
            ? 'Ready'
            : 'Setup completed'
          : domain.confirmed
            ? 'Waiting for HTTPS CA'
            : domain.dnsRecords.length
              ? 'Waiting for DNS verification'
              : 'Getting DNS configuration'
  return (
    <StatusIndicator
      label={label}
      normalizeLabel={label !== 'Waiting for HTTPS CA'}
      color={`hsl(var(--${domain.errorCode ? 'warning' : domain.ready && active ? 'brand' : 'muted-foreground'}))`}
    />
  )
}

export default function CustomDomains({
  organizationId,
  canManage,
  canDelete,
  held,
}: {
  organizationId: string
  canManage: boolean
  canDelete: (target: HeldDomain['target']) => boolean
  held: HeldDomain[]
}) {
  const api = useApi()
  const client = useQueryClient()
  const key = ['custom-domains', organizationId]
  const [open, setOpen] = useState(false)
  const [hostname, setHostname] = useState('')
  const [selected, setSelected] = useState<string | null>(null)
  const [deleting, setDeleting] = useState<string | null>(null)
  const [preparing, setPreparing] = useState<{ id: string; organizationId: string } | null>(null)
  const pendingMutations = useIsMutating({ mutationKey: key })
  const canRefreshStatus = (data: CustomDomainList | undefined) =>
    pendingMutations === 0 &&
    !!data?.enabled &&
    data.domains.some(
      (item) => !item.ready && item.phase !== 'superseded' && (!open || (item.id === selected && item.confirmed)),
    )
  const query = useQuery({
    queryKey: key,
    queryFn: () => api.listCustomDomains(organizationId),
    enabled: canManage,
    refetchOnWindowFocus: (query) => (canRefreshStatus(query.state.data) ? 'always' : false),
    refetchOnReconnect: (query) => (canRefreshStatus(query.state.data) ? 'always' : false),
    refetchInterval: (query) => (canRefreshStatus(query.state.data) ? 60_000 : false),
    refetchIntervalInBackground: false,
    retry: false,
  })
  const refresh = async () => {
    await Promise.all([
      client.invalidateQueries({ queryKey: key }),
      client.invalidateQueries({ queryKey: queryKeys.domains.list(organizationId) }),
    ])
  }
  const saveDomain = (result: CustomDomain) => {
    client.setQueryData<CustomDomainList>(key, (current) => {
      if (!current) return current
      const exists = current.domains.some((item) => item.id === result.id)
      return {
        ...current,
        domains: exists
          ? current.domains.map((item) => (item.id === result.id ? result : item))
          : [...current.domains, result],
      }
    })
  }
  const receivePreparation = (result: CustomDomain) => {
    saveDomain(result)
    setSelected(result.id)
    setPreparing(needsDnsPreparation(result) ? { id: result.id, organizationId } : null)
  }
  const create = useMutation({
    mutationKey: key,
    onMutate: () => client.cancelQueries({ queryKey: key }),
    mutationFn: () => api.createCustomDomain(organizationId, hostname),
    onSuccess: (result) => {
      receivePreparation(result)
      void client.invalidateQueries({ queryKey: key })
    },
  })
  const action = useMutation({
    mutationKey: key,
    onMutate: async () => {
      const state = client.getQueryState(key)
      const interruptedRefresh = state?.isInvalidated && state.fetchStatus === 'fetching'
      await client.cancelQueries({ queryKey: key })
      return interruptedRefresh
    },
    mutationFn: async (operation: { type: 'verify' | 'prepare' | 'retry' | 'delete'; id: string }) => {
      if (operation.type === 'verify') return api.verifyCustomDomain(organizationId, operation.id)
      if (operation.type === 'prepare') return api.prepareCustomDomain(organizationId, operation.id)
      if (operation.type === 'retry') return api.advanceCustomDomain(organizationId, operation.id)
      if (operation.type === 'delete') await api.deleteCustomDomain(organizationId, operation.id)
    },
    onSuccess: async (result, operation) => {
      if (result) {
        if (operation.type === 'prepare') receivePreparation(result)
        else saveDomain(result)
        // A slow held-domain refresh must not delay the verification result.
        void client.invalidateQueries({ queryKey: queryKeys.domains.list(organizationId) })
        return
      }
      if (operation.type === 'delete') {
        setSelected(null)
        setDeleting(null)
      }
      await refresh()
    },
    onError: () => setPreparing(null),
    onSettled: (_result, error, operation, interruptedRefresh) => {
      // Setup can interrupt the post-create quota read. Successful deletion already refreshes both lists.
      if (interruptedRefresh && (operation.type !== 'delete' || error)) {
        void client.invalidateQueries({ queryKey: key })
      }
    },
  })
  const data = query.data
  const atCapacity = data?.subscription === 'active' && data.remaining === 0
  const canSetup = canManage && data?.enabled && data.subscription !== 'required'
  // The first list refresh can lag behind the new draft shown in the DNS dialog.
  const domain =
    data?.domains.find((value) => value.id === selected) ?? (create.data?.id === selected ? create.data : undefined)
  const canSubmitHostname = canSetup && (!!domain || data.remaining > 0)
  const canRemove =
    domain &&
    canDelete(
      domain.phase === 'superseded' ? null : (held.find((item) => item.hostname === domain.hostname)?.target ?? null),
    )
  const waitingForRecords =
    !!domain &&
    preparing?.organizationId === organizationId &&
    preparing.id === domain.id &&
    needsDnsPreparation(domain)
  useEffect(() => {
    if (!waitingForRecords || !open || !canSetup || !domain || action.isPending || create.isPending) return
    const timer = window.setTimeout(
      () => action.mutate({ type: 'prepare', id: domain.id }),
      Math.max(3, domain.retryAfter || 3) * 1000,
    )
    return () => window.clearTimeout(timer)
  }, [waitingForRecords, open, canSetup, domain, action.isPending, create.isPending, action.mutate])
  const showHostnameForm =
    !domain || (!domain.confirmed && !domain.ready && domain.phase !== 'superseded' && domain.dnsRecords.length < 3)
  const formHostname = domain?.hostname ?? hostname
  const canRetryHttps = domain?.confirmed && !domain.ready && !!domain.errorCode && domain.phase !== 'superseded'
  const run = (type: 'verify' | 'prepare' | 'retry' | 'delete') => {
    if (!domain) return
    action.mutate(
      { type, id: domain.id },
      {
        onSuccess: (result) => {
          if (!result) return
          if (type === 'retry') {
            if (result.errorCode || !result.confirmed || result.phase === 'superseded')
              toast.error('HTTPS setup still needs attention.')
            else if (result.ready) toast.success('HTTPS is ready.')
            else toast.info('HTTPS setup is in progress. You can check back later.')
            return
          }
          if (type !== 'verify') return
          if (!result.confirmed || result.phase === 'superseded') {
            if (result.errorCode)
              toast.error(ERRORS[result.errorCode] ?? 'DNS verification failed. Check the records and retry.')
            else toast.info('DNS verification is still pending. Please try again.')
            return
          }
          const description = result.errorCode
            ? (ERRORS[result.errorCode] ?? 'HTTPS setup needs attention. Reopen this domain to review the error.')
            : result.ready
              ? 'HTTPS is ready.'
              : result.submissionStatus === 'accepted'
                ? 'HTTPS is being enabled. You can return later to check progress.'
                : result.submissionStatus === 'unknown'
                  ? 'Certificate submission is not yet confirmed. Return later to check progress.'
                  : 'The certificate request has not been submitted. Return later to check progress.'
          toast.success('DNS verification passed.', { description })
          setOpen(false)
        },
      },
    )
  }
  const busy = create.isPending || action.isPending || (waitingForRecords && canSetup)
  const copyRecord = async (value: string, label: string) => {
    if (await copyToClipboard(value)) toast.success(`${label} copied`)
    else toast.error('Could not copy DNS record. Select the value and copy it manually.')
  }
  if (!canManage) return null
  return (
    <section className="min-h-0 pb-6 text-body" aria-label="Custom domains">
      <div className="resource-toolbar">
        {data && (
          <span className="font-mono text-meta tabular-nums text-muted-foreground">
            {data.used} / {data.limit} custom domains
          </span>
        )}
        <div className="flex-1" />
        <AsciiButton
          data-console-action="new_custom_domain"
          disabled={atCapacity}
          variant="primary"
          className="h-11 sm:h-9"
          onClick={() => {
            setSelected(null)
            setHostname('')
            create.reset()
            action.reset()
            setDeleting(null)
            setOpen(true)
          }}
        >
          <Plus className="size-3.5" /> Add custom domain
        </AsciiButton>
      </div>
      {query.isPending && (
        <p role="status" className="py-10 text-muted-foreground">
          Loading custom domains…
        </p>
      )}
      {query.isError && !data && (
        <div role="alert" className="flex items-center gap-3 py-6 text-destructive">
          Unable to load custom domains.
          <AsciiButton onClick={() => void query.refetch()}>Retry</AsciiButton>
        </div>
      )}
      {data && !data.enabled && (
        <p className="mt-4 text-muted-foreground">Custom domains are not enabled on this deployment.</p>
      )}
      {data?.subscription === 'required' && (
        <p role="status" className="mt-4 text-muted-foreground">
          Custom domains require a Team or higher plan.
        </p>
      )}
      {data && data.domains.length === 0 && (
        <ResourceEmptyState icon={<Globe className="size-6" />} title="Bring your own domain" />
      )}
      {data && data.domains.length > 0 && (
        <div className="resource-content scroll-edge mt-[14px]">
          <table className="resource-table w-full min-w-[640px] table-fixed text-left font-sans text-body">
            <colgroup>
              <col className="w-[36%]" />
              <col className="w-[16%]" />
              <col className="w-[26%]" />
              <col className="w-[10%]" />
              <col className="w-[12%]" />
            </colgroup>
            <thead className="border-b border-border text-meta text-muted-foreground">
              <tr>
                {['Domain', 'Target type', 'Associated with', 'Port', 'Actions'].map((label) => (
                  <th
                    key={label}
                    scope="col"
                    className={`h-11 px-4 py-3 font-medium ${label === 'Actions' ? 'text-right' : ''}`}
                  >
                    {label}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {data.domains.map((item) => {
                const target = held.find((value) => value.hostname === item.hostname)?.target
                return (
                  <tr
                    key={item.id}
                    className="border-b border-border/60 transition-colors hover:bg-accent/40 focus-within:bg-accent/40"
                  >
                    <td className="px-4 py-3">
                      <button
                        type="button"
                        aria-label={`Manage ${item.hostname}`}
                        className="flex w-full min-w-0 items-center gap-3 text-left hover:text-brand focus-visible:outline focus-visible:outline-2 focus-visible:outline-brand"
                        onClick={() => {
                          setSelected(item.id)
                          action.reset()
                          setDeleting(null)
                          setOpen(true)
                          if (item.confirmed && !item.ready && item.phase !== 'superseded') void query.refetch()
                        }}
                      >
                        <ResourceIdentity icon={<DomainResourceIcon bound={Boolean(target)} />}>
                          <span className="resource-name font-semibold" title={item.hostname}>
                            <TechnicalText value={item.hostname} kind="hostname" />
                          </span>
                        </ResourceIdentity>
                      </button>
                    </td>
                    <td className="px-4 py-3 text-muted-foreground">
                      {target ? (target.type === 'box' ? 'Box' : 'App') : 'Unbound'}
                    </td>
                    <td className="truncate px-4 py-3 font-mono text-muted-foreground">
                      {target?.type === 'box' ? (
                        <Link
                          to={generatePath(RoutePath.BOX_DETAILS, { boxId: encodeURIComponent(target.box) })}
                          className="text-foreground underline underline-offset-4 hover:text-brand focus-visible:outline focus-visible:outline-2 focus-visible:outline-brand"
                        >
                          {target.box}
                        </Link>
                      ) : (
                        (target?.app ?? '—')
                      )}
                    </td>
                    <td className="px-4 py-3 font-mono tabular-nums text-muted-foreground">
                      {target?.type === 'box' ? target.port : '—'}
                    </td>
                    <td className="px-4 py-3 text-right">
                      <AsciiButton
                        variant="quiet"
                        size="icon"
                        aria-label={`Copy ${item.hostname}`}
                        title="Copy domain"
                        onClick={async () => {
                          if (await copyToClipboard(item.hostname)) toast.success('Domain copied')
                          else toast.error('Could not copy domain. Select the hostname and copy it manually.')
                        }}
                      >
                        <Copy className="size-3.5" />
                      </AsciiButton>
                    </td>
                  </tr>
                )
              })}
            </tbody>
          </table>
        </div>
      )}
      <Dialog
        open={open}
        onOpenChange={(next) => {
          if (!busy) {
            setOpen(next)
          }
        }}
      >
        <FormDialogContent
          className={showHostnameForm ? 'sm:max-w-[480px]' : 'sm:max-w-[680px]'}
          showCloseButton={!busy}
        >
          <FormDialogHeader>
            <DialogTitle className="break-all">{domain?.hostname ?? 'Add custom domain'}</DialogTitle>
            <DialogDescription className="mt-2 text-body leading-relaxed">
              {showHostnameForm
                ? 'Use a subdomain you own, such as app.example.com. BoxLite manages HTTPS.'
                : 'Manage DNS and HTTPS for this domain.'}
            </DialogDescription>
          </FormDialogHeader>
          <FormDialogBody className="space-y-5">
            {showHostnameForm ? (
              <form
                id="custom-domain-create"
                className="space-y-4"
                onSubmit={(event) => {
                  event.preventDefault()
                  if (canSubmitHostname && formHostname.trim() && !busy && !deleting) {
                    if (domain) run('prepare')
                    else create.mutate()
                  }
                }}
              >
                <label className="block text-meta font-medium" htmlFor="custom-hostname">
                  Hostname
                </label>
                <Input
                  id="custom-hostname"
                  aria-label="Custom hostname"
                  className="font-mono"
                  value={formHostname}
                  disabled={busy || !!domain}
                  maxLength={221}
                  placeholder="app.example.com"
                  onChange={(event) => setHostname(event.target.value)}
                />
                {!canSubmitHostname && (
                  <p role="status" className="text-warning">
                    {atCapacity
                      ? 'Custom domain limit reached.'
                      : data?.subscription === 'unavailable'
                        ? ERRORS.subscription_not_ready
                        : 'Custom domains require a Team or higher plan and an enabled deployment.'}
                  </p>
                )}
                {!domain && create.isError && (
                  <p role="alert" className="text-destructive">
                    {create.error.message}
                  </p>
                )}
                {domain?.errorCode && domain.errorCode !== 'dns_configuration_pending' && !busy && (
                  <p role="alert" className="text-muted-foreground">
                    {ERRORS[domain.errorCode] ?? 'Could not get DNS configuration. Please try again.'}
                  </p>
                )}
              </form>
            ) : (
              <>
                <div className="space-y-2" role="status">
                  <DomainStatus domain={domain} active={data?.subscription === 'active'} />
                  <p className="leading-relaxed text-muted-foreground">
                    {domain.phase === 'superseded'
                      ? 'A newer verified application owns this hostname. This configuration is no longer valid.'
                      : domain.ready
                        ? 'HTTPS is ready.'
                        : !domain.confirmed
                          ? 'Add all three records below, then click Configured, verify.'
                          : canRetryHttps
                            ? 'DNS verification passed. HTTPS setup needs attention.'
                            : domain.submissionStatus === 'accepted'
                              ? 'DNS verification passed. HTTPS is being enabled. You can leave this page and return later.'
                              : domain.submissionStatus === 'unknown'
                                ? 'Confirming whether the certificate request was accepted. Do not create another configuration.'
                                : 'DNS verification passed, but the certificate request has not been submitted.'}
                  </p>
                  {!domain.ready && domain.phase !== 'superseded' && (
                    <p className="text-meta text-muted-foreground">DNS propagation and HTTPS setup can take time.</p>
                  )}
                </div>
                {domain.errorCode && domain.phase !== 'superseded' && (
                  <p role="alert" className="border-l-2 border-warning pl-3 leading-relaxed">
                    {ERRORS[domain.errorCode] ??
                      `Setup needs attention: ${domain.errorCode}. Retry or contact support.`}
                    {canRetryHttps && (
                      <span className="mt-2 block">
                        If retrying does not help, contact{' '}
                        <a href="mailto:support@boxlite.ai" className="underline underline-offset-4">
                          support@boxlite.ai
                        </a>
                        .
                      </span>
                    )}
                  </p>
                )}
                {domain.dnsRecords.length > 0 && (
                  <details key={domain.id} open={!domain.ready && domain.phase !== 'superseded'} className="group">
                    <summary className="cursor-pointer text-meta font-medium focus-visible:outline focus-visible:outline-2 focus-visible:outline-brand">
                      DNS records{' '}
                      <span className="font-normal text-muted-foreground">
                        · Keep these for verification and renewal
                      </span>
                    </summary>
                    <div className="mt-3 divide-y divide-border border border-border">
                      {domain.dnsRecords.map((record) => {
                        const kind =
                          record.type === 'TXT'
                            ? 'ownership'
                            : record.name === domain.hostname
                              ? 'traffic'
                              : 'certificate'
                        const label =
                          kind === 'ownership'
                            ? 'Domain ownership'
                            : kind === 'traffic'
                              ? 'Traffic routing'
                              : 'Certificate authorization'
                        const check = domain.dnsChecks?.find((value) => value.record === kind)
                        return (
                          <div key={record.name} className="space-y-2 px-4 py-3">
                            <div className="flex flex-wrap items-center justify-between gap-2 text-meta">
                              <span className="font-medium">{label}</span>
                              <span className="font-mono text-muted-foreground">{record.type}</span>
                            </div>
                            {(['name', 'value'] as const).map((field) => (
                              <div key={field} className="grid grid-cols-[40px_minmax(0,1fr)_28px] items-start gap-2">
                                <span className="pt-1 text-meta text-muted-foreground">
                                  {field === 'name' ? 'Name' : 'Value'}
                                </span>
                                <code className="break-all pt-1 font-mono text-meta leading-relaxed select-text">
                                  {record[field]}
                                </code>
                                <AsciiButton
                                  size="icon"
                                  aria-label={`Copy ${field} for ${label}`}
                                  title={`Copy ${field}`}
                                  onClick={() => void copyRecord(record[field], `DNS ${field}`)}
                                >
                                  <Copy className="size-3.5" />
                                </AsciiButton>
                              </div>
                            ))}
                            {check && (
                              <p
                                role={check.status === 'passed' ? 'status' : 'alert'}
                                className={`text-meta ${check.status === 'passed' ? 'text-muted-foreground' : 'text-warning'}`}
                              >
                                {check.status === 'passed'
                                  ? 'Verified'
                                  : (ERRORS[check.errorCode ?? ''] ?? 'Could not verify this record.')}
                              </p>
                            )}
                          </div>
                        )
                      })}
                    </div>
                  </details>
                )}
                <details className="text-meta text-muted-foreground">
                  <summary className="cursor-pointer text-foreground focus-visible:outline focus-visible:outline-2 focus-visible:outline-brand">
                    DNS help and timing
                  </summary>
                  <div className="mt-3 space-y-3 leading-relaxed">
                    <p>
                      Use DNS-only mode for both CNAME records (gray cloud in Cloudflare) and remove conflicting
                      records. For certificate authorization, copy its exact name, including the _acme-challenge prefix;
                      do not replace the traffic CNAME.
                    </p>
                    <p>
                      If your DNS provider adds the zone suffix automatically, enter only the relative name and check
                      the resulting full name.
                    </p>
                    <p>DNS changes can take minutes to hours.</p>
                    {domain.certificateObservedAt && (
                      <p className="break-words">
                        Certificate: {domain.certificateState ?? 'unknown'} · Observed: {domain.certificateObservedAt} ·
                        Expires: {domain.certificateExpiresAt ?? 'unknown'}
                      </p>
                    )}
                  </div>
                </details>
              </>
            )}
            {domain && deleting === domain.id && (
              <p role="alert" className="border-l-2 border-destructive pl-3 leading-relaxed">
                Delete {domain.hostname}? Access stops and ownership is released. Remove its DNS records afterward.
              </p>
            )}
            {action.isError && (
              <p role="alert" className="text-destructive">
                {action.variables?.type === 'retry'
                  ? 'Could not retry HTTPS setup. Please try again or contact support@boxlite.ai.'
                  : action.error.message}
              </p>
            )}
          </FormDialogBody>
          <FormDialogFooter className="flex-wrap">
            {domain && deleting === domain.id ? (
              <>
                <AsciiButton disabled={busy} onClick={() => setDeleting(null)}>
                  Keep domain
                </AsciiButton>
                <AsciiButton variant="dangerSolid" disabled={busy || !canRemove} onClick={() => run('delete')}>
                  Confirm deletion
                </AsciiButton>
              </>
            ) : showHostnameForm ? (
              <>
                {domain && (
                  <AsciiButton
                    variant="danger"
                    aria-label="Delete configuration"
                    disabled={busy || !canRemove}
                    onClick={() => setDeleting(domain.id)}
                  >
                    Delete
                  </AsciiButton>
                )}
                <AsciiButton disabled={busy} onClick={() => setOpen(false)}>
                  Cancel
                </AsciiButton>
                <AsciiButton
                  variant="primary"
                  type="submit"
                  data-console-action="create_custom_domain"
                  form="custom-domain-create"
                  disabled={!canSubmitHostname || !formHostname.trim() || busy}
                >
                  {busy ? 'Getting DNS configuration…' : 'Get DNS configuration'}
                </AsciiButton>
              </>
            ) : (
              <>
                <AsciiButton
                  variant="danger"
                  aria-label="Delete configuration"
                  disabled={busy || !canRemove}
                  onClick={() => setDeleting(domain.id)}
                >
                  Delete
                </AsciiButton>
                <div className="flex-1" />
                {canRetryHttps ? (
                  <AsciiButton variant="primary" disabled={!canSetup || busy} onClick={() => run('retry')}>
                    {action.isPending && action.variables?.type === 'retry' ? 'Retrying…' : 'Retry'}
                  </AsciiButton>
                ) : (
                  !domain.confirmed &&
                  domain.phase !== 'superseded' && (
                    <AsciiButton
                      variant="primary"
                      disabled={!canSetup || busy}
                      data-console-action="verify_custom_domain"
                      onClick={() => run('verify')}
                    >
                      {action.isPending
                        ? action.variables?.type === 'verify'
                          ? 'Verifying DNS, please wait…'
                          : 'Checking progress…'
                        : 'Configured, verify'}
                    </AsciiButton>
                  )
                )}
              </>
            )}
          </FormDialogFooter>
        </FormDialogContent>
      </Dialog>
    </section>
  )
}
