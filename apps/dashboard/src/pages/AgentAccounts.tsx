// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { useEffect, useRef, useState, type HTMLAttributes, type ReactNode } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { Link, useSearchParams } from 'react-router-dom'
import type { AgentAccount, SignInAnswer } from '@/api/agents'
import {
  accountId,
  accountProvider,
  day,
  payer,
  planLimit,
  problem,
  provider,
  usageText,
} from '@/components/agents/catalog'
import {
  ClaudePlanDialog,
  ConnectAccountDialog,
  NamedKeyDialog,
  useAccountDialogFocus,
} from '@/components/agents/ConnectAccountDialog'
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '@/components/ui/alert-dialog'
import { Button } from '@/components/ui/button'
import { ArrowDown, ArrowLeft, ArrowUp, Check, Plus } from '@/components/ui/icon'
import { Skeleton } from '@/components/ui/skeleton'
import { RoutePath } from '@/enums/RoutePath'
import { agentKeys, useAgentAccounts, useAgentList, useAgentsApi } from '@/hooks/useAgents'
import { usePageTitle } from '@/hooks/usePageTitle'

function describe(account: AgentAccount, use: string, used?: number) {
  if (account.status === 'unavailable') return account.message ?? 'Not available yet'
  if (account.provider === 'chatgpt' && account.status === 'none')
    return 'Sign in once for every Box in this organization where you choose ChatGPT.'
  if (account.status === 'none') return 'For ' + use
  if (account.status === 'in_box') return `You sign in inside each ${use} agent`
  const agents = used ? `Used by ${used} agent${used > 1 ? 's' : ''}` : used === 0 && 'No agents yet'
  const since = account.status === 'connected' && account.connected_at && 'Connected ' + day(account.connected_at)
  const plan = account.provider === 'claude-plan' && account.status === 'connected'
  const until =
    account.status === 'connected' &&
    (plan && account.auto_renew
      ? 'Renews automatically'
      : account.expires_at
        ? 'Sign in again by ' + day(account.expires_at)
        : plan && 'Renew manually')
  const details =
    account.id && account.provider !== 'claude-plan' && (account.allowed_models?.join(', ') || 'All models')
  const scope =
    account.provider === 'chatgpt' && account.status === 'connected' && 'For every Box here where you choose ChatGPT'
  return [
    scope,
    since,
    until,
    account.is_default && 'Default',
    details,
    planLimit(account),
    usageText(account.usage, account.usage_at) || (plan && 'Usage unknown'),
    agents,
  ]
    .filter(Boolean)
    .join(' · ')
}

