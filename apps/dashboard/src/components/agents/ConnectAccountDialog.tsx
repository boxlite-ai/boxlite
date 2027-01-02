// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { useEffect, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { AgentAccount, ClaudeAttempt, KeyScope } from '@/api/agents'
import { Button } from '@/components/ui/button'
import { Dialog, DialogContent, DialogDescription, DialogTitle } from '@/components/ui/dialog'
import { Check, Copy, KeyRound } from '@/components/ui/icon'
import { Input } from '@/components/ui/input'
import { agentKeys, useAgentAccounts, useAgentsApi } from '@/hooks/useAgents'
import { type KeyForm, problem, provider } from './catalog'

// These dialogs open from several controls and have no single Radix trigger.
export function useAccountDialogFocus() {
  const trigger = useRef<HTMLElement | null>(null)
  const page = useRef<Element | null>(null)
  const focus = {
    onOpenAutoFocus() {
      const active = document.activeElement
      trigger.current = active instanceof HTMLElement ? active : null
      page.current = active?.closest('main') ?? null
    },
    onCloseAutoFocus(event: Event) {
      event.preventDefault()
      const button = trigger.current
      if (button?.isConnected && !button.matches(':disabled')) button.focus()
      else page.current?.querySelector<HTMLElement>('h1[tabindex], a[href], button:enabled')?.focus()
    },
  }
  return {
    focus,
    forgetTrigger() {
      trigger.current = null
    },
  }
}

function DeviceCode({ id, connected }: { id: string; connected: () => void }) {
  const { api, org } = useAgentsApi()
  const { short } = provider(id)
  const client = useQueryClient()
  const [copied, setCopied] = useState<string>()
  // Each opening asks for its own code, so nothing is cached.
  const device = useQuery({
    queryKey: ['agent-account-code', org, id],
    queryFn: async () => {
      const made = await api.connect(id)
      // A list on its way would still be about an earlier code.
      await client.cancelQueries({ queryKey: agentKeys.accounts(org) })
      return made
    },
    gcTime: 0,
    staleTime: Infinity,
    retry: false,
    refetchOnWindowFocus: false,
  })
  const accounts = useAgentAccounts(device.isSuccess ? 1500 : undefined)
  const account = accounts.data?.items.find((account) => !account.id && account.provider === id)
  const done = account?.status === 'connected'
  // A list from before this code is about an earlier one.
  const refused = accounts.dataUpdatedAt > device.dataUpdatedAt ? account?.sign_in_error : undefined
  const finish = useRef(connected)
  finish.current = connected
  useEffect(() => {
    if (device.isSuccess && done) finish.current()
  }, [device.isSuccess, done])

  if (device.isError || (refused && !device.isFetching))
    return (
      <div role="alert" className="grid justify-items-start gap-3 text-body">
        <p className="text-destructive-foreground">{device.isError ? problem(device.error) : refused}</p>
        <Button size="sm" variant="outline" onClick={() => device.refetch()}>
          Try again
        </Button>
      </div>
    )
  if (!device.data || device.isFetching)
    return (
      <p role="status" className="text-body text-muted-foreground">
        Preparing sign-in…
      </p>
    )
  const { code, url } = device.data
  return (
    <>
      {code ? (
        <ol className="grid list-decimal gap-4 pl-5 text-body">
          <li>
            Copy this code
            <span className="mt-1.5 flex items-center gap-2 rounded-control bg-muted py-2 pl-4 pr-2">
              <code
                className="min-w-0 flex-1 font-mono text-section tracking-wide [overflow-wrap:anywhere] sm:text-page"
                aria-label="One-time code"
              >
                {code}
              </code>
              <Button
                size="icon-sm"
                variant="quiet"
                aria-label={copied === code ? 'Copied' : 'Copy code'}
                onClick={async () => {
                  await navigator.clipboard.writeText(code)
                  setCopied(code)
                }}
              >
                {copied === code ? <Check /> : <Copy />}
              </Button>
            </span>
          </li>
          <li>
            Open {short}, enter the code and approve. The code works for 15 minutes.
            <span className="mt-1 block text-meta text-muted-foreground">
              Never enter a code that someone sent you. If {short} refuses this one, allow device codes under Settings →
              Security there.
            </span>
          </li>
        </ol>
      ) : (
        <p className="text-body">Open {short} and approve.</p>
      )}
      <div className="mt-2 flex flex-wrap items-center gap-3">
        <Button asChild>
          <a href={url} target="_blank" rel="noreferrer">
            Open {short}
          </a>
        </Button>
        <span role="status" className="text-meta text-muted-foreground">
          Waiting for your approval…
        </span>
      </div>
    </>
  )
}

