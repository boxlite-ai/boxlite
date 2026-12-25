// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import type { FormEvent, ReactNode } from 'react'
import {
  AssistantRuntimeProvider,
  ComposerPrimitive,
  ThreadPrimitive,
  useAui,
  useAuiState,
  useExternalStoreRuntime,
  type AppendMessage,
  type ThreadMessageLike,
} from '@assistant-ui/react'
import { Button } from '@/components/ui/button'
import { ArrowDown } from '@/components/ui/icon'
import { messageComponents } from './AgentBlocks'
import { STATUS } from './catalog'
import type { QueuedMessage } from './messages'

export type ChatActions = {
  /** Sending rejects when the agent did not get the message, so the composer can hand it back. */
  send: (text: string) => Promise<void>
  steer: (text: string) => Promise<void>
  promote: (turn: string) => void
  stop: () => Promise<void>
}
const textOf = (message: AppendMessage) =>
  message.content.flatMap((part) => (part.type === 'text' ? [part.text] : [])).join('\n')

// A new function here would make the chat rebuild and redraw every message on each render.
const asIs = (message: ThreadMessageLike) => message

const SEND_NOW = 'The agent reads this at its next step, without waiting for the turn to end'

function Composer({
  working,
  reachable,
  stopping,
  queues,
  queue,
  actions,
}: {
  working: boolean
  reachable?: boolean
  stopping?: boolean
  queues: boolean
  queue: QueuedMessage[]
  actions: ChatActions
}) {
  const aui = useAui()
  const empty = useAuiState((state) => state.composer.isEmpty)
  const joins = working && !queues
  return (
    <>
      {queue.length > 0 && (
        <ul
          aria-label="Queued messages"
          className="mx-3 divide-y divide-border rounded-t-control border border-b-0 border-border bg-muted text-meta"
        >
          {queue.map((item) => (
            <li key={item.id} className="flex items-center gap-2 px-3 py-1.5">
              <span className="shrink-0 text-muted-foreground">{item.steering ? 'At the next step' : 'Next'}</span>
              <span className="min-w-0 flex-1 truncate py-1">{item.text}</span>
              {!item.steering && (
                <Button
                  size="sm"
                  variant="quiet"
                  title={SEND_NOW}
                  disabled={item.id === 'sending'}
                  onClick={() => actions.promote(item.id)}
                >
                  Send now
                </Button>
              )}
            </li>
          ))}
        </ul>
      )}
      <ComposerPrimitive.Root
        onSubmit={(event: FormEvent) => {
          event.preventDefault()
          if (!empty && (!joins || reachable)) aui.composer().send({ steer: joins })
        }}
        className="rounded-surface border border-border bg-card p-3 focus-within:border-border-selected"
      >
        <ComposerPrimitive.Input
          rows={2}
          maxRows={12}
          aria-label="Message"
          placeholder={working ? 'Add a follow-up' : 'Reply to your agent'}
          className="block w-full resize-none bg-transparent p-1 text-body placeholder:text-muted-foreground focus:outline-none"
        />
        <div className="mt-1 flex items-center justify-end gap-2">
          {working && (
            <>
              <Button
                type="button"
                variant="outline"
                size="sm"
                className="mr-auto"
                disabled={stopping || !reachable}
                onClick={() => actions.stop()}
              >
                {stopping ? 'Stopping…' : 'Stop'}
              </Button>
              {queues && (
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={empty || !reachable}
                  title={SEND_NOW}
                  onClick={() => aui.composer().send({ steer: true })}
                >
                  Send now
                </Button>
              )}
            </>
          )}
          <Button
            type="submit"
            size="sm"
            disabled={empty || (joins && !reachable)}
            title={joins ? SEND_NOW : undefined}
          >
            {joins ? 'Send now' : working ? 'Queue' : 'Send'}
          </Button>
        </div>
      </ComposerPrimitive.Root>
    </>
  )
}

export function AgentChat({
  messages,
  queues = true,
  queue,
  working,
  reachable,
  stopping,
  progress,
  actions,
  before,
  notice,
  readOnly,
}: {
  messages: ThreadMessageLike[]
  /** Whether a message can wait for the current turn to end. */
  queues?: boolean
  queue: QueuedMessage[]
  working: boolean
  /** Whether the page knows which turn is running, so that Stop and Send now can reach it. */
  reachable?: boolean
  stopping?: boolean
  /** What the agent is doing now, shown under the last message. */
  progress?: string
  actions: ChatActions
  before?: ReactNode
  notice?: ReactNode
  readOnly?: boolean
}) {
  const deliver = async (send: ChatActions['send'], message: AppendMessage) => {
    const text = textOf(message)
    try {
      await send(text)
    } catch {
      const { composer } = runtime.thread
      composer.setText([text, composer.getState().text].filter(Boolean).join('\n\n'))
    }
  }
  const runtime = useExternalStoreRuntime<ThreadMessageLike>({
    messages,
    convertMessage: asIs,
    isRunning: working,
    onNew: (message) => deliver(actions.send, message),
    onCancel: actions.stop,
    queue: {
      items: queue.map((item) => ({ id: item.id, prompt: item.text, parts: [{ type: 'text', text: item.text }] })),
      steerItems: [],
      enqueue: (message) => void deliver(actions.send, message),
      steer: (message) => void deliver(actions.steer, message),
      move: () => {},
      edit: () => {},
      remove: () => {},
    },
  })
  return (
    <AssistantRuntimeProvider runtime={runtime}>
      <ThreadPrimitive.Root className="flex min-h-0 flex-1 flex-col">
        <ThreadPrimitive.Viewport
          tabIndex={0}
          role="region"
          aria-label="Conversation"
          className="min-h-0 flex-1 overflow-y-auto focus-visible:outline-ring"
        >
          <div className="mx-auto grid max-w-3xl grid-cols-1 gap-6 px-4 py-6">
            {before}
            <ThreadPrimitive.Messages components={messageComponents} />
            {/* Keeps its height when empty, so the conversation does not jump as a turn starts or ends. */}
            <p role="status" className="flex h-5 items-center gap-2 text-meta text-muted-foreground">
              {progress && (
                <>
                  <span className={'size-2 rounded-full ' + STATUS.working.dot} />
                  {progress}…
                </>
              )}
            </p>
          </div>
        </ThreadPrimitive.Viewport>
        <div className="relative mx-auto w-full max-w-3xl px-4 pb-4">
          <ThreadPrimitive.ScrollToBottom asChild>
            <Button
              size="icon-sm"
              variant="outline"
              aria-label="Go to the latest message"
              className="absolute -top-10 left-1/2 -translate-x-1/2 bg-background disabled:hidden"
            >
              <ArrowDown />
            </Button>
          </ThreadPrimitive.ScrollToBottom>
          {notice}
          {!readOnly && <Composer {...{ queues, working, reachable, stopping, queue, actions }} />}
        </div>
      </ThreadPrimitive.Root>
    </AssistantRuntimeProvider>
  )
}