function AccountRow({
  account,
  accounts,
  order,
  used,
  connect,
  readOnly,
}: {
  account: AgentAccount
  accounts?: AgentAccount[]
  order?: { events: HTMLAttributes<HTMLLIElement>; buttons: ReactNode; target: boolean }
  used?: number
  connect: () => void
  readOnly: boolean
}) {
  const { api, org } = useAgentsApi()
  const cache = useQueryClient()
  const { Mark, name: kind, short, use, key } = accountProvider(account, accounts)
  const plan = account.provider === 'claude-plan'
  const name = account.id ? `${payer(account)} · ${short}` : kind
  const [removing, setRemoving] = useState(false)
  const { focus, forgetTrigger } = useAccountDialogFocus()
  const description = describe(account, use, used)
  const test = useMutation({
    mutationFn: () => (account.id ? api.testKey(account.id) : api.test(account.provider)),
    onSettled: () => (account.id ? cache.invalidateQueries({ queryKey: agentKeys.accounts(org) }) : undefined),
  })
  const refresh = useMutation({
    mutationFn: api.refreshClaudeUsage,
    onSettled: async () => {
      void cache.invalidateQueries({ queryKey: ['agent-session-key'] })
      await cache.invalidateQueries({ queryKey: ['agent-accounts'] })
    },
  })
  const remove = useMutation({
    mutationFn: async () => {
      if (!account.id) return api.disconnect(account.provider)
      if (!plan) return api.removeKey(account.id)
      await api.removeClaude(account.id)
    },
    onSuccess: () => {
      if (plan) void cache.invalidateQueries({ queryKey: ['agent-session-key'] })
      return cache.invalidateQueries({ queryKey: plan ? ['agent-accounts'] : agentKeys.accounts(org) })
    },
  })
  /** What a test or a removal said is about the sign-in this one replaces. */
  const signIn = () => {
    test.reset()
    refresh.reset()
    remove.reset()
    connect()
  }
  const usable = account.status === 'connected' || account.status === 'expired'
  const saved = usable || (account.status === 'unavailable' && !!(account.id || account.connected_at))
  const failure = test.error ?? remove.error ?? refresh.error
  return (
    <li
      {...order?.events}
      data-target={order?.target}
      className="grid grid-cols-[auto_minmax(0,1fr)] items-center gap-x-3 gap-y-2 p-3 data-[target=true]:bg-muted [&[draggable=true]]:cursor-grab sm:grid-cols-[auto_minmax(0,1fr)_auto] sm:p-4"
    >
      <span className="agent-mark">
        <Mark aria-hidden className="size-5" />
      </span>
      <div className="space-y-0.5 [overflow-wrap:anywhere]">
        <h3 className="text-body font-semibold">{name}</h3>
        <p className="text-meta text-muted-foreground">
          {account.status === 'expired' && (
            <span className="text-warning-foreground">
              {key ? 'Key stopped working' : 'Sign-in expired'}
              {description && ' · '}
            </span>
          )}
          {description}
        </p>
        {account.status === 'connected' && !Object.values(account.models).some((models) => models.length) && (
          <p className="text-meta text-warning-foreground">
            No models available. Check model access and enabled agents.
          </p>
        )}
        {failure && (
          <p role="alert" className="mt-1 text-meta text-destructive-foreground">
            {refresh.error && !remove.error && !test.error
              ? account.status === 'expired'
                ? 'Renew the subscription to check usage.'
                : 'Could not refresh usage. Try again later.'
              : problem(failure)}
          </p>
        )}
        {refresh.isSuccess && account.status === 'connected' && (
          <p role="status" className="text-meta text-muted-foreground">
            Checked for updates. Usage checks are at least two minutes apart.
          </p>
        )}
        {account.status === 'none' && remove.data?.revoked === false && (
          <p role="alert" className="mt-1 text-meta text-warning-foreground">
            Removed here, but {short} did not confirm it. Also remove BoxLite in your {short} settings.
          </p>
        )}
      </div>
      {!readOnly &&
        (saved ? (
          <fieldset
            disabled={remove.isPending}
            aria-label={name}
            className="col-start-2 flex min-w-0 flex-wrap items-center gap-2 sm:col-start-3"
          >
            {order?.buttons}
            {plan && account.auto_renew && account.id && account.status === 'connected' && (
              <Button
                size="sm"
                variant="outline"
                aria-label={'Refresh usage for ' + name}
                disabled={refresh.isPending}
                onClick={() => account.id && refresh.mutate(account.id)}
              >
                {refresh.isPending ? 'Refreshing…' : 'Refresh usage'}
              </Button>
            )}
            {test.isSuccess && (
              <span role="status" className="inline-flex items-center gap-1 text-meta text-success-foreground">
                <Check aria-hidden className="size-4" />
                Works
              </span>
            )}
            {account.id && usable && (
              <Button size="sm" variant="outline" aria-label={(plan ? 'Renew ' : 'Replace ') + name} onClick={signIn}>
                {plan ? 'Renew' : 'Replace'}
              </Button>
            )}
            {account.status === 'expired' && !account.id ? (
              <Button size="sm" aria-label={key ? 'Replace ' + name : 'Sign in to ' + short} onClick={signIn}>
                {key ? 'Replace' : 'Sign in'}
              </Button>
            ) : (
              usable &&
              !plan && (
                <Button
                  size="sm"
                  variant="outline"
                  aria-label={'Test ' + name}
                  disabled={test.isPending}
                  onClick={() => {
                    remove.reset()
                    test.mutate()
                  }}
                >
                  {test.isPending ? 'Testing…' : 'Test'}
                </Button>
              )
            )}
            <Button size="sm" variant="quiet-danger" aria-label={'Remove ' + name} onClick={() => setRemoving(true)}>
              {remove.isPending ? 'Removing…' : 'Remove'}
            </Button>
          </fieldset>
        ) : (
          account.status === 'none' && (
            <Button
              size="sm"
              variant="outline"
              className="col-start-2 justify-self-start sm:col-start-3"
              aria-label={'Connect ' + name}
              onClick={signIn}
            >
              Connect
            </Button>
          )
        ))}
      <AlertDialog open={removing} onOpenChange={setRemoving}>
        <AlertDialogContent className="sm:max-w-md" {...focus}>
          <AlertDialogHeader>
            <AlertDialogTitle className="[overflow-wrap:anywhere]">Remove {name}?</AlertDialogTitle>
            <AlertDialogDescription>
              {account.provider === 'chatgpt'
                ? 'Every agent using this connection loses access to ChatGPT. Your Boxes and files stay.'
                : plan
                  ? 'Agents using this subscription lose access to Claude. Their Boxes and files stay.'
                  : account.id
                    ? 'Agents using this key, even as a fallback, lose access. Their Boxes and files stay.'
                    : 'Agents that use it stop for good. Their Boxes and files stay.'}
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>Keep it</AlertDialogCancel>
            <AlertDialogAction
              variant="destructive"
              onClick={() => {
                // The row can disappear after the dialog closes.
                forgetTrigger()
                test.reset()
                remove.mutate()
              }}
            >
              Remove
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </li>
  )
}

