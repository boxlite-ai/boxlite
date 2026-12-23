/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { RefreshCw } from '@/components/ui/icon'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { useApi } from '@/hooks/useApi'
import { useQuery } from '@tanstack/react-query'

const statuses = {
  success: ['Success', 'success'],
  failed: ['Failed', 'destructive'],
  pending: ['Pending', 'warning'],
  sending: ['Sending', 'info'],
  canceled: ['Canceled', 'outline'],
  unknown: ['Unknown', 'outline'],
} as const

const columns = 'md:grid-cols-[minmax(0,1.2fr)_minmax(0,1fr)_12rem_6rem]'

export function RecentMessages({ organizationId, revision }: { organizationId: string; revision?: number }) {
  const api = useApi()
  const messages = useQuery({
    queryKey: queryKeys.webhooks.messages(organizationId, revision),
    queryFn: ({ signal }) => api.getWebhookMessages(organizationId, signal),
    placeholderData: undefined,
    gcTime: 0,
    retry: false,
  })

  return (
    <section aria-labelledby="recent-messages" className="space-y-3 border-t border-border pt-4">
      <div className="flex items-center justify-between gap-2">
        <h2 id="recent-messages" className="text-em font-semibold">
          Recent messages
        </h2>
        <Button
          type="button"
          variant="outline"
          size="sm"
          aria-label="Refresh messages"
          disabled={messages.isFetching}
          onClick={() => void messages.refetch()}
        >
          <RefreshCw aria-hidden="true" className={messages.isFetching ? 'motion-safe:animate-spin' : undefined} />
          <span className="hidden sm:inline">Refresh</span>
        </Button>
      </div>
      {messages.isError ? (
        <p role="alert" className="text-destructive">
          Could not load messages. Refresh to try again.
        </p>
      ) : messages.isPending ? (
        <p role="status" className="text-muted-foreground">
          Loading messages…
        </p>
      ) : !messages.data.length ? (
        <p className="text-muted-foreground">No messages yet. Select Test to send one.</p>
      ) : (
        <div className="ph-no-capture">
          <div aria-hidden="true" className={`hidden gap-4 pb-2 text-meta text-muted-foreground md:grid ${columns}`}>
            <span>Event</span>
            <span>Resource ID</span>
            <span>Time</span>
            <span className="text-right">Delivery</span>
          </div>
          <ul className="divide-y divide-border md:border-t md:border-border">
            {messages.data.map((message) => {
              const [label, variant] = statuses[message.status]
              return (
                <li
                  key={message.id}
                  className={`grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-4 gap-y-1 py-3 last:pb-0 ${columns}`}
                >
                  <div className="min-w-0 [overflow-wrap:anywhere]">
                    <span className="font-mono" title={message.id}>
                      {message.eventType}
                    </span>
                    {message.oldState && message.newState && (
                      <p className="text-meta text-muted-foreground">
                        {message.oldState} → {message.newState}
                      </p>
                    )}
                  </div>
                  <span className="col-span-full break-all font-mono text-meta md:col-span-1">
                    <span className="sr-only">Resource ID </span>
                    {message.resourceId ?? '—'}
                  </span>
                  <time
                    dateTime={message.timestamp}
                    className="col-span-full text-meta text-muted-foreground md:col-span-1"
                  >
                    {new Date(message.timestamp).toLocaleString()}
                  </time>
                  <Badge variant={variant} className="col-start-2 row-start-1 justify-self-end md:col-auto md:row-auto">
                    {label}
                  </Badge>
                </li>
              )
            })}
          </ul>
        </div>
      )}
    </section>
  )
}
