// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { useRef, useState, type FormEvent, type KeyboardEvent, type ReactNode, type RefObject } from 'react'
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
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuLabel,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { ArrowDown, ArrowUp, ChevronDown, Paperclip, Pencil, X } from '@/components/ui/icon'
import { LocalStorageKey } from '@/enums/LocalStorageKey'
import { getLocalStorageItem, setLocalStorageItem } from '@/lib/local-storage'
import { messageComponents } from './AgentBlocks'
import { STATUS } from './catalog'
import { MAX_FILE_BYTES, MAX_FILES, TOO_MUCH, toUpload, withPaths, type Upload } from './files'
import type { QueuedMessage } from './messages'

export type ChatActions = {
  /** Sending rejects when the agent did not get the message, so the composer can hand it back. */
  send: (text: string, upload: Upload) => Promise<void>
  steer: (text: string, upload: Upload) => Promise<void>
  promote: (turn: string) => void
  /** Resolves to whether the text is the person's again: also when nobody can tell, so that it is not lost. */
  remove: (turn: string) => Promise<boolean>
  stop: () => Promise<void>
}
const textOf = (message: AppendMessage) =>
  message.content.flatMap((part) => (part.type === 'text' ? [part.text] : [])).join('\n')

// A new function here would make the chat rebuild and redraw every message on each render.
const asIs = (message: ThreadMessageLike) => message

const SEND_NOW = 'The agent reads this at its next step, without waiting for the turn to end'

type FollowUp = 'queue' | 'steer'
const FOLLOW_UPS: Record<FollowUp, { label: string; effect: string }> = {
  queue: { label: 'Queue', effect: 'Waits until the turn ends' },
  steer: { label: 'Send now', effect: 'Read at the next step' },
}
/** What Enter does while the agent works. The browser keeps the choice for every agent. */
function useFollowUp() {
  const [choice, setChoice] = useState<FollowUp>(() =>
    getLocalStorageItem(LocalStorageKey.AgentFollowUps) === 'steer' ? 'steer' : 'queue',
  )
  const choose = (value: string) => {
    setChoice(value as FollowUp)
    setLocalStorageItem(LocalStorageKey.AgentFollowUps, value)
  }
  return [choice, choose] as const
}

function QueuedMessages({
  queue,
  queueOnly,
  waiting,
  actions,
  takeBack,
}: {
  queue: QueuedMessage[]
  queueOnly: boolean
  waiting?: boolean
  actions: ChatActions
  takeBack: (item: QueuedMessage, edit: boolean) => Promise<void>
}) {
  const sendDisabled = useAuiState((state) => state.thread.isSendDisabled)
  const [taking, setTaking] = useState(false)
  const take = async (item: QueuedMessage, edit: boolean) => {
    setTaking(true)
    await takeBack(item, edit)
    setTaking(false)
  }
  return (
    <ul
      aria-label="Queued messages"
      className="mx-2 max-h-[16dvh] min-h-10 shrink-[3] divide-y divide-border overflow-y-auto rounded-t-control border border-b-0 border-border bg-muted text-meta"
    >
      {queue.map((item) => {
        const disabled = sendDisabled || taking || item.id === 'sending'
        return (
          <li key={item.id} className="flex items-center gap-1 px-2 py-1.5 sm:px-3">
            <span className="mr-1 shrink-0 text-muted-foreground">
              {waiting ? 'Waiting' : item.steering ? 'At the next step' : 'Next'}
            </span>
            <span className="min-w-0 flex-1 truncate py-1" title={item.text}>
              {item.text}
            </span>
            {(waiting || (!queueOnly && !item.steering)) && (
              <Button
                size="sm"
                variant="quiet"
                title={waiting ? undefined : SEND_NOW}
                disabled={disabled}
                onClick={() => actions.promote(item.id)}
              >
                Send now
              </Button>
            )}
            {item.editable && (
              <Button
                size="icon-sm"
                variant="quiet"
                aria-label="Edit message"
                title="Edit"
                disabled={disabled}
                onClick={() => void take(item, true)}
              >
                <Pencil />
              </Button>
            )}
            <Button
              size="icon-sm"
              variant="quiet"
              aria-label="Remove message"
              title="Remove"
              disabled={disabled}
              onClick={() => void take(item, false)}
            >
              <X />
            </Button>
          </li>
        )
      })}
    </ul>
  )
}