function useClaudeOrder(plans: AgentAccount[]) {
  const { api, org } = useAgentsApi()
  const cache = useQueryClient()
  const [dragging, setDragging] = useState<{ org: string; id: string }>()
  const [target, setTarget] = useState<string>()
  const order = useMutation({
    mutationFn: api.orderClaude,
    onSettled: () => cache.invalidateQueries({ queryKey: ['agent-accounts'] }),
  })
  const finish = () => {
    setDragging(undefined)
    setTarget(undefined)
  }
  const row = (plan: AgentAccount) => {
    const ids = plans.filter((item) => item.scope === plan.scope).map(accountId)
    if (!plan.id || ids.length < 2 || ids.length > 100 || plan.status === 'unavailable') return
    const index = ids.indexOf(plan.id)
    const source = dragging?.org === org ? ids.indexOf(dragging.id) : -1
    const accepts = source >= 0 && source !== index && !order.isPending
    const move = (from: number, to: number) => {
      if (order.isPending || from < 0 || to < 0 || to >= ids.length || from === to) return
      const changed = [...ids]
      changed.splice(from, 1)
      changed.splice(to, 0, ids[from])
      order.mutate(changed)
    }
    const events: HTMLAttributes<HTMLLIElement> = {
      draggable: !order.isPending,
      onDragStart(event) {
        event.dataTransfer.effectAllowed = 'move'
        event.dataTransfer.setData('application/x-boxlite-plan', 'move')
        setDragging({ org, id: accountId(plan) })
      },
      onDragOver(event) {
        if (!accepts) return
        event.preventDefault()
        setTarget(plan.id)
      },
      onDrop(event) {
        event.preventDefault()
        if (accepts) move(source, index)
        finish()
      },
      onDragEnd: finish,
    }
    const buttons = (
      <span className="flex">
        <Button
          size="icon-sm"
          variant="quiet"
          aria-label={`Move ${payer(plan)} up`}
          aria-disabled={order.isPending || index === 0}
          onClick={() => move(index, index - 1)}
        >
          <ArrowUp />
        </Button>
        <Button
          size="icon-sm"
          variant="quiet"
          aria-label={`Move ${payer(plan)} down`}
          aria-disabled={order.isPending || index === ids.length - 1}
          onClick={() => move(index, index + 1)}
        >
          <ArrowDown />
        </Button>
      </span>
    )
    return { events, buttons, target: accepts && target === plan.id }
  }
  return { row, error: order.isError, saved: order.isSuccess }
}

