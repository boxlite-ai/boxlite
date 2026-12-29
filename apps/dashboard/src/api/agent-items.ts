// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { z } from 'zod'
import type { AgentItem, FileChange } from './agents'

/** A tool call in the words of the page. */
export type ToolCall = {
  title: string
  input?: string
  output?: string
  /** Files with a patch to draw. */
  changes: { kind: FileChange['kind']; path: string; oldPath?: string; patch: string }[]
  /** What the person chose, when the tool asked them something. */
  answer?: string
  /** The person refused this call, so it did not run. */
  denied: boolean
  /** A stop ended this call. */
  interrupted: boolean
  error?: string
}

// The agents mark these ends only by a fixed message.
const DENIED = ['The user declined this tool call', 'Codex declined this call']
const INTERRUPTED = ['Tool execution interrupted', 'Codex call interrupted']
/** Codex tells no more than this, and the output of the call says why. */
export const NO_REASON = 'Codex call failed'

/** The first line, short enough for a row label. */
export function headline(text: string) {
  const [line] = text.trim().split('\n', 1)
  return line === text.trim() && line.length <= 200 ? line : line.slice(0, 200) + ' …'
}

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

/** Some changes carry the whole file instead of a patch. */
function wholeFile(kind: 'add' | 'delete', text: string) {
  const sign = kind === 'add' ? '+' : '-'
  const lines = text.replace(/\n$/, '').split('\n')
  const hunk = kind === 'add' ? `@@ -0,0 +1,${lines.length} @@` : `@@ -1,${lines.length} +0,0 @@`
  return text && [hunk, ...lines.map((line) => sign + line)].join('\n')
}
const NEW_FILE = /^@@ -0,0 /m
const NO_FILE = /^@@ -\S+ \+0,0 @@/m
function drawnChange({ kind, path, old_path, patch }: FileChange): ToolCall['changes'][number] {
  const change = { kind, path, oldPath: old_path ?? undefined }
  if (!patch) return { ...change, patch: '' }
  if ((kind === 'add' && !NEW_FILE.test(patch)) || (kind === 'delete' && !NO_FILE.test(patch)))
    return { ...change, patch: wholeFile(kind, patch) }
  // Codex repeats the new path of a moved file under its patch.
  const note = `\n\nMoved to: ${path}`
  const lines = patch.endsWith(note) ? patch.slice(0, -note.length) : patch
  // The row already names the file, so start at the first hunk.
  return { ...change, patch: lines.slice(Math.max(lines.search(/^@@/m), 0)) }
}

const text = z.string().optional().catch(undefined)
// Any tool can take any input, so a shape we do not know leaves an ordinary tool call.
const toolInput = z
  .object({
    command: text,
    code: text,
    path: text,
    content: text,
    questions: z
      .array(z.object({ question: z.string() }))
      .min(1)
      .optional()
      .catch(undefined),
  })
  .catch({})
const show = (value: unknown) =>
  value == null ? undefined : typeof value === 'string' ? value : JSON.stringify(value, null, 2).slice(0, 12000)

/** OpenCode 2.2.2 saves the answers of the person in one sentence: `"question"="answer", …`. */
function answersIn(output: string, questions: string[]) {
  let rest = output
  const answers = questions.map((question, i) => {
    const name = `"${question}"="`
    const start = rest.indexOf(name)
    const end = rest.indexOf(i + 1 < questions.length ? `", "${questions[i + 1]}"="` : '". You can now', start)
    if (start < 0 || end < 0) return undefined
    const answer = rest.slice(start + name.length, end)
    rest = rest.slice(end)
    return answer
  })
  return answers.includes(undefined) ? undefined : answers.join(', ')
}

const NAMES: Record<string, string> = { web_search: 'Web search:' }

export function describeTool({ status, tool, error }: AgentItem): ToolCall {
  const { name, title, output, changes } = tool ?? { name: 'Tool', title: null, output: null, changes: [] }
  const input = toolInput.parse(tool?.input)
  const message = error?.message ?? ''
  const drawn =
    name === 'write' && !changes.length && input.path && input.content && status !== 'failed'
      ? [{ kind: 'add' as const, path: input.path, patch: wholeFile('add', input.content) }]
      : changes.map(drawnChange)
  const call = {
    output: output ?? undefined,
    changes: drawn,
    denied: DENIED.includes(message),
    interrupted: INTERRUPTED.includes(message),
    error: message === NO_REASON && output ? undefined : message || undefined,
  }
  if (drawn.length) return { ...call, title: drawn.length === 1 ? drawn[0].path : `${drawn.length} files` }
  const line = input.command === undefined ? input.code : unwrapShell(input.command)
  if (line) {
    const label = headline(line)
    return { ...call, title: label, input: label === line.trim() ? undefined : line }
  }
  if (input.questions) {
    const questions = input.questions.map(({ question }) => question)
    return { ...call, title: headline(questions[0]), answer: output ? answersIn(output, questions) : undefined }
  }
  return {
    ...call,
    title: headline([NAMES[name] ?? name, title].filter(Boolean).join(' ')),
    // Codex gives a web search no input, and its title says it all.
    input: show(tool?.input),
  }
}
