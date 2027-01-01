/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import React, { useEffect, useState } from 'react'
import { useIsMutating, useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { DomainTable, DomainRow } from '@/components/DomainTable'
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
import { UnconfirmedDomainUpdate, type CustomDomain, type CustomDomainList, type HeldDomain } from '@/api/domain-types'

// Keep the guard across dialog and tab changes. A successful list read replaces it.
type DomainSnapshot = CustomDomainList & { needsCheck?: boolean }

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
  const [detailsOpen, setDetailsOpen] = useState(false)
  const [hostname, setHostname] = useState('')
  const [selected, setSelected] = useState<string | null>(null)
  const [deleting, setDeleting] = useState<string | null>(null)
  const [preparing, setPreparing] = useState<{ id: string; organizationId: string } | null>(null)
  const pendingMutations = useIsMutating({ mutationKey: key })
  const canRefreshStatus = (data: DomainSnapshot | undefined) =>
    pendingMutations === 0 &&
    !!data?.enabled &&
    !data.needsCheck &&
    data.domains.some(
      (item) =>
        !item.ready && item.phase !== 'superseded' && (!detailsOpen || (item.id === selected && item.confirmed)),
    )
  const query = useQuery<DomainSnapshot>({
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
  const onWriteError = async (error: Error) => {
    setPreparing(null)
    if (error instanceof UnconfirmedDomainUpdate) {
      // Returning to this tab can start a list read before the write settles.
      await client.cancelQueries({ queryKey: key })
      client.setQueryData<DomainSnapshot>(key, (current) => current && { ...current, needsCheck: true })
    }
  }
  const create = useMutation({
    mutationKey: key,
    onMutate: () => client.cancelQueries({ queryKey: key }),
    mutationFn: () => api.createCustomDomain(organizationId, hostname),
    onError: onWriteError,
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
        client.setQueryData<CustomDomainList>(key, (current) =>
          current ? { ...current, domains: current.domains.filter((row) => row.id !== operation.id) } : current,
        )
        setDetailsOpen(false)
        setSelected(null)
        setDeleting(null)
      }
      await refresh()
    },
    onError: onWriteError,
    onSettled: (_result, error, operation, interruptedRefresh) => {
      if (error instanceof UnconfirmedDomainUpdate) return
      // Setup can interrupt the post-create quota read. Successful deletion already refreshes both lists.
      if (interruptedRefresh && (operation.type !== 'delete' || error)) {
        void client.invalidateQueries({ queryKey: key })
      }
    },
  })
  const data = query.data
  const needsCheck = data?.needsCheck
  const checkStatus = async () => {
    const result = await query.refetch()
    if (!result.isSuccess) return
    const submittedHostname = hostname.trim().toLowerCase().replace(/\.$/, '')
    const current = result.data.domains.find((item) =>
      selected ? item.id === selected : item.phase !== 'superseded' && item.hostname === submittedHostname,
    )
    create.reset()
    action.reset()
    setDeleting(null)
    setSelected(current?.id ?? null)
    if (selected && !current) setDetailsOpen(false)
    void client.invalidateQueries({ queryKey: queryKeys.domains.list(organizationId) })
  }
  // Background polling retries silently. A failed read after a write leaves the quota unconfirmed.
  const refreshFailed = query.isRefetchError && client.getQueryState(key)?.isInvalidated
  const atCapacity = data?.subscription === 'active' && data.remaining === 0
  const canSetup = canManage && data?.enabled && data.subscription !== 'required' && !needsCheck
  // The first list refresh can lag behind the new draft shown in the DNS dialog.
  const domain =
    data?.domains.find((value) => value.id === selected) ?? (create.data?.id === selected ? create.data : undefined)
  const canSubmitHostname = canSetup && (!!domain || data.remaining > 0)
  const targetFor = (item: CustomDomain) =>
    item.phase === 'superseded' ? null : (held.find((value) => value.hostname === item.hostname)?.target ?? null)
  const canRemove = domain && canDelete(targetFor(domain))
  const confirmingDelete = !!domain && deleting === domain.id
  const replaced = domain?.phase === 'superseded'
  const deleteTitle = replaced ? `Delete replaced configuration for ${domain.hostname}?` : `Delete ${domain?.hostname}?`
  const deleteWarning = replaced
    ? 'Only this replaced configuration will be removed. Keep the current DNS records.'
    : 'Access stops and ownership is released. Remove its DNS records afterward.'
  const waitingForRecords =
    !!domain &&
    preparing?.organizationId === organizationId &&
    preparing.id === domain.id &&
    needsDnsPreparation(domain)
  useEffect(() => {
    if (!waitingForRecords || !detailsOpen || !canSetup || !domain || action.isPending || create.isPending) return
    const timer = window.setTimeout(
      () => action.mutate({ type: 'prepare', id: domain.id }),
      Math.max(3, domain.retryAfter || 3) * 1000,
    )
    return () => window.clearTimeout(timer)
  }, [waitingForRecords, detailsOpen, canSetup, domain, action.isPending, create.isPending, action.mutate])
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
          setDetailsOpen(false)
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
  const recovery = needsCheck && (
    <div role="alert" className="flex flex-wrap items-center gap-3 text-destructive-foreground">
      {query.isRefetchError ? 'Could not check domain status.' : 'Could not confirm the domain update.'}
      <AsciiButton variant="primary" disabled={query.isFetching} onClick={() => void checkStatus()}>
        Check status
      </AsciiButton>
    </div>
  )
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
          disabled={atCapacity || needsCheck}
          variant="primary"
          className="h-11 sm:h-9"
          onClick={() => {
            setSelected(null)
            setHostname('')
            create.reset()
            action.reset()
            setDeleting(null)
            setDetailsOpen(true)
          }}
        >
          <Plus className="size-3.5" /> Add custom domain
        </AsciiButton>
      </div>
      {!detailsOpen && !confirmingDelete && recovery}
      {query.isPending && (
        <p role="status" className="py-10 text-muted-foreground">
          Loading custom domains…
        </p>
      )}
      {query.isError && (!data || refreshFailed) && (
        <div role="alert" className="flex items-center gap-3 py-6 text-destructive-foreground">
          {data ? 'Unable to refresh custom domains. Showing the last known quota.' : 'Unable to load custom domains.'}
          <AsciiButton disabled={query.isFetching} onClick={() => void query.refetch()}>
            Retry
          </AsciiButton>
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
          <DomainTable>
            {data.domains.map((item) => {
              const target = targetFor(item)
              return (
                <DomainRow
                  key={item.id}
                  hostname={item.hostname}
                  target={target}
                  replaced={item.phase === 'superseded'}
                  onDelete={
                    !needsCheck && canDelete(target)
                      ? () => {
                          action.reset()
                          setSelected(item.id)
                          setDeleting(item.id)
                        }
                      : undefined
                  }
                >
                  <button
                    type="button"
                    aria-label={`Manage ${item.hostname}`}
                    disabled={needsCheck}
                    className="flex w-full min-w-0 items-center gap-3 text-left hover:text-brand focus-visible:outline focus-visible:outline-2 focus-visible:outline-brand"
                    onClick={() => {
                      setSelected(item.id)
                      action.reset()
                      setDeleting(null)
                      setDetailsOpen(true)
                      if (item.confirmed && !item.ready && item.phase !== 'superseded') void query.refetch()
                    }}
                  >
                    <ResourceIdentity icon={<DomainResourceIcon bound={Boolean(target)} />}>
                      <span className="resource-name font-semibold" title={item.hostname}>
                        <TechnicalText value={item.hostname} kind="hostname" />
                      </span>
                    </ResourceIdentity>
                  </button>
                </DomainRow>
              )
            })}
          </DomainTable>
        </div>
      )}
      <Dialog
        open={detailsOpen || confirmingDelete}
        onOpenChange={(next) => {
          if (!busy) {
            setDetailsOpen(next)
            if (!next) setDeleting(null)
          }
        }}
      >
        <FormDialogContent
          className={!detailsOpen || showHostnameForm ? 'sm:max-w-[480px]' : 'sm:max-w-[680px]'}
          showCloseButton={!busy}
        >
          <FormDialogHeader>
            <DialogTitle className="break-all">
              {!detailsOpen && confirmingDelete ? deleteTitle : (domain?.hostname ?? 'Add custom domain')}
            </DialogTitle>
            <DialogDescription className="mt-2 text-body leading-relaxed">
              {!detailsOpen
                ? deleteWarning
                : showHostnameForm
                  ? 'Use a subdomain you own, such as app.example.com. BoxLite manages HTTPS.'
                  : 'Manage DNS and HTTPS for this domain.'}
            </DialogDescription>
          </FormDialogHeader>
          <FormDialogBody className="space-y-5" hidden={!detailsOpen && !action.isError}>
            {!detailsOpen ? null : showHostnameForm ? (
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
                  disabled={busy || !!domain || needsCheck}
                  maxLength={221}
                  placeholder="app.example.com"
                  onChange={(event) => setHostname(event.target.value)}
                />
                {!canSubmitHostname && !needsCheck && (
                  <p role="status" className="text-warning">
                    {atCapacity
                      ? 'Custom domain limit reached.'
                      : data?.subscription === 'unavailable'
                        ? ERRORS.subscription_not_ready
                        : 'Custom domains require a Team or higher plan and an enabled deployment.'}
                  </p>
                )}
                {!domain && create.isError && !needsCheck && (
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
            {detailsOpen && confirmingDelete && (
              <p role="alert" className="border-l-2 border-destructive pl-3 leading-relaxed">
                {deleteTitle} {deleteWarning}
              </p>
            )}
            {action.isError && !needsCheck && (
              <p role="alert" className="text-destructive">
                {action.variables?.type === 'retry'
                  ? 'Could not retry HTTPS setup. Please try again or contact support@boxlite.ai.'
                  : action.error.message}
              </p>
            )}
          </FormDialogBody>
          <FormDialogFooter className="flex-wrap">
            {needsCheck ? (
              recovery
            ) : confirmingDelete ? (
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
                <AsciiButton disabled={busy} onClick={() => setDetailsOpen(false)}>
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