function ClaudePolicy({ personalOnly, automatic }: { personalOnly: boolean; automatic: boolean }) {
  const { api, org } = useAgentsApi()
  const cache = useQueryClient()
  const [confirming, setConfirming] = useState(false)
  const { focus } = useAccountDialogFocus()
  const policy = useMutation({
    mutationFn: api.claudePolicy,
    onSuccess: () => {
      void cache.invalidateQueries({ queryKey: ['agent-session-key', org] })
      return cache.invalidateQueries({ queryKey: agentKeys.accounts(org) })
    },
  })
  return (
    <div className="mb-4 text-body">
      <label className="flex min-h-7 items-center gap-2">
        <input
          type="checkbox"
          checked={personalOnly}
          disabled={policy.isPending}
          onChange={(event) => (event.target.checked ? setConfirming(true) : policy.mutate({ personal_only: false }))}
        />
        Require personal Claude subscriptions for this organization
      </label>
      <label className="flex min-h-7 items-center gap-2">
        <input
          type="checkbox"
          checked={automatic}
          disabled={policy.isPending}
          onChange={(event) => policy.mutate({ automatic_fallback: event.target.checked })}
        />
        Automatically try other Claude subscriptions or a selected agent when a plan reaches its limit
      </label>
      <AlertDialog open={confirming} onOpenChange={setConfirming}>
        <AlertDialogContent className="sm:max-w-md" {...focus}>
          <AlertDialogHeader>
            <AlertDialogTitle>Require personal Claude subscriptions?</AlertDialogTitle>
            <AlertDialogDescription>
              Claude chats with an organization plan or key, even as a fallback, lose access. Members must start new
              chats with their own plans.
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>Cancel</AlertDialogCancel>
            <AlertDialogAction onClick={() => policy.mutate({ personal_only: true })}>
              Require personal plans
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
      {policy.isError && (
        <p role="alert" className="text-destructive-foreground">
          Could not change this setting. Try again.
        </p>
      )}
    </div>
  )
}

/** The provider's page sends the person back here, in the tab it was opened in. */
function FinishSignIn({ answer, clear }: { answer: SignInAnswer | { error: string }; clear: () => void }) {
  const { api, org } = useAgentsApi()
  const cache = useQueryClient()
  const { mutate, ...finish } = useMutation({
    mutationFn: async () => {
      if ('error' in answer) throw new Error('ChatGPT was not connected. Connect it again to retry.')
      await api.finishSignIn('chatgpt', answer)
    },
    onSuccess: () => cache.invalidateQueries({ queryKey: agentKeys.accounts(org) }),
  })
  // The code works once, so it leaves the address before anything can load the page again.
  const sent = useRef(false)
  useEffect(() => {
    // Strict mode mounts twice, and the result of a request sent by the first mount never shows.
    const soon = setTimeout(() => {
      if (sent.current) return
      sent.current = true
      clear()
      mutate()
    })
    return () => clearTimeout(soon)
  }, [clear, mutate])
  if (finish.isError)
    return (
      <p role="alert" className="mb-4 text-body text-destructive-foreground">
        {problem(finish.error)}
      </p>
    )
  return (
    <p role="status" className="mb-4 text-body">
      {finish.isSuccess ? 'ChatGPT is connected. You can close this tab.' : 'Connecting ChatGPT…'}
    </p>
  )
}

function answerIn(query: URLSearchParams): SignInAnswer | { error: string } | undefined {
  const [code, state, client_id] = ['code', 'state', 'client_id'].map((name) => query.get(name))
  const error = query.get('error')
  if (error) return { error }
  // On reauthorization the API already knows which client started the sign-in.
  if (code && state) return { code, state, client_id: client_id ?? undefined }
}

