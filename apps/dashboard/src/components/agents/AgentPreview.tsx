// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { useState } from 'react'
import { useMutation, useQuery } from '@tanstack/react-query'
import { z } from 'zod'
import { NetworkMode, type Box } from '@boxlite-ai/api-client'
import { Button } from '@/components/ui/button'
import { ExternalLink, Globe, Monitor } from '@/components/ui/icon'
import { LocalStorageKey } from '@/enums/LocalStorageKey'
import { useBoxQuery } from '@/hooks/queries/useBoxQuery'
import { useAgentsApi } from '@/hooks/useAgents'
import { useApi } from '@/hooks/useApi'
import { problem } from './catalog'

const linkMap = z.record(z.string(), z.string().regex(/^https?:/))
type Links = z.output<typeof linkMap>

/** The API cannot list a Box's public links, so this browser remembers the ones it made. */
function useLinks(boxId: string) {
  const key = LocalStorageKey.AgentLinksPrefix + boxId
  const [links, setLinks] = useState<Links>(() => {
    try {
      return linkMap.parse(JSON.parse(localStorage.getItem(key) ?? '{}'))
    } catch {
      return {}
    }
  })
  const save = (next: Links) => {
    setLinks(next)
    try {
      if (Object.keys(next).length) localStorage.setItem(key, JSON.stringify(next))
      else localStorage.removeItem(key)
    } catch {
      // Private windows can refuse storage; the link then lasts until this page closes.
    }
  }
  return [links, save] as const
}

const isOpen = (box: Box) => box.network?.inbound.mode === NetworkMode.ENABLED

