/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { BoxliteError } from '@/api/errors'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Trash2 } from '@/components/ui/icon'
import { Input } from '@/components/ui/input'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { useApi } from '@/hooks/useApi'
import type { WebhookCallbackTest } from '@boxlite-ai/api-client'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { useState } from 'react'
import { toast } from 'sonner'
import { useCopyToClipboard } from 'usehooks-ts'

function accessError(error: unknown) {
  if (error instanceof BoxliteError) {
    if (error.statusCode === 403) return 'You no longer have access to manage webhooks.'
    if (error.code === 'webhooks_disabled') return 'Webhooks are disabled on this deployment.'
  }
}

const pollInterval = 1500

function DeliveryResult({ organizationId, test }: { organizationId: string; test: WebhookCallbackTest }) {
  const { webhooksApi } = useApi()
  const [deadline] = useState(() => Date.now() + 30_000)
  const canPollAfter = (time: number) => time + pollInterval <= deadline
  const result = useQuery({
    queryKey: queryKeys.webhooks.test(organizationId, test.testId),
    queryFn: async ({ signal }) =>
      (await webhooksApi.getWebhookCallbackTest(organizationId, test.testId, undefined, { signal })).data,
    initialData: test,
    refetchOnMount: false,
    refetchOnReconnect: false,
    retry: (failures, error) => {
      if (!canPollAfter(Date.now()) || accessError(error)) return false
      const status = error instanceof BoxliteError ? error.statusCode : undefined
      return status === 503 || (failures < 3 && (!status || status === 408 || status >= 500))
    },
    retryDelay: pollInterval,
    refetchInterval: ({ state }) =>
      state.fetchStatus === 'idle' &&
      !state.error &&
      state.data?.status === 'pending' &&
      canPollAfter(state.dataUpdatedAt)
        ? pollInterval
        : false,
    refetchOnWindowFocus: false,
    gcTime: 0,
  })
  const access = accessError(result.error)
  if (access) return <p role="alert">{access}</p>
  if (result.error instanceof BoxliteError && result.error.statusCode === 404)
    return <p role="alert">This test is no longer available.</p>
  const data = result.data
  if (result.isError || (data.status === 'pending' && !canPollAfter(result.dataUpdatedAt)))
    return (
      <p role={result.isError ? 'alert' : 'status'}>
        {result.isError ? 'Could not check the delivery status.' : 'Still waiting for confirmation.'}{' '}
        <Button variant="outline" size="sm" disabled={result.isFetching} onClick={() => void result.refetch()}>
          Check again
        </Button>
      </p>
    )
  if (data.status === 'pending') return <p role="status">Delivery confirmation pending.</p>
  return (
    <p role="status" className={data.status === 'success' ? 'text-success-foreground' : 'text-destructive'}>
      {data.status === 'success' ? 'Test delivered' : 'Test delivery failed'}
      {data.httpStatus ? ` · HTTP ${data.httpStatus}` : ' · No HTTP response'}
      {data.durationMs != null && ` · ${data.durationMs} ms`}
    </p>
  )
}

