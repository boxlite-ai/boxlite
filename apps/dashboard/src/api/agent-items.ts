// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { z } from 'zod'

// Field names and enums follow the item record in https://github.com/boxlite-ai/boxlite/issues/3856.
type ItemStatus = 'pending' | 'in_progress' | 'completed' | 'failed'
export type FileChange = { kind: 'add' | 'delete' | 'modify' | 'move'; path: string; old_path?: string; patch: string }
export type ToolCall = {
  kind: 'edit' | 'execute' | 'other'
  title: string
  input?: string
  output?: string
  changes?: FileChange[]
  /** What the person chose, when the tool asked them something. */
  answer?: string
  /** The person refused this call, so it did not run. */
  denied?: boolean
}
export type PlanEntry = { content: string; status: 'pending' | 'in_progress' | 'completed' | 'cancelled' }
type Body = { status?: ItemStatus; error?: string } & (
  | { type: 'user_message' | 'agent_message' | 'reasoning'; text: string }
  | { type: 'tool_call'; tool: ToolCall }
  | { type: 'plan'; plan: PlanEntry[] }
  | { type: 'plan'; text: string }
  | { type: 'compaction'; text?: string }
  | { type: 'error' }
  | { type: 'unknown'; name: string; text: string }
)
export type AgentItem = Body & { id: string }
type Kinds = Map<unknown, z.ZodType<Body[]>>

const statuses = new Map<string, ItemStatus>([
  ['streaming', 'pending'],
  ['running', 'in_progress'],
  ['inProgress', 'in_progress'],
  ['completed', 'completed'],
  ['exited', 'completed'],
  ['error', 'failed'],
  ['failed', 'failed'],
  ['declined', 'failed'],
  ['timeout', 'failed'],
  ['killed', 'failed'],
])
const status = z
  .string()
  .transform((value) => statuses.get(value))
  .optional()
const failure = z.object({ message: z.string() }).transform((error) => error.message)
const list = z.array(z.unknown())
function describePart(part: unknown): string {
  if (typeof part === 'string') return part
  if (Array.isArray(part)) return part.map(describePart).join('\n')
  if (!part || typeof part !== 'object') return ''
  if ('text' in part && typeof part.text === 'string') return part.text
  return JSON.stringify(part, null, 2).slice(0, 12000)
}
const show = (value: unknown) => (value == null ? undefined : describePart(value) || undefined)
const message = (type: 'user_message' | 'agent_message' | 'reasoning', text: string): Body[] =>
  text.trim() ? [{ type, text }] : []

/** The first line, short enough for a row label. */
export function headline(text: string) {
  const [line] = text.trim().split('\n', 1)
  return line === text.trim() && line.length <= 200 ? line : line.slice(0, 200) + ' …'
}
function command(line: string, state: { status?: ItemStatus; exit?: number | null; output?: string; error?: string }) {
  const title = headline(line)
  const tool: ToolCall = {
    kind: 'execute',
    title,
    input: title === line.trim() ? undefined : line,
    output: state.output,
  }
  return [
    { type: 'tool_call', status: state.exit ? 'failed' : state.status, error: state.error, tool },
  ] satisfies Body[]
}
function edit(changes: FileChange[], status?: ItemStatus, error?: string): Body[] {
  const title = changes.length === 1 ? changes[0].path : `${changes.length} files`
  return [{ type: 'tool_call', status, error, tool: { kind: 'edit', title, changes } }]
}

/** Some records carry the whole file instead of a patch. */
function wholeFile(kind: 'add' | 'delete', path: string, text: string): FileChange {
  const sign = kind === 'add' ? '+' : '-'
  const lines = text.replace(/\n$/, '').split('\n')
  const hunk = kind === 'add' ? `@@ -0,0 +1,${lines.length} @@` : `@@ -1,${lines.length} +0,0 @@`
  return { kind, path, patch: text && [hunk, ...lines.map((line) => sign + line)].join('\n') }
}

const openCodeFile = z
  .object({ file: z.string(), patch: z.string().catch(''), status: z.enum(['added', 'deleted', 'modified']) })
  .transform(({ file, patch, status }): FileChange => {
    const kind = ({ added: 'add', deleted: 'delete', modified: 'modify' } as const)[status]
    // The row already names the file, so start at the first hunk.
    return { kind, path: file, patch: patch.slice(Math.max(patch.search(/^@@/m), 0)) }
  })
