// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import type { ThreadMessageLike } from '@assistant-ui/react'
import { z } from 'zod'
import type { LiveText } from '@/api/agent-live'
import type { AgentRequest, AgentTurn, HistoryPage } from '@/api/agents'
import { toItems, type AgentItem, type FileChange, type PlanEntry } from '@/api/agent-items'

/** What the transcript draws besides text. Each travels as one assistant-ui tool call. */
export type Block =
  | { type: 'plan'; steps: PlanEntry[] }
  | { type: 'patch'; kind: FileChange['kind']; path: string; oldPath?: string; patch: string }
  | { type: 'run'; title: string; detail: string; state: RunState }
  | { type: 'answered'; question: string; answer: string }
  | { type: 'error'; text: string }
  | { type: 'stopped' }
  | { type: 'approval'; request: string; tool: string; detail: string }
  | { type: 'question'; request: string; text: string; fields: QuestionField[] }

export type RunState = 'running' | 'waiting' | 'stopped' | 'denied' | 'failed' | 'done'

type Part = Exclude<ThreadMessageLike['content'], string>[number]
const block = (id: string, value: Block): Part => ({
  type: 'tool-call',
  toolCallId: id,
  toolName: value.type,
  args: value as never,
  result: 'shown',
})

export const errorMessage = (id: string, text: string): ThreadMessageLike => ({
  id,
  role: 'assistant',
  content: [block(id, { type: 'error', text })],
})

export const userMessage = (id: string, text: string): ThreadMessageLike => ({
  id,
  role: 'user',
  content: [{ type: 'text', text }],
})

/** `halted` says what holds an unfinished step: a request to the person, or a stop. */
function itemParts(item: AgentItem, id: string, halted?: 'waiting' | 'stopped'): Part[] {
  switch (item.type) {
    case 'user_message':
      return []
    case 'agent_message':
      return [{ type: 'text', text: item.text }]
    case 'reasoning':
      return [{ type: 'reasoning', text: item.text }]
    case 'plan':
      return 'plan' in item ? [block(id, { type: 'plan', steps: item.plan })] : [{ type: 'text', text: item.text }]
    case 'error':
      return [block(id, { type: 'error', text: item.error ?? 'The agent reported an error.' })]
    case 'compaction':
      return [block(id, { type: 'run', title: 'Shortened earlier messages', detail: item.text ?? '', state: 'done' })]
    case 'unknown':
      return [block(id, { type: 'run', title: item.name, detail: item.text, state: 'done' })]
    case 'tool_call': {
      const { title, input, output, changes, answer, denied } = item.tool
      if (answer) return [block(id, { type: 'answered', question: title, answer })]
      if (denied) return [block(id, { type: 'run', title, detail: '', state: 'denied' })]
      const unfinished = item.status === 'in_progress' || item.status === 'pending'
      const state =
        halted === 'stopped' && (unfinished || item.status === 'failed')
          ? 'stopped'
          : unfinished
            ? (halted ?? 'running')
            : item.status === 'failed'
              ? 'failed'
              : 'done'
      if (state !== 'failed' && state !== 'stopped' && changes?.some((change) => change.patch))
        return changes.map((change, i) => block(`${id}:${i}`, { type: 'patch', ...change, oldPath: change.old_path }))
      const detail = [item.error, input, output].filter(Boolean).join('\n\n')
      return [block(id, { type: 'run', title, detail, state })]
    }
  }
}

/** The short form, one resource a line. Anything else is shown in full, so an approval never hides what it is for. */
const permission = z
  .object({ resources: z.array(z.string()).min(1) })
  .strict()
  .refine(({ resources }) => resources.length === 1 || !resources.some((resource) => /[\r\n]/.test(resource)))
const formField = z
  .object({
    key: z.string(),
    type: z.string().optional(),
    title: z.string().optional(),
    description: z.string().optional(),
    custom: z.boolean().optional(),
    options: z
      .array(z.object({ value: z.string(), label: z.string().optional(), description: z.string().optional() }))
      .default([]),
  })
  .transform(({ key, type, title, description, custom, options }) => ({
    key,
    text: description ?? title ?? '',
    several: type !== undefined && type !== 'string',
    // A question without choices can only be answered in words.
    custom: custom === true || !options.length,
    options: options.map((option) => ({ ...option, label: option.label ?? option.value })),
  }))
export type QuestionField = z.output<typeof formField>

function requestPart({ id, kind }: AgentRequest): Part {
  if (kind.type !== 'permission')
    return block(id, {
      type: 'question',
      request: id,
      text: kind.text || 'The agent needs an answer.',
      fields: z.array(formField).safeParse(kind.schema).data ?? [],
    })
  const resources = permission.safeParse(kind.arguments)
  const detail = resources.success ? resources.data.resources.join('\n') : JSON.stringify(kind.arguments ?? {}, null, 2)
  return block(id, { type: 'approval', request: id, tool: kind.tool ?? 'tool', detail })
}

/** What OpenCode records for each command that a stop ended. */
const INTERRUPTED = 'Tool execution interrupted'