function Composer({
  inputRef,
  working,
  waiting,
  reachable,
  stopping,
  queues,
  queueOnly,
  queue,
  files,
  setFiles,
  attach,
  putBack,
  actions,
  settings,
}: {
  inputRef?: RefObject<HTMLTextAreaElement | null>
  working: boolean
  waiting?: boolean
  reachable?: boolean
  stopping?: boolean
  queues: boolean
  queueOnly: boolean
  queue: QueuedMessage[]
  files: File[]
  setFiles: (files: File[]) => void
  /** Moves the files into the message that is about to be sent. */
  attach: () => void
  putBack: (text: string) => void
  actions: ChatActions
  settings?: ReactNode
}) {
  const aui = useAui()
  const blocked = useAuiState((state) => state.thread.isSendDisabled || (state.composer.isEmpty && !files.length))
  const [followUp, setFollowUp] = useFollowUp()
  const [refused, setRefused] = useState(false)
  const ownField = useRef<HTMLTextAreaElement>(null)
  const field = inputRef ?? ownField
  const picker = useRef<HTMLInputElement>(null)
  const byEnter: FollowUp = queueOnly ? 'queue' : queues ? followUp : 'steer'
  const steers = working && byEnter === 'steer'

  const submit = (how = byEnter) => {
    const steer = working && !queueOnly && how === 'steer'
    if (blocked || (steer && !reachable)) return
    // A failed upload returns its files beside those attached meanwhile.
    if (files.length > MAX_FILES) return setRefused(true)
    if (files.length) attach()
    setRefused(false)
    aui.composer().send({ steer })
  }
  const onKeyDown = (event: KeyboardEvent) => {
    if (event.key !== 'Enter' || event.nativeEvent.isComposing) return
    const sendNow = event.shiftKey && (event.metaKey || event.ctrlKey)
    if (!sendNow && !event.altKey) return
    event.preventDefault()
    submit(sendNow || !queues || byEnter === 'queue' ? 'steer' : 'queue')
  }
  const add = (list: ArrayLike<File>) => {
    const added = Array.from(list)
    const fits = files.length + added.length <= MAX_FILES && added.every(({ size }) => size <= MAX_FILE_BYTES)
    setRefused(!fits)
    if (fits) setFiles([...files, ...added])
  }
  const takeBack = async ({ id, text }: QueuedMessage, edit: boolean) => {
    if ((await actions.remove(id)) && edit) putBack(text)
    // The button that had the focus is gone with its row.
    field.current?.focus()
  }

  return (
    <>
      {queue.length > 0 && (
        <QueuedMessages queue={queue} queueOnly={queueOnly} waiting={waiting} actions={actions} takeBack={takeBack} />
      )}
      <ComposerPrimitive.Root
        onSubmit={(event: FormEvent) => {
          event.preventDefault()
          submit()
        }}
        onDragOver={(event) => {
          if (event.dataTransfer.types.includes('Files')) event.preventDefault()
        }}
        onDrop={(event) => {
          if (!event.dataTransfer.files.length) return
          event.preventDefault()
          add(event.dataTransfer.files)
        }}
        className="agent-composer flex min-h-24 flex-col overflow-y-auto py-2"
      >
        {files.length > 0 && (
          <ul
            aria-label="Attached files"
            className="mb-2 flex max-h-[14dvh] min-h-9 shrink-[2] flex-wrap gap-1.5 overflow-y-auto p-1 text-meta"
          >
            {files.map((file, index) => (
              <li
                key={index}
                className="flex max-w-full items-center rounded-control border border-border bg-muted pl-2"
              >
                <span className="min-w-0 truncate">{file.name}</span>
                <Button
                  type="button"
                  size="icon-xs"
                  variant="quiet"
                  aria-label={'Remove ' + file.name}
                  onClick={() => {
                    setFiles(files.filter((item) => item !== file))
                    field.current?.focus()
                  }}
                >
                  <X />
                </Button>
              </li>
            ))}
          </ul>
        )}
        {refused && (
          <p role="alert" className="mb-2 text-meta text-destructive-foreground">
            {TOO_MUCH}
          </p>
        )}
        <ComposerPrimitive.Input
          ref={field}
          onKeyDown={onKeyDown}
          onPaste={(event) => {
            const clipboard = event.clipboardData
            // Cells and rich text come with a picture of themselves. A copied file comes with its name, but no HTML.
            const isText = clipboard.getData('text/plain') && clipboard.getData('text/html')
            if (!clipboard.files.length || isText) return
            event.preventDefault()
            add(clipboard.files)
          }}
          rows={2}
          maxRows={12}
          aria-label="Message"
          placeholder={working ? 'Add a follow-up' : 'Reply to your agent'}
          className="block max-h-[24dvh] min-h-8 w-full resize-none bg-transparent px-1.5 py-1 text-body leading-relaxed placeholder:text-muted-foreground focus:outline-none"
        />
        <div className="agent-composer-tools gap-1.5 sm:gap-2">
          <input
            ref={picker}
            type="file"
            multiple
            hidden
            aria-label="Files to attach"
            onChange={(event) => {
              add(event.target.files ?? [])
              // Otherwise the same file cannot be picked again.
              event.target.value = ''
            }}
          />
          <Button
            type="button"
            size="icon-sm"
            variant="outline"
            aria-label="Attach files"
            title="Attach files"
            onClick={() => picker.current?.click()}
          >
            <Paperclip />
          </Button>
          {settings}
          <div className="ml-auto flex">
            {working && (
              <Button
                type="button"
                variant="quiet-danger"
                size="sm"
                className="mr-2"
                disabled={stopping || !reachable}
                onClick={() => actions.stop()}
              >
                {stopping ? 'Stopping…' : 'Stop'}
              </Button>
            )}
            <Button
              type="submit"
              size="sm"
              className={working && queues && !queueOnly ? 'rounded-r-none' : undefined}
              disabled={blocked || (steers && !reachable)}
              title={steers ? SEND_NOW : undefined}
            >
              {working ? FOLLOW_UPS[byEnter].label : 'Send'}
              {!working && <ArrowUp aria-hidden />}
            </Button>
            {working && queues && !queueOnly && (
              <DropdownMenu>
                <DropdownMenuTrigger asChild>
                  <Button
                    type="button"
                    size="icon-sm"
                    aria-label="What Enter does"
                    className="rounded-l-none border-l border-l-primary-foreground/30"
                  >
                    <ChevronDown />
                  </Button>
                </DropdownMenuTrigger>
                <DropdownMenuContent align="end">
                  <DropdownMenuRadioGroup value={followUp} onValueChange={setFollowUp}>
                    <DropdownMenuLabel>Enter while the agent works</DropdownMenuLabel>
                    {Object.entries(FOLLOW_UPS).map(([value, { label, effect }]) => (
                      <DropdownMenuRadioItem key={value} value={value}>
                        <span className="grid">
                          {label}
                          <span className="text-meta text-muted-foreground">{effect}</span>
                        </span>
                      </DropdownMenuRadioItem>
                    ))}
                  </DropdownMenuRadioGroup>
                  <p className="px-2 py-1.5 text-meta text-muted-foreground">Alt+Enter does the other one.</p>
                </DropdownMenuContent>
              </DropdownMenu>
            )}
          </div>
        </div>
      </ComposerPrimitive.Root>
    </>
  )
}