export default function AgentAccounts() {
  usePageTitle('Agent accounts')
  const { org } = useAgentsApi()
  const title = useRef<HTMLHeadingElement>(null)
  const accounts = useAgentAccounts(5 * 60_000)
  const { agents } = useAgentList()
  const [connecting, setConnecting] = useState<string | null>(null)
  const [editing, setEditing] = useState<AgentAccount | 'new'>()
  const [query, setQuery] = useSearchParams()
  const [answer] = useState(() => answerIn(query))
  // An account the server supplies needs no sign-in, so there is nothing to manage.
  const managed = accounts.data?.items.filter((account) => !account.name || account.id)
  const keys = managed?.filter((account) => !account.id && provider(account.provider).key)
  const providers = keys?.filter((account) => account.status !== 'unavailable').map((account) => account.provider) ?? []
  const named = managed?.filter((account) => account.id && account.provider !== 'claude-plan')
  const canManage = !!accounts.data?.can_manage
  const plans = managed?.filter((account) => account.provider === 'claude-plan' && account.id) ?? []
  const order = useClaudeOrder(plans)
  const groups = [
    {
      title: 'Subscriptions',
      items: managed?.filter((account) => !provider(account.provider).key && !plans.includes(account)),
    },
    { title: 'Personal Claude subscriptions', items: plans.filter((item) => item.scope === 'personal') },
    { title: 'Organization Claude subscriptions', items: plans.filter((item) => item.scope === 'organization') },
    { title: 'Named keys', items: named },
    { title: 'API keys', items: keys },
  ]
  return (
    <main className="agent-page">
      <header className="resource-page-header mb-2">
        <Button asChild variant="quiet" size="icon-sm">
          <Link to={RoutePath.AGENTS} aria-label="Back to agents">
            <ArrowLeft />
          </Link>
        </Button>
        <h1 className="resource-title" ref={title} tabIndex={-1}>
          Agent accounts
        </h1>
        {!!providers.length && accounts.data?.can_manage !== undefined && (
          <Button size="sm" onClick={() => setEditing('new')}>
            <Plus aria-hidden />
            Add named key
          </Button>
        )}
      </header>
      <p className="mb-6 text-body text-muted-foreground">
        {accounts.data?.shared
          ? 'Members can use shared accounts. Anyone with access to a Box can spend on its account.'
          : 'Choose which account pays when starting an agent.'}
      </p>
      {canManage && accounts.data?.claude_personal_only !== undefined && (
        <ClaudePolicy
          key={'policy-' + org}
          personalOnly={accounts.data.claude_personal_only}
          automatic={accounts.data.claude_automatic_fallback !== false}
        />
      )}
      {order.error && (
        <p role="alert" className="mb-4 text-body text-destructive-foreground">
          Could not save subscription order. Try again.
        </p>
      )}
      <p role="status" className="sr-only">
        {order.saved && 'Subscription order saved.'}
      </p>
      {answer && <FinishSignIn answer={answer} clear={() => setQuery({}, { replace: true })} />}
      {accounts.isError && !managed ? (
        <div role="alert" className="flex flex-wrap items-center gap-3 text-body">
          <p className="text-destructive-foreground">{problem(accounts.error)}</p>
          <Button
            size="sm"
            variant="outline"
            onClick={() => {
              title.current?.focus()
              void accounts.refetch()
            }}
          >
            Try again
          </Button>
        </div>
      ) : !managed ? (
        <Skeleton role="status" aria-label="Loading accounts" className="h-48" />
      ) : (
        <div className="grid grid-cols-1 gap-6">
          {groups.map(
            ({ title, items }) =>
              !!items?.length && (
                <section key={title} aria-label={title}>
                  <h2 className="agent-group-title">{title}</h2>
                  <ul className="agent-list">
                    {items.map((account) => (
                      <AccountRow
                        key={accountId(account)}
                        account={account}
                        accounts={managed}
                        order={
                          plans.includes(account) && (account.scope === 'personal' || canManage)
                            ? order.row(account)
                            : undefined
                        }
                        readOnly={account.scope === 'organization' && !canManage}
                        used={
                          account.provider === 'claude-plan' ||
                          named?.some((item) => item.provider === account.provider)
                            ? undefined
                            : agents?.filter((agent) => agent.account === account.provider && !agent.key_revoked).length
                        }
                        connect={() =>
                          account.id || account.provider === 'claude-plan'
                            ? setEditing(account)
                            : setConnecting(account.provider)
                        }
                      />
                    ))}
                  </ul>
                </section>
              ),
          )}
        </div>
      )}
      <ConnectAccountDialog account={connecting} close={() => setConnecting(null)} />
      {editing && editing !== 'new' && editing.provider === 'claude-plan' ? (
        <ClaudePlanDialog
          key={org}
          plans={managed ?? []}
          account={editing.id ? editing : undefined}
          canManage={canManage && !accounts.data?.claude_personal_only}
          close={() => setEditing(undefined)}
        />
      ) : (
        editing && (
          <NamedKeyDialog
            providers={providers}
            account={editing === 'new' ? undefined : editing}
            canManage={canManage}
            close={() => setEditing(undefined)}
          />
        )
      )}
    </main>
  )
}
