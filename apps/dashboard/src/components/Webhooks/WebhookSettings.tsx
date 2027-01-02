/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { BoxliteError } from '@/api/errors'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Trash2 } from '@/components/ui/icon'
import { Input } from '@/components/ui/input'
import { Spinner } from '@/components/ui/spinner'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { useApi } from '@/hooks/useApi'
import { useRetryAfter } from '@/hooks/useRetryAfter'
import type { WebhookCallbackTest } from '@boxlite-ai/api-client'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { isAxiosError } from 'axios'
import { useEffect, useState } from 'react'
import { toast } from 'sonner'
import { useCopyToClipboard } from 'usehooks-ts'
import { RecentMessages } from './RecentMessages'

function accessError(error: unknown) {
  if (error instanceof BoxliteError) {
    if (error.statusCode === 403) return 'You no longer have access to manage webhooks.'
    if (error.code === 'webhooks_disabled') return 'Webhooks are disabled on this deployment.'
  }
}

const pollInterval = 1500
const testTimeout = 30_000

function useDeliveryStatus(organizationId: string, test?: WebhookCallbackTest) {
  const { webhooksApi } = useApi()
  const client = useQueryClient()
  const testId = test?.testId ?? ''
  const [expiredTestId, setExpiredTestId] = useState<string>()
  const expired = testId === expiredTestId
  const result = useQuery({
    queryKey: queryKeys.webhooks.test(organizationId, testId),
    queryFn: async ({ signal }) =>
      (await webhooksApi.getWebhookCallbackTest(organizationId, testId, undefined, { signal, timeout: testTimeout }))
        .data,
    enabled: !!test && !expired,
    initialData: test,
    placeholderData: undefined,
    staleTime: Infinity,
    retry: (failures, error) => {
      if (expired || accessError(error)) return false
      const status = error instanceof BoxliteError ? error.statusCode : undefined
      return status === 503 || (failures < 3 && (!status || status === 408 || status >= 500))
    },
    retryDelay: pollInterval,
    refetchInterval: ({ state }) =>
      state.fetchStatus === 'idle' && !state.error && state.data?.status === 'pending' ? pollInterval : false,
    refetchOnReconnect: false,
    refetchOnWindowFocus: false,
    gcTime: 0,
  })
  const pending = result.data?.status === 'pending' && !result.isError

  useEffect(() => {
    if (!testId || !pending || expired) return
    const timer = setTimeout(() => {
      setExpiredTestId(testId)
      void client.cancelQueries({ queryKey: queryKeys.webhooks.test(organizationId, testId) })
    }, testTimeout)
    return () => clearTimeout(timer)
  }, [client, organizationId, testId, pending, expired])

  return {
    checking: result.isFetching || (pending && !expired),
    data: result.data,
    error: result.error,
    refetch: result.refetch,
  }
}

function DeliveryResult({ data, error, refetch }: ReturnType<typeof useDeliveryStatus>) {
  const access = accessError(error)
  if (access) return <p role="alert">{access}</p>
  if (error instanceof BoxliteError && error.statusCode === 404)
    return <p role="alert">This test is no longer available.</p>
  if (error || !data || data.status === 'pending')
    return (
      <p role="alert" className="flex flex-wrap items-center gap-2">
        {error ? 'Failed to check delivery status.' : 'Delivery confirmation timed out.'}
        <Button type="button" variant="outline" size="sm" onClick={() => void refetch()}>
          Check again
        </Button>
      </p>
    )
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
  const { waiting, run: runTest } = useRetryAfter('webhook-test', organizationId)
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
  const url = draft ?? data?.url ?? ''
  const dirty = url.trim() !== (data?.url ?? '')
  const active = data?.status === 'active'
  const pending = data?.status === 'pending'
  const disabled = Boolean(busy) || pending
  const delivery = active && !dirty && test?.revision === revision ? test?.result : undefined
  const result = useDeliveryStatus(organizationId, delivery)
  const testing = busy === 'test' || result.checking
  const completedTestId = !testing ? delivery?.testId : undefined
  useEffect(() => {
    if (completedTestId)
      void client.invalidateQueries({ queryKey: queryKeys.webhooks.messages(organizationId, revision) })
  }, [client, completedTestId, organizationId, revision])

  const access = denied || accessError(query.error)
  if (access)
    return (
      <p role="alert" className="text-meta text-muted-foreground">
        {access}
      </p>
    )

  async function run(action: 'save' | 'test' | 'secret' | 'remove') {
    if (action === 'test' && waiting) return
    setError('')
    setBusy(action)
    try {
      if (action === 'secret') {
        setRevealed({ revision, key: (await webhooksApi.getWebhookSigningSecret(organizationId)).data.key })
        return
      }
      setTest(undefined)
      if (action === 'test') {
        const response = await runTest(() =>
          webhooksApi.testWebhookCallback(organizationId, undefined, { timeout: testTimeout }),
        )
        setTest({ revision, result: response.data })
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
      else if (action === 'test' && e instanceof BoxliteError && e.statusCode === 429) return
      else if (e instanceof BoxliteError && e.statusCode === 409) {
        setError('The callback changed or is busy. Check the saved address and try again.')
        void query.refetch()
      } else if (action === 'test') {
        const cause = e instanceof BoxliteError ? e.cause : e
        setError(
          isAxiosError(cause) && cause.code === 'ECONNABORTED' ? 'Test request timed out.' : 'Failed to send test.',
        )
      } else setError('Could not complete the webhook request. Please try again.')
    } finally {
      setBusy('')
    }
  }

  return (
    <section aria-labelledby="webhook" className="space-y-4 rounded-surface border border-border p-4 text-body sm:p-5">
      <div className="space-y-1">
        <div className="flex flex-wrap items-center gap-2">
          <h2 id="webhook" className="text-em font-semibold">
            Callback URL
          </h2>
          {active &&
            !query.isError &&
            (dirty ? <Badge variant="outline">Unsaved changes</Badge> : <Badge variant="info">Configured</Badge>)}
        </div>
        <p className="text-muted-foreground">
          Receive Box and Volume events at one public HTTPS address.{' '}
          {active && !query.isError && (dirty ? 'Save changes before testing.' : 'Test sends a signed ping.')}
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
            <Input
              id="webhook-url"
              aria-labelledby="webhook"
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
            {active && !dirty && waiting && <p role="status">Wait before sending another test.</p>}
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
                <div className="flex min-w-0 items-center gap-2">
                  <Button
                    type="button"
                    variant={dirty ? 'outline' : 'default'}
                    disabled={disabled || dirty || testing || waiting}
                    aria-busy={testing}
                    onClick={() => void run('test')}
                  >
                    Test
                  </Button>
                  {testing && <Spinner aria-label="Testing callback" />}
                </div>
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
                <Button
                  type="submit"
                  variant={active && !dirty ? 'outline' : 'default'}
                  disabled={disabled || !url.trim() || (!dirty && data.status !== 'failed')}
                >
                  {busy === 'save' ? 'Saving…' : 'Save'}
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
          {delivery && !testing && <DeliveryResult {...result} />}
          {active && !dirty && (
            <div className="flex flex-wrap items-center gap-2 border-t border-border pt-3">
              <div className="mr-auto min-w-40 flex-1">
                <h3 className="text-em font-semibold">Signing secret</h3>
                <p className="mt-1 text-meta text-muted-foreground">Use this key to verify incoming requests.</p>
              </div>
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
      {active && !dirty && !query.isError && <RecentMessages organizationId={organizationId} revision={revision} />}
    </section>
  )
}
