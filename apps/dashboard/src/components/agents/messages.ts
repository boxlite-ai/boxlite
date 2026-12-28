// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import type { ThreadMessageLike } from '@assistant-ui/react'
import { z } from 'zod'
import type { LiveText } from '@/api/agent-live'
import { isEnded, type History } from '@/api/agent-history'
import { describeTool, NO_REASON } from '@/api/agent-items'
import type { AgentItem, AgentRequest, AgentTurn, FileChange, PlanEntry } from '@/api/agents'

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

const SHORTENED = 'BoxLite shortened this because it is too long to show in full.'

/** `halted` says what holds an unfinished step: a request to the person, or a stop. */
function itemParts(item: AgentItem, id: string, halted?: 'waiting' | 'stopped'): Part[] {
  const shortened = item.truncated ? SHORTENED : undefined
  switch (item.type) {
    case 'user_message':
      return []
    case 'agent_message':
    case 'reasoning': {
      if (item.error) return [block(id, { type: 'error', text: item.error.message })]
      if (!item.text?.trim()) return []
      const text = [item.text, shortened].filter(Boolean).join('\n\n')
      return [{ type: item.type === 'reasoning' ? 'reasoning' : 'text', text }]
    }
    case 'plan':
      return [block(id, { type: 'plan', steps: item.plan ?? [] })]
    case 'compaction': {
      const state = item.status === 'failed' ? 'failed' : 'done'
      return [block(id, { type: 'run', title: 'Shortened earlier messages', detail: item.error?.message ?? '', state })]
    }
    case 'tool_call': {
      const { title, input, output, changes, answer, denied, error } = describeTool(item)
      if (answer) return [block(id, { type: 'answered', question: title, answer })]
      if (denied) return [block(id, { type: 'run', title, detail: '', state: 'denied' })]
      const unfinished = isUnfinished(item)
      const state =
        halted === 'stopped' && (unfinished || item.status === 'failed')
          ? 'stopped'
          : unfinished
            ? (halted ?? 'running')
            : item.status === 'failed'
              ? 'failed'
              : 'done'
      if (state !== 'failed' && state !== 'stopped' && changes.some((change) => change.patch))
        return changes.map((change, i) => block(`${id}:${i}`, { type: 'patch', ...change }))
      const detail = [error, input, output, shortened].filter(Boolean).join('\n\n')
      return [block(id, { type: 'run', title, detail, state })]
    }
  }
}
const isUnfinished = ({ status }: AgentItem) => status === 'pending' || status === 'in_progress'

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

/** The items of one turn, oldest first. */
type Group = { id: string | null; turn?: AgentTurn; items: AgentItem[] }
function byTurn({ items, turns }: Conversation): Group[] {
  const known = new Map(turns.map((turn) => [turn.id, turn]))
  const groups: Group[] = []
  for (const item of [...items].reverse()) {
    const last = groups.at(-1)
    if (last && last.id === item.turn_id) last.items.push(item)
    else groups.push({ id: item.turn_id, turn: known.get(item.turn_id ?? ''), items: [item] })
  }
  return groups
}

/** Whether the turn itself was cut short here, rather than the turn it joined. */
function wasCut(item: AgentItem) {
  if (item.status === 'completed') return false
  if (item.type !== 'tool_call') return true
  const { denied, interrupted, error, output } = describeTool(item)
  // A command that ended by itself has output, even when OpenCode gives no other reason.
  return denied || interrupted || (!error && !output)
}
/**
 * A message that joins a running OpenCode turn begins a turn of its own, and both end the same way.
 * Only the last of them says how. In Codex the message stays in the turn, so its ID differs.
 */
function endsWithNext({ turn, items }: Group, next?: Group) {
  return (
    !!next?.turn &&
    next.items[0].id === next.id &&
    next.turn.status === turn?.status &&
    next.turn.error === turn.error &&
    !items.some(wasCut)
  )
}