export function AgentChat({
  messages,
  queues = true,
  queueOnly = false,
  queue,
  working,
  waiting,
  reachable,
  stopping,
  progress,
  actions,
  before,
  notice,
  settings,
  readOnly,
  inputRef,
  sendDisabled,
}: {
  messages: ThreadMessageLike[]
  /** Whether a message can wait for the current turn to end. */
  queues?: boolean
  /** After a Claude handoff, follow-ups wait for the active turn to finish. */
  queueOnly?: boolean
  queue: QueuedMessage[]
  working: boolean
  /** Whether the queued messages wait for the person, because the agent was stopped. */
  waiting?: boolean
  /** Whether the page knows which turn is running, so that Stop and Send now can reach it. */
  reachable?: boolean
  stopping?: boolean
  /** What the agent is doing now, shown under the last message. */
  progress?: string
  actions: ChatActions
  before?: ReactNode
  notice?: ReactNode
  /** Choices for the next message, beside the text field. */
  settings?: ReactNode
  readOnly?: boolean
  inputRef?: RefObject<HTMLTextAreaElement | null>
  sendDisabled?: boolean
}) {
  const [files, setFiles] = useState<File[]>([])
  /** What the message now being sent looked like before its files became paths. */
  const attached = useRef<{ text: string; upload: Upload }>(undefined)
  const attach = () => {
    const { composer } = runtime.thread
    const { text } = composer.getState()
    const upload = toUpload(files, crypto.randomUUID().slice(0, 8))
    attached.current = { text, upload }
    composer.setText(withPaths(text, upload))
    setFiles([])
  }
  /** Above what the person typed since, so that neither is lost. */
  const putBack = (text: string) => {
    const { composer } = runtime.thread
    composer.setText([text, composer.getState().text].filter(Boolean).join('\n\n'))
  }
  const deliver = async (send: ChatActions['send'], message: AppendMessage) => {
    const { text, upload } = attached.current ?? { text: textOf(message), upload: [] }
    attached.current = undefined
    try {
      await send(textOf(message), upload)
    } catch {
      putBack(text)
      setFiles((since) => [...upload.map(({ file }) => file), ...since])
    }
  }
  const runtime = useExternalStoreRuntime<ThreadMessageLike>({
    messages,
    convertMessage: asIs,
    isRunning: working,
    isSendDisabled: sendDisabled,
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
          className="min-h-0 flex-1 overflow-y-auto focus-visible:-outline-offset-2"
        >
          <div className="mx-auto grid max-w-3xl grid-cols-1 gap-5 px-4 py-5 [@media(max-height:600px)]:gap-2 [@media(max-height:600px)]:py-2">
            {before}
            <ThreadPrimitive.Messages components={messageComponents} />
            {/* Reserve the progress line so the conversation stays still when a turn ends. */}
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
        {/* Leave room for the conversation even when the queue, attachments and draft all grow. */}
        <div className="relative mx-auto flex max-h-[72%] w-full max-w-3xl flex-col px-3 pb-3">
          <ThreadPrimitive.ScrollToBottom asChild>
            <Button
              size="icon-sm"
              variant="outline"
              aria-label="Go to the latest message"
              className="absolute -top-10 left-1/2 -translate-x-1/2 rounded-full border-border-selected bg-card disabled:hidden"
            >
              <ArrowDown />
            </Button>
          </ThreadPrimitive.ScrollToBottom>
          <div className="flex min-h-0 flex-col overflow-y-auto p-1">
            {notice}
            {!readOnly && (
              <Composer
                inputRef={inputRef}
                {...{
                  queues,
                  queueOnly,
                  working,
                  waiting,
                  reachable,
                  stopping,
                  queue,
                  files,
                  setFiles,
                  attach,
                  putBack,
                  actions,
                }}
                settings={settings}
              />
            )}
          </div>
        </div>
      </ThreadPrimitive.Root>
    </AssistantRuntimeProvider>
  )
}