type Named = { account?: AgentAccount; canManage: boolean }
const selectClass =
  'h-9 w-full min-w-0 rounded-control border border-border bg-background px-2 text-body focus-visible:outline-ring'
const dialogClass = 'max-h-[calc(100dvh-2rem)] scroll-py-4 overflow-y-auto [overflow-wrap:anywhere] sm:max-w-md'
const titleClass = 'flex items-center gap-2 pr-7'

export function ClaudePlanDialog({
  account: existing,
  plans,
  canManage,
  close,
  connected,
}: Named & { plans: AgentAccount[]; close: () => void; connected?: (id: string) => void }) {
  const { api } = useAgentsApi()
  const cache = useQueryClient()
  const { focus } = useAccountDialogFocus()
  const [account, setAccount] = useState(existing)
  const [keepChats, setKeepChats] = useState(false)
  const [label, setLabel] = useState(account?.label ?? '')
  const [scope, setScope] = useState<KeyScope>(account?.scope ?? 'personal')
  const shared = scope === 'organization'
  const [token, setToken] = useState(false)
  const [preparing, setPreparing] = useState(false)
  const [attempt, setAttempt] = useState<ClaudeAttempt>()
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState('')
  const proof = useRef<HTMLInputElement>(null)
  const stream = useRef<AbortController>(null)
  const submitted = useRef(false)
  useEffect(() => () => stream.current?.abort(), [])
  const connection = {
    id: account?.id,
    label: label.trim(),
    scope,
    ...(account?.id && keepChats && { keep_chats: true }),
  }
  const locked = preparing || !!attempt || saving
  const duplicate =
    !account &&
    !locked &&
    plans.find(
      (plan) => plan.id && plan.provider === 'claude-plan' && plan.scope === scope && plan.label === connection.label,
    )

  const begin = async () => {
    setPreparing(true)
    submitted.current = false
    const controller = new AbortController()
    stream.current = controller
    try {
      await api.connectClaude(connection, controller.signal, (ready) => {
        if (controller.signal.aborted) return
        controller.signal.addEventListener(
          'abort',
          () => {
            if (!submitted.current) void api.cancelClaude(connection, ready.id).catch(() => undefined)
          },
          { once: true },
        )
        setPreparing(false)
        setAttempt(ready)
      })
      if (controller.signal.aborted || submitted.current) return
      setError('Sign-in closed. Start again to get a new code.')
    } catch {
      if (controller.signal.aborted || submitted.current) return
      controller.abort()
      setError('Could not open Claude. Try again or use a setup token.')
    }
    stream.current = null
    setAttempt(undefined)
    setPreparing(false)
  }

  const submit = async () => {
    setError('')
    if (!token && !attempt) return begin()
    const value = proof.current?.value.trim()
    if (!value || !proof.current) return
    proof.current.value = ''
    // Completion owns the result even if the server closes the stream before replying.
    submitted.current = true
    setSaving(true)
    try {
      const { id } = await api.completeClaude(
        connection,
        attempt ? { attempt_id: attempt.id, code: value } : { token: value },
      )
      await cache.invalidateQueries({ queryKey: ['agent-accounts'] })
      void cache.invalidateQueries({ queryKey: ['agent-session-key'] })
      connected?.(id)
      close()
    } catch {
      submitted.current = false
      setAttempt(undefined)
      setError(token ? 'Check the setup token and try again.' : 'Could not connect. Start again with a new code.')
    } finally {
      stream.current?.abort()
      setSaving(false)
    }
  }
  return (
    <Dialog open onOpenChange={(open) => !open && !saving && close()}>
      <DialogContent className={dialogClass} {...focus}>
        <DialogTitle className={titleClass}>
          {account ? 'Renew ' + account.label : 'Connect Claude subscription'}
        </DialogTitle>
        <DialogDescription>
          {shared ? 'Organization members can start agents with this plan.' : 'Only you can select this plan.'} Anyone
          with access to an agent’s Box can spend on its plan.{' '}
          {token ? 'Renew setup tokens manually.' : 'Browser sign-in renews automatically.'}
        </DialogDescription>
        <form
          className="grid gap-4 text-body"
          onSubmit={(event) => {
            event.preventDefault()
            if (!duplicate && !saving && !preparing && connection.label && (!shared || canManage)) void submit()
          }}
        >
          <label className="grid gap-1.5">
            Account name
            <Input
              required
              maxLength={80}
              disabled={locked}
              readOnly={!!account}
              value={label}
              onChange={(event) => setLabel(event.target.value)}
            />
          </label>
          {canManage && !account && (
            <label className="flex min-h-7 items-center gap-2">
              <input
                type="checkbox"
                disabled={locked}
                checked={shared}
                onChange={(event) => setScope(event.target.checked ? 'organization' : 'personal')}
              />
              Share with the organization
            </label>
          )}
          {duplicate && (
            <div className="grid justify-items-start gap-2">
              <p role="status">This name is already in use. Choose another name or renew the existing plan.</p>
              <Button
                type="button"
                variant="outline"
                onClick={() => {
                  setAccount(duplicate)
                  setLabel(connection.label)
                  setToken(false)
                  setError('')
                }}
              >
                Renew {duplicate.label}
              </Button>
            </div>
          )}
          {account && (
            <div>
              <label className="flex min-h-7 items-center gap-2">
                <input
                  type="checkbox"
                  checked={keepChats}
                  disabled={locked}
                  onChange={(event) => setKeepChats(event.target.checked)}
                />
                Keep existing chats on this subscription
              </label>
              <p className="text-meta text-muted-foreground">
                If you keep chats, anyone with access to their Boxes can spend on the replacement plan. Otherwise, start
                new chats after renewal.
              </p>
            </div>
          )}
          {attempt && (
            <div className="grid justify-items-start gap-2">
              <Button asChild variant="outline">
                <a href={attempt.url} target="_blank" rel="noreferrer">
                  Open Claude
                </a>
              </Button>
              <p className="text-meta text-muted-foreground">Approve in the new tab, then paste the code here.</p>
            </div>
          )}
          {!duplicate && (attempt || token) && (
            <label className="grid gap-1.5">
              {token ? 'Setup token' : 'Authorization code'}
              <Input
                ref={proof}
                type="password"
                required
                maxLength={4096}
                disabled={saving}
                autoComplete="off"
                spellCheck={false}
              />
            </label>
          )}
          {error && (
            <p role="alert" className="text-destructive-foreground">
              {error}
            </p>
          )}
          {!duplicate && (
            <div className="flex flex-wrap gap-2">
              <Button type="submit" disabled={preparing || saving || !connection.label || (shared && !canManage)}>
                {saving
                  ? 'Connecting…'
                  : preparing
                    ? 'Preparing…'
                    : attempt || token
                      ? 'Connect'
                      : 'Continue in browser'}
              </Button>
              {!attempt && (
                <Button
                  type="button"
                  variant="quiet"
                  disabled={locked}
                  onClick={() => {
                    setToken(!token)
                    setError('')
                  }}
                >
                  {token ? 'Use browser sign-in' : 'Use a setup token'}
                </Button>
              )}
            </div>
          )}
        </form>
      </DialogContent>
    </Dialog>
  )
}