export function WebhookSettings({ organizationId }: { organizationId: string }) {
  const { webhooksApi } = useApi()
  const client = useQueryClient()
  const queryKey = queryKeys.webhooks.callback(organizationId)
  const [draft, setDraft] = useState<string>()
  const [test, setTest] = useState<{ revision?: number; result: WebhookCallbackTest }>()
  const [revealed, setRevealed] = useState<{ revision?: number; key: string }>()
  const [confirmRemove, setConfirmRemove] = useState(false)
  const [busy, setBusy] = useState('')
  const [error, setError] = useState('')
  const [denied, setDenied] = useState('')
  const [, copy] = useCopyToClipboard()
  const query = useQuery({
    queryKey,
    queryFn: async ({ signal }) => (await webhooksApi.getWebhookCallback(organizationId, undefined, { signal })).data,
    placeholderData: undefined,
    retry: false,
    gcTime: 0,
    refetchInterval: (q) => (q.state.data?.status === 'pending' ? 5000 : false),
  })
  const data = query.data
  const revision = data?.revision
  const secret = revealed?.revision === revision ? revealed?.key : undefined
  const delivery = test?.revision === revision ? test?.result : undefined
  const url = draft ?? data?.url ?? ''
  const dirty = url.trim() !== (data?.url ?? '')
  const active = data?.status === 'active'
  const pending = data?.status === 'pending'
  const disabled = Boolean(busy) || pending
  const access = denied || accessError(query.error)
  if (access)
    return (
      <p role="alert" className="text-meta text-muted-foreground">
        {access}
      </p>
    )

  async function run(action: 'save' | 'test' | 'secret' | 'remove') {
    setError('')
    setBusy(action)
    try {
      if (action === 'secret') {
        setRevealed({ revision, key: (await webhooksApi.getWebhookSigningSecret(organizationId)).data.key })
        return
      }
      setTest(undefined)
      if (action === 'test') {
        setTest({ revision, result: (await webhooksApi.testWebhookCallback(organizationId)).data })
        return
      }
      setRevealed(undefined)
      setConfirmRemove(false)
      await client.cancelQueries({ queryKey })
      if (action === 'remove') {
        await webhooksApi.deleteWebhookCallback(organizationId)
        client.setQueryData(queryKey, { status: 'unconfigured', url: null })
      } else {
        const saved = await webhooksApi.saveWebhookCallback(organizationId, { url: url.trim() })
        client.setQueryData(queryKey, saved.data)
      }
      setDraft(undefined)
    } catch (e) {
      const reason = accessError(e)
      if (reason) setDenied(reason)
      else if (e instanceof BoxliteError && e.statusCode === 400)
        setError('Enter a public HTTPS URL without credentials or a fragment.')
      else if (e instanceof BoxliteError && e.statusCode === 429) setError('Wait a few seconds before testing again.')
      else if (e instanceof BoxliteError && e.statusCode === 409) {
        setError('The callback changed or is busy. Check the saved address and try again.')
        void query.refetch()
      } else setError('Could not complete the webhook request. Please try again.')
    } finally {
      setBusy('')
    }
  }

  return (
    <section aria-labelledby="webhook" className="space-y-4 rounded-surface border border-border p-5 text-body">
      <div>
        <h2 id="webhook" className="text-em font-semibold">
          Webhook
        </h2>
        <p className="mt-1 text-muted-foreground">
          Receive Box and Volume events for this organization at one HTTPS URL.
        </p>
      </div>
      {query.isError ? (
        <div role="alert">
          Could not load the callback.{' '}
          <Button variant="outline" size="sm" onClick={() => void query.refetch()}>
            Retry
          </Button>
        </div>
      ) : !data ? (
        <p role="status">Loading callback…</p>
      ) : data.status === 'conflict' ? (
        <p role="alert">
          Existing webhook subscriptions need review. Contact support to manage one callback. Delivery has not been
          changed.
        </p>
      ) : (
        <>
          <form
            className="space-y-3"
            onSubmit={(event) => {
              event.preventDefault()
              if (!disabled && url.trim() && (dirty || data.status === 'failed')) void run('save')
            }}
          >
            <div className="flex items-center justify-between">
              <label className="text-em" htmlFor="webhook-url">
                Callback URL
              </label>
              {active &&
                (dirty ? <Badge variant="outline">Unsaved changes</Badge> : <Badge variant="success">Active</Badge>)}
            </div>
            <Input
              id="webhook-url"
              type="url"
              placeholder="https://example.com/webhooks/boxlite"
              autoComplete="off"
              spellCheck={false}
              maxLength={2048}
              required
              className="ph-no-capture font-mono"
              value={url}
              disabled={disabled}
              onChange={(event) => {
                setDraft(event.target.value)
                setError('')
                setConfirmRemove(false)
                setTest(undefined)
                setRevealed(undefined)
              }}
            />
            {pending && <p role="status">Syncing callback. Updates will retry automatically.</p>}
            {data.status === 'failed' && (
              <p role="alert" className="text-destructive">
                {data.lastErrorCode === 'webhook_changed'
                  ? 'The subscription changed outside BoxLite. Save to restore this URL, then check the signing secret.'
                  : 'Could not sync this URL. Check the address and save again.'}
              </p>
            )}
            {data.appliedUrl && (
              <p className="ph-no-capture break-all text-muted-foreground">
                Last confirmed address <span className="font-mono">{data.appliedUrl}</span>
              </p>
            )}
            <div className="flex flex-wrap items-center gap-2">
              {active && (
                <Button type="button" variant="outline" disabled={disabled || dirty} onClick={() => void run('test')}>
                  {busy === 'test' ? 'Sending…' : 'Send test'}
                </Button>
              )}
              <div className="ml-auto flex items-center gap-2">
                {data.status !== 'unconfigured' && (
                  <Button
                    type="button"
                    variant="danger"
                    size="icon"
                    aria-label="Remove callback"
                    title="Remove callback"
                    aria-expanded={confirmRemove}
                    disabled={disabled || dirty}
                    onClick={() => setConfirmRemove(!confirmRemove)}
                  >
                    <Trash2 aria-hidden="true" />
                  </Button>
                )}
                <Button type="submit" disabled={disabled || !url.trim() || (!dirty && data.status !== 'failed')}>
                  {busy === 'save' ? 'Saving…' : data.status === 'unconfigured' ? 'Save' : 'Save changes'}
                </Button>
              </div>
            </div>
          </form>
          {confirmRemove && data.status !== 'unconfigured' && (
            <div className="flex flex-wrap items-center justify-end gap-2">
              <span>Stop delivery and remove this callback?</span>
              <Button size="sm" variant="destructive" disabled={disabled} onClick={() => void run('remove')}>
                Confirm removal
              </Button>
              <Button size="sm" variant="ghost" onClick={() => setConfirmRemove(false)}>
                Cancel
              </Button>
            </div>
          )}
          {delivery && !dirty && active && (
            <DeliveryResult key={delivery.testId} organizationId={organizationId} test={delivery} />
          )}
          {active && !dirty && (
            <div className="flex flex-wrap items-center gap-2 border-t border-border pt-3">
              <span className="mr-auto text-em">Signing secret</span>
              {secret && (
                <>
                  <Input aria-label="Signing secret" className="ph-no-capture font-mono" value={secret} readOnly />
                  <Button
                    size="sm"
                    variant="outline"
                    onClick={async () => {
                      if (await copy(secret)) toast.success('Copied to clipboard')
                      else toast.error('Could not copy signing secret')
                    }}
                  >
                    Copy
                  </Button>
                </>
              )}
              <Button
                size="sm"
                variant="outline"
                disabled={disabled}
                onClick={() => (secret ? setRevealed(undefined) : void run('secret'))}
              >
                {secret ? 'Hide' : 'Show'}
              </Button>
            </div>
          )}
        </>
      )}
      {error && (
        <p role="alert" className="text-destructive">
          {error}
        </p>
      )}
    </section>
  )
}
