// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { useEffect, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Button } from '@/components/ui/button'
import { Dialog, DialogContent, DialogDescription, DialogTitle } from '@/components/ui/dialog'
import { Check, Copy } from '@/components/ui/icon'
import { Input } from '@/components/ui/input'
import { agentKeys, useAgentAccounts, useAgentsApi } from '@/hooks/useAgents'
import { problem, provider } from './catalog'

function DeviceCode({ id, connected }: { id: string; connected: () => void }) {
  const { api, org } = useAgentsApi()
  const { short } = provider(id)
  const [copied, setCopied] = useState(false)
  // Each opening asks for its own code, so nothing is cached.
  const device = useQuery({
    queryKey: ['agent-account-code', org, id],
    queryFn: () => api.connect(id),
    gcTime: 0,
    staleTime: Infinity,
    retry: false,
    refetchOnWindowFocus: false,
  })
  const accounts = useAgentAccounts(device.isSuccess ? 1500 : undefined)
  const done = accounts.data?.find((account) => account.provider === id)?.status === 'connected'
  const finish = useRef(connected)
  finish.current = connected
  useEffect(() => {
    if (device.isSuccess && done) finish.current()
  }, [device.isSuccess, done])

  if (device.isError)
    return (
      <div role="alert" className="grid justify-items-start gap-3 text-body">
        <p className="text-destructive-foreground">{problem(device.error)}</p>
        <Button size="sm" variant="outline" onClick={() => device.refetch()}>
          Try again
        </Button>
      </div>
    )
  const code = device.data?.code
  // Some providers only need the person to approve on their page.
  const steps = !device.data || code
  return (
    <>
      {steps ? (
        <ol className="grid list-decimal gap-4 pl-5 text-body">
          <li>
            Copy this code
            <span className="mt-1.5 flex items-center gap-2 rounded-control bg-muted py-2 pl-4 pr-2">
              <code className="flex-1 font-mono text-page tracking-widest" aria-label="One-time code">
                {code ?? <span className="text-muted-foreground">Getting a code…</span>}
              </code>
              <Button
                size="icon-sm"
                variant="quiet"
                disabled={!code}
                aria-label={copied ? 'Copied' : 'Copy code'}
                onClick={async () => {
                  await navigator.clipboard.writeText(code ?? '')
                  setCopied(true)
                }}
              >
                {copied ? <Check /> : <Copy />}
              </Button>
            </span>
          </li>
          <li>Open {short}, enter the code and approve. The code works for 15 minutes.</li>
        </ol>
      ) : (
        <p className="text-body">Open {short} and approve.</p>
      )}
      <div className="mt-2 flex flex-wrap items-center gap-3">
        {device.data ? (
          <Button asChild>
            <a href={device.data.url} target="_blank" rel="noreferrer">
              Open {short}
            </a>
          </Button>
        ) : (
          <Button disabled>Open {short}</Button>
        )}
        {device.data && (
          <span role="status" className="text-meta text-muted-foreground">
            Waiting for your approval…
          </span>
        )}
      </div>
    </>
  )
}

function KeyForm({ id, keys, connected }: { id: string; keys: string; connected: () => void }) {
  const { api, org } = useAgentsApi()
  const cache = useQueryClient()
  const [key, setKey] = useState('')
  const save = useMutation({
    mutationFn: () => api.connectKey(id, key.trim()),
    onSuccess: async () => {
      await cache.invalidateQueries({ queryKey: agentKeys.accounts(org) })
      connected()
    },
  })
  return (
    <form
      className="grid gap-4 text-body"
      onSubmit={(event) => {
        event.preventDefault()
        if (key.trim() && !save.isPending) save.mutate()
      }}
    >
      <label className="grid gap-1.5">
        API key
        <Input
          type="password"
          autoComplete="off"
          value={key}
          aria-invalid={save.isError}
          aria-describedby={save.isError ? 'agent-key-problem' : undefined}
          onChange={(event) => {
            save.reset()
            setKey(event.target.value)
          }}
        />
      </label>
      {save.isError && (
        <p id="agent-key-problem" role="alert" className="text-destructive-foreground">
          {problem(save.error)}
        </p>
      )}
      <div className="flex flex-wrap items-center gap-3">
        <Button type="submit" disabled={!key.trim() || save.isPending}>
          {save.isPending ? 'Checking…' : 'Connect'}
        </Button>
        <Button asChild variant="quiet">
          <a href={keys} target="_blank" rel="noreferrer">
            Get a key
          </a>
        </Button>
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
  // Keeps the name in the dialog while it fades out.
  const last = useRef(account)
  if (account) last.current = account
  const { name, Mark, keys } = provider(last.current ?? '')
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
      <DialogContent className="sm:max-w-md">
        <DialogTitle className="flex items-center gap-2">
          <Mark className="size-5" />
          Connect your {name}
        </DialogTitle>
        <DialogDescription>
          You do this once, for every agent you start.
          {keys && ' Teammates cannot see the key, but their messages to your agents spend on it.'}
        </DialogDescription>
        {done ? (
          <p role="status" className="flex items-center gap-2 py-6 text-body text-success-foreground">
            <Check className="size-5" />
            {next}
          </p>
        ) : (
          account &&
          (keys ? (
            <KeyForm id={account} keys={keys} connected={() => setDone(true)} />
          ) : (
            <DeviceCode id={account} connected={() => setDone(true)} />
          ))
        )}
      </DialogContent>
    </Dialog>
  )
}