/** Changing provider mounts a fresh form, so a key cannot be sent to a different provider by accident. */
export function NamedKeyDialog({
  providers,
  account,
  canManage,
  close,
}: Named & { providers: string[]; close: () => void }) {
  const [id, setId] = useState(account?.provider ?? providers[0])
  const { focus } = useAccountDialogFocus()
  const [saving, setSaving] = useState(false)
  const form = provider(id).key
  return (
    <Dialog open onOpenChange={(open) => !open && close()}>
      <DialogContent className={dialogClass} {...focus}>
        <DialogTitle className={titleClass}>
          <KeyRound aria-hidden className="size-5 shrink-0" />
          {account ? 'Replace ' + account.label : 'Add named key'}
        </DialogTitle>
        <DialogDescription>
          {account
            ? 'Use the same provider settings. Agents using this key will use its replacement.'
            : 'Choose this key by name when starting an agent. Teammates with Box access can spend on it.'}
        </DialogDescription>
        <fieldset className="contents" disabled={saving}>
          {!account && (
            <label className="grid grid-cols-1 gap-1.5 text-body">
              Provider
              <select className={selectClass} value={id} onChange={(event) => setId(event.target.value)}>
                {providers.map((item) => (
                  <option key={item} value={item}>
                    {provider(item).name}
                  </option>
                ))}
              </select>
            </label>
          )}
          {form && (
            <KeyFields key={id} id={id} form={form} named={{ account, canManage, setSaving }} connected={close} />
          )}
        </fieldset>
      </DialogContent>
    </Dialog>
  )
}

