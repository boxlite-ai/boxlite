// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { useEffect, useRef, useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { useSearchParams } from 'react-router-dom'
import type { AgentAccount, SignInAnswer } from '@/api/agents'
import { day, problem, provider } from '@/components/agents/catalog'
import { ConnectAccountDialog } from '@/components/agents/ConnectAccountDialog'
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
import { Skeleton } from '@/components/ui/skeleton'
import { agentKeys, useAgentAccounts, useAgentList, useAgentsApi } from '@/hooks/useAgents'
import { usePageTitle } from '@/hooks/usePageTitle'

function describe(account: AgentAccount, use: string, used?: number) {
  if (account.status === 'unavailable') return account.message ?? 'Not available yet'
  if (account.status === 'none') return 'For ' + use
  if (account.status === 'in_box') return `You sign in inside each ${use} agent`
  const agents = used ? `Used by ${used} agent${used > 1 ? 's' : ''}` : used === 0 && 'No agents yet'
  const since = account.status === 'connected' && account.connected_at && 'Connected ' + day(account.connected_at)
  const until = account.status === 'connected' && account.expires_at && 'Sign in again by ' + day(account.expires_at)
  return [since, until, agents].filter(Boolean).join(' · ')
}

function AccountRow({ account, used, connect }: { account: AgentAccount; used?: number; connect: () => void }) {
  const { api, org } = useAgentsApi()
  const cache = useQueryClient()
  const { Mark, name, short, use, key } = provider(account.provider, account.name)
  const [removing, setRemoving] = useState(false)
  const test = useMutation({ mutationFn: () => api.test(account.provider) })
  const remove = useMutation({
    mutationFn: () => api.disconnect(account.provider),
    onSuccess: () => cache.invalidateQueries({ queryKey: agentKeys.accounts(org) }),
  })
  /** What a test or a removal said is about the sign-in this one replaces. */
  const signIn = () => {
    test.reset()
    remove.reset()
    connect()
  }
  const usable = account.status === 'connected' || account.status === 'expired'
  const saved = usable || (account.status === 'unavailable' && !!account.connected_at)
  const failure = test.error ?? remove.error
  return (
    <li className="flex flex-wrap items-center gap-x-4 gap-y-3 p-4">
      <Mark aria-hidden className="size-6 shrink-0" />
      <div className="min-w-52 flex-1">
        <h3 className="text-body font-semibold">{name}</h3>
        <p className="text-meta text-muted-foreground">
          {account.status === 'expired' && (
            <span className="text-warning-foreground">{key ? 'Key stopped working' : 'Sign-in expired'} · </span>
          )}
          {describe(account, use, used)}
        </p>
        {failure && (
          <p role="alert" className="mt-1 text-meta text-destructive-foreground">
            {problem(failure)}
          </p>
        )}
        {account.status === 'none' && remove.data?.revoked === false && (
          <p role="alert" className="mt-1 text-meta text-warning-foreground">
            Removed here, but {short} did not confirm it. Also remove BoxLite in your {short} settings.
          </p>
        )}
      </div>
      {saved ? (
        <div className="flex items-center gap-2">
          {test.isSuccess && (
            <span role="status" className="text-meta text-success-foreground">
              Works
            </span>
          )}
          {account.status === 'expired' ? (
            <Button size="sm" aria-label={key ? 'Replace ' + name : 'Sign in to ' + short} onClick={signIn}>
              {key ? 'Replace' : 'Sign in'}
            </Button>
          ) : (
            usable && (
              <Button
                size="sm"
                variant="outline"
                aria-label={'Test ' + name}
                disabled={test.isPending}
                onClick={() => test.mutate()}
              >
                {test.isPending ? 'Testing…' : 'Test'}
              </Button>
            )
          )}
          <Button size="sm" variant="danger" aria-label={'Remove ' + name} onClick={() => setRemoving(true)}>
            Remove
          </Button>
        </div>
      ) : (
        account.status === 'none' && (
          <Button size="sm" aria-label={'Connect ' + name} onClick={signIn}>
            Connect
          </Button>
        )
      )}
      <AlertDialog open={removing} onOpenChange={setRemoving}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>Remove your {name}?</AlertDialogTitle>
            <AlertDialogDescription>
              Agents that use it stop for good. Their Boxes and files stay.
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>Keep it</AlertDialogCancel>
            <AlertDialogAction onClick={() => remove.mutate()}>Remove</AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </li>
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
  if (code && state && client_id) return { code, state, client_id }
  const error = query.get('error')
  return error ? { error } : undefined
}

export default function AgentAccounts() {
  usePageTitle('Agent accounts')
  const accounts = useAgentAccounts()
  const { agents } = useAgentList()
  const [connecting, setConnecting] = useState<string | null>(null)
  const [query, setQuery] = useSearchParams()
  const [answer] = useState(() => answerIn(query))
  // An account the server supplies needs no sign-in, so there is nothing to manage.
  const managed = accounts.data?.filter((account) => !account.name)
  const groups = [
    { title: 'Subscriptions', items: managed?.filter((account) => !provider(account.provider).key) },
    { title: 'API keys', items: managed?.filter((account) => provider(account.provider).key) },
  ]
  return (
    <main className="mx-auto w-full max-w-3xl px-4 py-10">
      <h1 className="font-display text-page font-semibold">Agent accounts</h1>
      <p className="mb-6 mt-1 text-body text-muted-foreground">
        Connect an account once and every agent you start can use it. Only you can see these.
      </p>
      {answer && <FinishSignIn answer={answer} clear={() => setQuery({}, { replace: true })} />}
      {accounts.isError && !managed ? (
        <div role="alert" className="flex flex-wrap items-center gap-3 text-body">
          <p className="text-destructive-foreground">{problem(accounts.error)}</p>
          <Button size="sm" variant="outline" onClick={() => accounts.refetch()}>
            Try again
          </Button>
        </div>
      ) : !managed ? (
        <Skeleton role="status" aria-label="Loading accounts" className="h-48" />
      ) : (
        <div className="grid gap-8">
          {groups.map(
            ({ title, items }) =>
              !!items?.length && (
                <section key={title} aria-label={title}>
                  <h2 className="mb-2 text-body font-semibold">{title}</h2>
                  <ul className="divide-y divide-border rounded-surface border border-border">
                    {items.map((account) => (
                      <AccountRow
                        key={account.provider}
                        account={account}
                        used={
                          agents?.filter((agent) => agent.account === account.provider && !agent.key_revoked).length
                        }
                        connect={() => setConnecting(account.provider)}
                      />
                    ))}
                  </ul>
                </section>
              ),
          )}
        </div>
      )}
      <ConnectAccountDialog account={connecting} close={() => setConnecting(null)} />
    </main>
  )
}