const openCodeTodo = z.object({
  content: z.string(),
  status: z.enum(['pending', 'in_progress', 'completed', 'cancelled']),
})
// Any tool can write metadata, so a shape we do not know leaves an ordinary tool call.
const openCodeMetadata = z
  .object({
    files: z.array(openCodeFile).min(1).optional().catch(undefined),
    todos: z.array(openCodeTodo).optional().catch(undefined),
    exit: z.number().optional().catch(undefined),
    answers: z.array(z.array(z.string())).optional().catch(undefined),
  })
  .catch({})
// OpenCode 2.2.2 marks a refusal only by this message.
const DENIED = 'The user declined this tool call'
const openCodeInput = z
  .object({
    command: z.string().optional().catch(undefined),
    code: z.string().optional().catch(undefined),
    path: z.string().optional().catch(undefined),
    content: z.string().optional().catch(undefined),
    questions: z
      .array(z.object({ question: z.string() }))
      .min(1)
      .optional()
      .catch(undefined),
  })
  .catch({})
const openCodeTool = z
  .object({
    name: z.string(),
    state: z.object({
      status,
      input: z.unknown().optional(),
      content: z.unknown().optional(),
      error: failure.optional(),
      metadata: openCodeMetadata.optional(),
    }),
  })
  .transform(({ name, state }): Body[] => {
    const { status, error, metadata = {} } = state
    const input = openCodeInput.parse(state.input)
    const output = show(state.content)
    if (metadata.todos) return [{ type: 'plan', status, plan: metadata.todos }]
    if (error === DENIED) {
      const title = headline(input.command ?? input.code ?? [name, input.path].filter(Boolean).join(' '))
      return [{ type: 'tool_call', status, tool: { kind: 'other', title, denied: true } }]
    }
    if (metadata.files) return edit(metadata.files, status, error)
    if (name === 'write' && input.path && input.content && status !== 'failed')
      return edit([wholeFile('add', input.path, input.content)], status, error)
    const line = input.command ?? input.code
    if (line) return command(line, { status, error, output, exit: metadata.exit })
    if (input.questions) {
      const title = headline(input.questions[0].question)
      const answer = metadata.answers?.flat().join(', ')
      return [{ type: 'tool_call', status, error, tool: { kind: 'other', title, answer } }]
    }
    const title = headline([name, input.path].filter(Boolean).join(' '))
    return [{ type: 'tool_call', status, error, tool: { kind: 'other', title, input: show(state.input), output } }]
  })

const assistantParts: Kinds = new Map<unknown, z.ZodType<Body[]>>([
  ['text', z.object({ text: z.string() }).transform(({ text }) => message('agent_message', text))],
  ['reasoning', z.object({ text: z.string() }).transform(({ text }) => message('reasoning', text))],
  ['tool', openCodeTool],
])