function KeyFields({
  id,
  form,
  connected,
  named,
}: {
  id: string
  form: KeyForm
  connected: () => void
  named?: Named & { setSaving: (saving: boolean) => void }
}) {
  const { api, org } = useAgentsApi()
  const cache = useQueryClient()
  const { page, label = 'API key', fields = [] } = form
  const [key, setKey] = useState('')
  const [name, setName] = useState(named?.account?.label ?? '')
  const canShare = named?.canManage && id !== 'opencode-go'
  const [shared, setShared] = useState(named?.account?.scope === 'organization')
  const [preferred, setPreferred] = useState(named?.account?.is_default ?? false)
  const [allowed, setAllowed] = useState(named?.account?.allowed_models?.join(', ') ?? '')
  const allowedModels = allowed
    .split(',')
    .map((model) => model.trim())
    .filter(Boolean)
  const [entered, setEntered] = useState<Record<string, string>>({})
  const filled = Object.entries(entered).flatMap(([name, value]) => (value.trim() ? [[name, value.trim()]] : []))
  const values = fields.length ? Object.fromEntries(filled) : undefined
  const save = useMutation({
    mutationFn: () =>
      named
        ? api.addKey({
            id: named.account?.id,
            provider: id,
            label: name.trim(),
            scope: shared ? 'organization' : 'personal',
            key: key.trim(),
            fields: values,
            is_default: preferred,
            allowed_models: allowedModels.length ? allowedModels : undefined,
          })
        : api.connectKey(id, key.trim(), values),
    onMutate: () => named?.setSaving(true),
    onSettled: () => named?.setSaving(false),
    onSuccess: () => cache.invalidateQueries({ queryKey: agentKeys.accounts(org) }),
  })
  const complete =
    !!key.trim() &&
    (!shared || canShare) &&
    (!named || !!name.trim()) &&
    (!allowed.trim() || !!allowedModels.length) &&
    (id !== 'foundry' || [values?.deployments, values?.claude].some((names) => names?.match(/[^,\s]/))) &&
    fields.every(({ name, optional }) => optional || entered[name]?.trim())
  const problemId = save.isError ? 'agent-key-problem' : undefined
  return (
    <form
      className="grid grid-cols-1 gap-4 text-body"
      onChange={() => save.isError && save.reset()}
      onSubmit={(event) => {
        event.preventDefault()
        if (complete && !save.isPending) save.mutate(undefined, { onSuccess: connected })
      }}
    >
      {named && (
        <>
          <label className="grid gap-1.5">
            Key name
            <Input
              required
              maxLength={80}
              readOnly={!!named.account}
              tabIndex={named.account ? -1 : undefined}
              className="read-only:bg-muted read-only:text-muted-foreground"
              value={name}
              onChange={(event) => setName(event.target.value)}
              placeholder="Builds"
            />
          </label>
          {canShare && (
            <label className="flex min-h-6 items-center gap-2">
              <input
                type="checkbox"
                checked={shared}
                disabled={!!named.account}
                onChange={(event) => setShared(event.target.checked)}
              />
              Share with the organization
            </label>
          )}
          {id === 'opencode-go' && <p className="text-meta text-muted-foreground">OpenCode Go keys are personal.</p>}
          <label className="flex min-h-6 items-center gap-2">
            <input type="checkbox" checked={preferred} onChange={(event) => setPreferred(event.target.checked)} />
            {shared ? 'Set as organization default' : 'Set as my default'}
          </label>
          <div className="grid gap-1.5">
            <label htmlFor="agent-allowed-models">Allowed models{!named.account && ' (optional)'}</label>
            <Input
              id="agent-allowed-models"
              readOnly={!!named.account}
              className="read-only:bg-muted read-only:text-muted-foreground"
              placeholder={named.account ? 'All models' : undefined}
              value={allowed}
              onChange={(event) => setAllowed(event.target.value)}
              aria-describedby={named.account ? undefined : 'allowed-help'}
            />
            {!named.account && (
              <span id="allowed-help" className="text-meta text-muted-foreground">
                Separate provider model IDs with commas. Leave blank for all models.
              </span>
            )}
          </div>
        </>
      )}
      {id === 'openai-compatible' && (
        <label className="grid gap-1.5">
          API format
          <select
            className={selectClass}
            disabled={save.isPending}
            value={entered.format ?? ''}
            onChange={(event) => setEntered({ ...entered, format: event.target.value })}
          >
            <option value="">Chat Completions</option>
            <option value="responses">Responses</option>
          </select>
        </label>
      )}
      {fields.map(({ name, label, placeholder, note, optional }) => (
        <div key={name} className="grid gap-1.5">
          <label htmlFor={'agent-key-' + name}>
            {label}
            {optional && <span className="text-muted-foreground"> (optional)</span>}
          </label>
          <Input
            id={'agent-key-' + name}
            disabled={save.isPending}
            autoComplete="off"
            autoCapitalize="none"
            spellCheck={false}
            // Password managers would offer a saved user name here.
            data-1p-ignore
            data-bwignore
            data-lpignore="true"
            value={entered[name] ?? ''}
            placeholder={placeholder}
            aria-required={!optional}
            aria-describedby={[note && `agent-key-${name}-note`, problemId].filter(Boolean).join(' ') || undefined}
            onChange={(event) => {
              setEntered({ ...entered, [name]: event.target.value })
            }}
          />
          {note && (
            <p id={`agent-key-${name}-note`} className="text-meta text-muted-foreground">
              {note}
            </p>
          )}
        </div>
      ))}
      <label className="grid gap-1.5">
        {label}
        <Input
          type="password"
          disabled={save.isPending}
          autoComplete="off"
          value={key}
          aria-required
          // With more fields, any of them can be the wrong one.
          aria-invalid={save.isError && !named && !fields.length}
          aria-describedby={problemId}
          onChange={(event) => {
            setKey(event.target.value)
          }}
        />
      </label>
      {save.isError && (
        <p id="agent-key-problem" role="alert" className="text-destructive-foreground">
          {problem(save.error)}
        </p>
      )}
      <div className="flex flex-wrap items-center gap-3 border-t border-border pt-4">
        <Button type="submit" disabled={!complete || save.isPending}>
          {save.isPending ? 'Checking…' : named?.account ? 'Replace' : 'Connect'}
        </Button>
        {page && (
          <Button asChild variant="quiet">
            <a href={page} target="_blank" rel="noreferrer">
              Get a key
            </a>
          </Button>
        )}
      </div>
    </form>
  )
}