/** History pages are newest first; a conversation reads oldest first. */
export function toMessages(pages: HistoryPage[], turn?: AgentTurn): ThreadMessageLike[] {
  const turns = pages.flatMap((page) => page.items).reverse()
  const shown = turns.flatMap((entry) => {
    const messages: ThreadMessageLike[] = []
    const asking = turn?.id === entry.id && !!turn.requests?.length
    const stopped = entry.status === 'cancelled'
    const say = (text: string) => messages.push(userMessage(`${entry.id}:${messages.length}`, text))
    let reply: Part[] = []
    const flush = () => {
      if (reply.length) messages.push({ id: `${entry.id}:${messages.length}`, role: 'assistant', content: reply })
      reply = []
    }
    // The agent records an error after a stop or a denial, which is not one to the person who chose it.
    const items = toItems(entry.items).filter((item, i, all) => {
      const before = all[i - 1]
      return item.type !== 'error' || !(stopped || (before?.type === 'tool_call' && before.tool.denied))
    })
    // The question card below says the same as the tool call that raised it.
    const questions = asking ? turn.requests?.map((request) => request.kind.text) : []
    const asked = (item: AgentItem) => item.type === 'tool_call' && questions?.includes(item.tool.title)
    const lastTool = items.filter((item) => item.type === 'tool_call').at(-1)
    // A step that failed by itself before the stop stays failed. Codex gives no reason, so there only the last one counts.
    const cut = (item: AgentItem) =>
      item.status !== 'failed' || item.error === INTERRUPTED || (item === lastTool && !item.error)
    if (items[0]?.type !== 'user_message' && entry.input?.text) say(entry.input.text)
    for (const item of items) {
      // A turn holds more than one of these when someone added to it while the agent worked.
      if (item.type === 'user_message') {
        flush()
        say(item.text)
      } else if (!asked(item)) {
        const halted = asking ? 'waiting' : stopped && cut(item) ? 'stopped' : undefined
        reply.push(...itemParts(item, `${entry.id}:${item.id}`, halted))
      }
    }
    if (stopped) reply.push(block(entry.id + ':stopped', { type: 'stopped' }))
    const latest = turn?.id === entry.id ? turn : undefined
    // Some failures are in the status only, not among the saved records.
    if ((latest ?? entry).status === 'failed' && !toItems(entry.items).some((item) => item.type === 'error')) {
      const text = latest?.result?.error || 'The agent could not finish.'
      reply.push(block(entry.id + ':failed', { type: 'error', text }))
    }
    reply.push(...(latest?.requests ?? []).map(requestPart))
    flush()
    return messages
  })
  // The agent waits for an answer, even while its history cannot be read.
  if (turn?.requests?.length && !turns.some((entry) => entry.id === turn.id))
    shown.push({ id: `${turn.id}:asking`, role: 'assistant', content: turn.requests.map(requestPart) })
  return shown
}

/** Adds the text still being written, until a saved reply has it. One OpenCode run can answer several turns. */
export function withLive(messages: ThreadMessageLike[], live: LiveText[]): ThreadMessageLike[] {
  const saved = messages
    .filter(({ role }) => role === 'assistant')
    .flatMap(({ content }) => (typeof content === 'string' ? [] : content))
    .flatMap((part) => (part.type === 'text' ? [part.text] : []))
  const parts = live.flatMap(({ text }): Part[] => {
    const written = text.replace(/^… /, '').trim()
    return written && !saved.some((item) => item.includes(written)) ? [{ type: 'text', text }] : []
  })
  if (!parts.length) return messages
  const last = messages.at(-1)
  if (last?.role !== 'assistant' || typeof last.content === 'string')
    return [...messages, { id: 'live', role: 'assistant', content: parts }]
  // The note that a turn was stopped stays below what the agent had written.
  const end = last.content.at(-1)
  const at = last.content.length - (end?.type === 'tool-call' && end.toolName === 'stopped' ? 1 : 0)
  return [
    ...messages.slice(0, -1),
    { ...last, content: [...last.content.slice(0, at), ...parts, ...last.content.slice(at)] },
  ]
}

const queued = z.object({
  id: z.string(),
  text: z.string().optional(),
  payload: z.object({ text: z.string() }).optional(),
  delivery: z.string().optional(),
})
/** A steering message goes to the agent at its next step; the others wait for the turn to end. */
export type QueuedMessage = { id: string; text: string; steering?: boolean }
export function toQueue(pages: HistoryPage[]): QueuedMessage[] {
  const known = new Set(pages.flatMap((page) => page.items.map((turn) => turn.id)))
  return (pages[0]?.queue ?? []).flatMap((entry) => {
    const item = queued.safeParse(entry).data
    if (!item || known.has(item.id)) return []
    const text = item.text ?? item.payload?.text ?? 'Queued message'
    return [{ id: item.id, text, steering: item.delivery === 'steer' }]
  })
}

const said = (messages: ThreadMessageLike[], queue: QueuedMessage[]) => [
  ...messages.flatMap(({ id, role, content }) => {
    const [part] = role === 'user' && typeof content !== 'string' ? content : []
    return id && part?.type === 'text' ? [{ id, text: part.text }] : []
  }),
  ...queue,
]
/** What the person had said before they sent `text`, to tell when the agent's records have it too. */
export type Sending = { text: string; as: 'message' | 'queued' | 'steering'; before: string[]; turn: string }
export const saidIds = (messages: ThreadMessageLike[], queue: QueuedMessage[]) =>
  said(messages, queue).map(({ id }) => id)
export const hasArrived = (
  { text, before }: Pick<Sending, 'text' | 'before'>,
  messages: ThreadMessageLike[],
  queue: QueuedMessage[],
) => said(messages, queue).some((item) => item.text === text && !before.includes(item.id))