const WRAPPED = /^\/\S*sh -l?c ((?:'[^']*'|"(?:\\[\s\S]|[^"\\])*"|\\[\s\S]|[^\s'"\\])+)$/
/** Codex records the shell it used around each command. Show the command as the agent wrote it. */
function unwrapShell(line: string) {
  const word = WRAPPED.exec(line)?.[1]
  if (!word) return line
  return word.replace(
    /'([^']*)'|"((?:\\[\s\S]|[^"\\])*)"|\\([\s\S])/g,
    (_, single?: string, double?: string, escaped?: string) =>
      single ?? double?.replace(/\\([$`"\\])/g, '$1') ?? escaped ?? '',
  )
}
const codexChange = z
  .object({
    path: z.string(),
    diff: z.string(),
    kind: z.object({ type: z.enum(['add', 'delete', 'update']), move_path: z.string().nullish() }),
  })
  .transform(({ path, diff, kind: { type, move_path: to } }): FileChange => {
    if (type !== 'update') return wholeFile(type, path, diff)
    if (!to) return { kind: 'modify', path, patch: diff }
    const note = `\n\nMoved to: ${to}`
    return { kind: 'move', path: to, old_path: path, patch: diff.endsWith(note) ? diff.slice(0, -note.length) : diff }
  })

// OpenCode 2.2.2 and Codex 0.177.4 share this table, because their record types do not clash.
const records: Kinds = new Map<unknown, z.ZodType<Body[]>>([
  [
    'user',
    z.object({ text: z.string().optional(), content: list.optional() }).transform(({ text, content }, context) => {
      if (text === undefined && !content) context.addIssue('No message')
      return message('user_message', text ?? describePart(content))
    }),
  ],
  [
    'assistant',
    z
      .object({ text: z.string().optional(), content: list.optional(), error: failure.optional() })
      .transform(({ text, content, error }, context): Body[] => {
        if (text === undefined && !content && !error) context.addIssue('No message')
        const parts = (content ?? []).flatMap((part) => convert(assistantParts, part))
        return [
          ...message('agent_message', text ?? ''),
          ...parts,
          ...(error ? [{ type: 'error' as const, error }] : []),
        ]
      }),
  ],
  [
    'shell',
    z
      .object({
        command: z.string(),
        status,
        exit: z.number().optional(),
        output: z.object({ output: z.string() }).optional(),
      })
      .transform((shell) => command(shell.command, { ...shell, output: shell.output?.output })),
  ],
  [
    'compaction',
    z
      .object({ status, summary: z.string().optional(), error: failure.optional() })
      .transform(({ status, summary, error }) => [{ type: 'compaction' as const, status, text: summary, error }]),
  ],
  [
    'idle',
    z
      .object({ error: failure.optional() })
      .transform(({ error }) => (error ? [{ type: 'error' as const, error }] : [])),
  ],
  [
    'reasoning',
    z
      .object({ summary: list.default([]), content: list.default([]) })
      .transform(({ summary, content }) =>
        message('reasoning', (summary.length ? summary : content).map(describePart).join('\n\n')),
      ),
  ],
  ['plan', z.object({ text: z.string() }).transform(({ text }) => [{ type: 'plan' as const, text }])],
  [
    'commandExecution',
    z
      .object({
        command: z.string(),
        status,
        aggregatedOutput: z.string().nullish(),
        exitCode: z.number().nullish(),
      })
      .transform((run) =>
        command(unwrapShell(run.command), {
          status: run.status,
          exit: run.exitCode,
          output: run.aggregatedOutput ?? undefined,
        }),
      ),
  ],
  [
    'fileChange',
    z
      .object({ changes: z.array(codexChange).min(1), status })
      .transform(({ changes, status }) => edit(changes, status)),
  ],
  [
    'mcpToolCall',
    z
      .object({
        server: z.string(),
        tool: z.string(),
        status,
        arguments: z.unknown().optional(),
        result: z.object({ content: z.unknown().optional() }).nullish(),
        error: failure.nullish(),
      })
      .transform((call): Body[] => {
        const title = headline(`${call.server}.${call.tool}`)
        const tool: ToolCall = { kind: 'other', title, input: show(call.arguments), output: show(call.result?.content) }
        return [{ type: 'tool_call', status: call.status, error: call.error ?? undefined, tool }]
      }),
  ],
  [
    'dynamicToolCall',
    z
      .object({ tool: z.string(), status, arguments: z.unknown().optional(), contentItems: z.unknown().optional() })
      .transform(({ tool, status, arguments: input, contentItems }): Body[] => {
        const call: ToolCall = { kind: 'other', title: headline(tool), input: show(input), output: show(contentItems) }
        return [{ type: 'tool_call', status, tool: call }]
      }),
  ],
  [
    'webSearch',
    z
      .object({ query: z.string() })
      .transform(({ query }): Body[] => [
        { type: 'tool_call', tool: { kind: 'other', title: headline('Web search: ' + query) } },
      ]),
  ],
  // OpenCode tells the model about its own settings, such as a new date. Nobody said this.
  ['system', z.object({ text: z.string() }).transform(() => [])],
  // OpenCode's own words to the model, such as after a restart. The description is meant for people.
  [
    'synthetic',
    z
      .object({ description: z.string(), text: z.string() })
      .transform(({ description, text }): Body[] => [{ type: 'unknown', name: headline(description), text }]),
  ],
  ['contextCompaction', z.object({}).transform(() => [{ type: 'compaction' as const }])],
])

// The Box writes these records, so a missing or mistyped field falls back to the raw text.
function convert(kinds: Kinds, record: unknown): Body[] {
  const type = record && typeof record === 'object' && 'type' in record ? record.type : undefined
  const parsed = kinds.get(type)?.safeParse(record)
  if (parsed?.success) return parsed.data
  const name = typeof type === 'string' ? headline(type) : 'Record'
  return [{ type: 'unknown', name, text: JSON.stringify(record, null, 2) ?? String(record) }]
}

/** One turn's native records as items, oldest first. Ids are stable because a turn only grows. */
export function toItems(turn: readonly unknown[]): AgentItem[] {
  const items = turn.flatMap((record, i) => convert(records, record).map((body, j) => ({ ...body, id: `${i}:${j}` })))
  // OpenCode repeats the whole list on every update.
  const lists = items.filter((item) => 'plan' in item)
  return items.filter((item) => !('plan' in item) || item === lists.at(-1))
}