export function ConnectAccountDialog({
  account,
  close,
  connected,
  next = 'Connected.',
}: {
  account: string | null
  close: () => void
  connected?: () => void
  next?: string
}) {
  const [done, setDone] = useState(false)
  const { focus } = useAccountDialogFocus()
  // Keeps the name in the dialog while it fades out.
  const last = useRef(account)
  if (account) last.current = account
  const { name, Mark, key } = provider(last.current ?? '')
  const finish = useRef(() => {})
  finish.current = () => {
    setDone(false)
    close()
    connected?.()
  }
  useEffect(() => {
    if (!done) return
    const timer = setTimeout(() => finish.current(), 1100)
    return () => clearTimeout(timer)
  }, [done])
  return (
    <Dialog open={!!account} onOpenChange={(open) => !open && !done && close()}>
      <DialogContent className={dialogClass} {...focus}>
        <DialogTitle className={titleClass}>
          <Mark aria-hidden className="size-5 shrink-0" />
          Connect your {name}
        </DialogTitle>
        <DialogDescription>
          {last.current === 'chatgpt'
            ? 'Sign in once. Each Box where you choose ChatGPT uses your plan. You can disconnect them all in Agent accounts.'
            : 'You do this once, for every agent you start.'}
          {key && ' Teammates cannot see the key, but their messages to your agents spend on it.'}
        </DialogDescription>
        {done ? (
          <p role="status" className="flex items-center gap-2 py-6 text-body text-success-foreground">
            <Check className="size-5" />
            {next}
          </p>
        ) : (
          account &&
          (key ? (
            <KeyFields key={account} id={account} form={key} connected={() => setDone(true)} />
          ) : (
            <DeviceCode id={account} connected={() => setDone(true)} />
          ))
        )}
      </DialogContent>
    </Dialog>
  )
}