type Conversation = Pick<History, 'items' | 'turns'>
/** The history is newest first; a conversation reads oldest first. */
export function toMessages(history: Conversation, requests: AgentRequest[] = []): ThreadMessageLike[] {
  // A question card below says the same as the unfinished tool call that raised it.
  const questions = requests.map(({ kind }) => kind.text)
  const asks = (item: AgentItem) => isUnfinished(item) && questions.includes(describeTool(item).title)
  const shown = byTurn(history).flatMap((group, i, groups) => {
    const { id, turn } = group
    const messages: ThreadMessageLike[] = []
    const stopped = turn?.status === 'cancelled'
    let reply: Part[] = []
    let replyId = ''
    const add = (part: string, parts: Part[]) => {
      if (!reply.length) replyId = `${id}:${part}`
      reply.push(...parts)
    }
    const flush = () => {
      if (reply.length) messages.push({ id: replyId, role: 'assistant', content: reply })
      reply = []
    }
    // OpenCode repeats the whole list on every update.
    const plan = group.items.filter((item) => item.type === 'plan').at(-1)
    const items = group.items.filter((item, i, all) => {
      if (item.type === 'plan') return item === plan
      // The agent records an error after a stop or a denial, which is not one to the person who chose it.
      const before = all[i - 1]
      const chosen = stopped || (before?.type === 'tool_call' && describeTool(before).denied)
      return item.type !== 'agent_message' || !item.error || !chosen
    })
    const lastTool = items.filter((item) => item.type === 'tool_call').at(-1)
    // A step that failed by itself before the stop stays failed. Without a reason, only the last one counts.
    const cut = (item: AgentItem) => {
      if (item.status !== 'failed' || item.type !== 'tool_call') return true
      const unexplained = item.error ? item.error.message === NO_REASON : !item.tool?.output
      return describeTool(item).interrupted || (item === lastTool && unexplained)
    }
    for (const item of items) {
      // A turn holds more than one of these when someone added to it while the agent worked.
      if (item.type === 'user_message') {
        flush()
        const text = [item.text, item.truncated && SHORTENED].filter(Boolean).join('\n\n')
        if (text.trim()) messages.push(userMessage(`${id}:${item.id}`, text))
      } else if (item.type !== 'tool_call' || !asks(item)) {
        const halted = stopped && cut(item) ? 'stopped' : requests.length && !isEnded(turn) ? 'waiting' : undefined
        add(item.id, itemParts(item, `${id}:${item.id}`, halted))
      }
    }
    if (!endsWithNext(group, groups[i + 1])) {
      if (stopped) add('stopped', [block(id + ':stopped', { type: 'stopped' })])
      // Some failures are in the turn only, not among its items.
      if (turn?.status === 'failed' && !items.some((item) => item.type === 'agent_message' && item.error))
        add('failed', [block(id + ':failed', { type: 'error', text: turn.error || 'The agent could not finish.' })])
    }
    flush()
    return messages
  })
  if (!requests.length) return shown
  // The agent waits for an answer, even while its history cannot be read.
  const cards = requests.map(requestPart)
  const last = shown.at(-1)
  return last?.role === 'assistant' && typeof last.content !== 'string'
    ? [...shown.slice(0, -1), { ...last, content: [...last.content, ...cards] }]
    : [...shown, { id: `${requests[0].id}:asking`, role: 'assistant', content: cards }]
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

/** A steering message goes to the agent at its next step; the others wait for the turn to end. */
export type QueuedMessage = { id: string; text: string; steering?: boolean; editable?: boolean }
/** The agent can list a longer message shortened, and an edit must not lose the rest. */
const MAX_EDIT_BYTES = 20 * 1024
const isEditable = (text: string | null) => !!text && new TextEncoder().encode(text).length <= MAX_EDIT_BYTES
/**
 * In the order they run; the API lists the newest first. It does not tell the two kinds apart, so
 * `steered` names the ones this page sent on.
 */
export function toQueue({ turns }: Conversation, steered: ReadonlySet<string> = new Set()): QueuedMessage[] {
  return turns
    .filter(({ status }) => status === 'queued')
    .reverse()
    .map(({ id, text }) => ({
      id,
      text: text || 'Queued message',
      steering: steered.has(id),
      editable: isEditable(text),
    }))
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
