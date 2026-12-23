/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { CopyButton } from '@/components/CopyButton'
import { badgeVariants } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { ChevronRight, RefreshCw } from '@/components/ui/icon'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { useApi } from '@/hooks/useApi'
import { useQuery } from '@tanstack/react-query'
import { useState } from 'react'
import type { WebhookMessage } from '../../../../shared/webhook-message'

const statuses = {
  success: ['Success', 'success'],
  failed: ['Failed', 'destructive'],
  pending: ['Pending', 'warning'],
  sending: ['Sending', 'info'],
  canceled: ['Canceled', 'outline'],
  unknown: ['Unknown', 'outline'],
} as const

const columns = 'md:grid-cols-[1rem_minmax(0,1.2fr)_minmax(0,1fr)_10rem_5.5rem]'

function Identifier({ label, value }: { label: 'Message' | 'Resource'; value: string }) {
  return (
    <div>
      <dt className="text-muted-foreground">{label} ID</dt>
      <dd className="flex items-center gap-2">
        <code className="break-all">{value}</code>
        <CopyButton type="button" value={value} tooltipText={`Copy ${label.toLowerCase()} ID`} />
      </dd>
    </div>
  )
}

function MessageRow({ message }: { message: WebhookMessage }) {
  const [label, variant] = statuses[message.status]
  const time = new Date(message.timestamp)
  return (
    <li>
      <details className="group/message">
        <summary
          className={`grid cursor-pointer list-none grid-cols-[1rem_minmax(0,1fr)_auto] items-center gap-x-2 gap-y-1 rounded-control py-3 hover:bg-accent focus-visible:outline focus-visible:outline-2 focus-visible:outline-ring md:gap-x-3 md:px-2 [&::-webkit-details-marker]:hidden ${columns}`}
        >
          <ChevronRight aria-hidden="true" className="size-4 text-muted-foreground group-open/message:rotate-90" />
          <span className="min-w-0 text-meta [overflow-wrap:anywhere] sm:text-body">
            <span className="font-mono">{message.eventType}</span>
            {message.eventType === 'svix.ping' && <span className="ml-2 text-meta text-muted-foreground">Test</span>}
            {message.oldState && message.newState && (
              <span className="block text-meta text-muted-foreground">
                {message.oldState} → {message.newState}
              </span>
            )}
          </span>
          {message.resourceId ? (
            <span className="col-span-2 col-start-2 break-all font-mono text-meta md:col-auto">
              <span className="sr-only">Resource ID </span>
              {message.resourceId}
            </span>
          ) : (
            <span className="hidden text-muted-foreground md:inline">—</span>
          )}
          <time
            dateTime={message.timestamp}
            className="col-span-2 col-start-2 text-meta text-muted-foreground md:col-auto"
          >
            {time.toLocaleString()}
          </time>
          <span
            className={badgeVariants({
              variant,
              className: 'col-start-3 row-start-1 justify-self-end md:col-auto md:row-auto',
            })}
          >
            {label}
          </span>
        </summary>
        <div className="mb-2 space-y-2 rounded-control bg-muted px-4 py-3 text-meta">
          <dl className="grid gap-3 md:grid-cols-2">
            <Identifier label="Message" value={message.id} />
            {message.resourceId && <Identifier label="Resource" value={message.resourceId} />}
          </dl>
          {message.status === 'failed' && (
            <p>Search your receiver logs for this message ID. Test sends a new ping without resending this event.</p>
          )}
          {(message.status === 'pending' || message.status === 'sending') && (
            <p>Delivery is in progress. Refresh to check the latest status.</p>
          )}
        </div>
      </details>
    </li>
  )
}

function MessageList({ messages }: { messages: WebhookMessage[] }) {
  const [failedOnly, setFailedOnly] = useState(false)
  const failed = messages.filter((message) => message.status === 'failed')
  const shown = failedOnly ? failed : messages
  return (
    <div className="ph-no-capture space-y-3">
      <div role="group" aria-label="Filter recent messages" className="flex gap-1">
        <Button type="button" variant="ghost" size="sm" aria-pressed={!failedOnly} onClick={() => setFailedOnly(false)}>
          All ({messages.length})
        </Button>
        <Button type="button" variant="ghost" size="sm" aria-pressed={failedOnly} onClick={() => setFailedOnly(true)}>
          Failed ({failed.length})
        </Button>
      </div>
      {!shown.length ? (
        <p role="status" className="text-muted-foreground">
          No failed messages in this list.
        </p>
      ) : (
        <>
          <div aria-hidden="true" className={`hidden gap-3 px-2 text-meta text-muted-foreground md:grid ${columns}`}>
            <span className="col-start-2">Event</span>
            <span>Resource ID</span>
            <span>Local time</span>
            <span className="text-right">Delivery</span>
          </div>
          <ul className="divide-y divide-border border-t border-border">
            {shown.map((message) => (
              <MessageRow key={message.id} message={message} />
            ))}
          </ul>
        </>
      )}
    </div>
  )
}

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
        <div className="space-y-1">
          <h2 id="recent-messages" className="text-em font-semibold">
            Recent messages
          </h2>
          <p className="text-meta text-muted-foreground">Up to 10 messages. Some may have gone to an earlier URL.</p>
        </div>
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
        <MessageList key={revision} messages={messages.data} />
      )}
    </section>
  )
}