/** Shows an app the Box serves. A tunnel is public, so it opens only when the person asks for it. */
export function AgentPreview({ boxId, active, working }: { boxId: string; active: boolean; working: boolean }) {
  const client = useApi()
  const { api, org } = useAgentsApi()
  const [picked, setPicked] = useState<number>()
  const [links, setLinks] = useLinks(boxId)
  const box = useBoxQuery(boxId)
  const ports = useQuery({
    queryKey: ['agent-ports', org, boxId, working],
    queryFn: () => api.ports(boxId),
    // Looking runs a command, which keeps the Box from stopping by itself. Once the agent is done, look once.
    refetchInterval: working && 5000,
    staleTime: 0,
    placeholderData: (previous) => previous,
    enabled: active,
  })
  /** Turning inbound access on opens every earlier link again, so the page says so before it does. */
  const closed = box.data && !isOpen(box.data)
  const share = useMutation({
    mutationFn: async ({ port, agreed }: { port: number; agreed: boolean }) => {
      // Someone may have turned inbound access off since the page read it.
      const { data } = await box.refetch({ throwOnError: true })
      if (!data || !isOpen(data)) {
        if (!agreed) return
        await client.setBoxInboundMode(org, boxId, NetworkMode.ENABLED)
      }
      const { uri } = await client.prepareBoxTunnel(org, boxId, port, true)
      return { uri, at: Date.now() }
    },
    onMutate: () => {
      stop.reset()
    },
    onSuccess: (made, { port }) => made && setLinks({ ...links, [port]: made.uri }),
    // Inbound access can be on even when making the link failed. The link can be closed before this read ends.
    onSettled: () => void box.refetch(),
  })
  const stop = useMutation({
    mutationFn: (port: number) => client.revokeBoxTunnel(org, boxId, port),
    onMutate: () => {
      share.reset()
    },
    onSuccess: (_, port) => setLinks(Object.fromEntries(Object.entries(links).filter(([key]) => key !== String(port)))),
  })
  // One at a time: a click for another port would lose track of the link this one makes or closes.
  const busy = share.isPending || stop.isPending
  /** A new link shows once the page has read, after making it, that inbound access is on. */
  const unread = !!share.data && box.dataUpdatedAt <= share.data.at
  const opening = share.isPending || (unread && !!closed && box.isFetching)
  const port = ports.data?.find((item) => item === picked) ?? ports.data?.[0]
  const failure = share.error ?? stop.error ?? (ports.data ? null : ports.error) ?? (box.data ? null : box.error)
  const alert = failure && (
    <p role="alert" className="text-body text-destructive-foreground">
      {problem(failure)}
    </p>
  )
  if (port === undefined)
    return (
      <div className="m-auto grid max-w-sm justify-items-center gap-3 p-6 text-center">
        <Monitor aria-hidden className="size-7 text-muted-foreground" />
        {alert || (
          <p role="status" className="text-body text-muted-foreground">
            {ports.data
              ? 'No app is running in this Box. Ask your agent to start one and it appears here.'
              : 'Looking for a running app…'}
          </p>
        )}
      </div>
    )
  const link = links[port]
  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-y-auto">
      <div className="flex flex-wrap items-center gap-2 border-b border-border px-3 py-2 sm:px-4">
        <div role="group" aria-label="Port" className="flex flex-wrap gap-1">
          {ports.data?.map((item) => (
            <Button
              key={item}
              size="sm"
              variant={item === port ? 'secondary' : 'quiet'}
              aria-pressed={item === port}
              onClick={() => setPicked(item)}
            >
              Port {item}
            </Button>
          ))}
        </div>
        {link && (
          <div className="ml-auto flex flex-wrap items-center gap-1">
            <span className="inline-flex items-center gap-1.5 px-2 text-meta text-muted-foreground">
              <Globe aria-hidden className="size-4" />
              Public link
            </span>
            {!closed && (
              <Button asChild size="sm" variant="quiet">
                <a href={link} target="_blank" rel="noreferrer">
                  Open in a new tab
                  <ExternalLink />
                </a>
              </Button>
            )}
            <Button size="sm" variant="outline" disabled={busy} onClick={() => stop.mutate(port)}>
              {stop.isPending ? 'Stopping…' : 'Stop sharing'}
            </Button>
          </div>
        )}
      </div>
      {link && !closed ? (
        <>
          {alert}
          <iframe
            key={link}
            title={'App on port ' + port}
            src={link}
            // The app has its own origin, so it keeps its storage but cannot reach the Console.
            sandbox="allow-scripts allow-forms allow-same-origin"
            className="min-h-0 w-full flex-1 bg-white"
          />
        </>
      ) : (
        <div className="m-auto grid max-w-sm justify-items-center gap-4 p-6 text-center text-body">
          <Globe aria-hidden className="size-7 text-muted-foreground" />
          <p>
            An app is running on port {port}. To show it here, BoxLite makes a public link that anyone who has it can
            open.
          </p>
          {closed && (
            <p
              role="status"
              className="rounded-control border border-warning-separator bg-warning-background p-3 text-warning-foreground"
            >
              This also turns on inbound access for the Box. Public links made earlier for its other ports open again.
            </p>
          )}
          {alert}
          {box.isError && !box.data ? (
            <Button variant="outline" onClick={() => box.refetch()}>
              Try again
            </Button>
          ) : (
            // The Box's settings decide what the text above has to say.
            <Button disabled={busy || opening || !box.data} onClick={() => share.mutate({ port, agreed: !!closed })}>
              {opening ? 'Opening…' : 'Make a public link'}
            </Button>
          )}
          {box.data && !closed && (
            <div className="grid justify-items-center gap-1 text-meta text-muted-foreground">
              {stop.isSuccess && stop.variables === port ? (
                <p role="status">No public link is open for this port.</p>
              ) : (
                <>
                  <p>A link made in another browser may still be open.</p>
                  <Button size="sm" variant="quiet" disabled={busy} onClick={() => stop.mutate(port)}>
                    {stop.isPending ? 'Turning off…' : 'Turn it off'}
                  </Button>
                </>
              )}
            </div>
          )}
        </div>
      )}
    </div>
  )
}
