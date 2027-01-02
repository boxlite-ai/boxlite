// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { createContext, useContext, useMemo, useState, type ReactNode } from 'react'
import { MessagePrimitive, type ToolCallMessagePartProps } from '@assistant-ui/react'
import { PatchDiff } from '@pierre/diffs/react'
import { createCodePlugin } from '@streamdown/code'
import { Streamdown } from 'streamdown'
import { Button } from '@/components/ui/button'
import { Check, ChevronRight, Circle, Code2, Loader2, ShieldCheck, Terminal, X } from '@/components/ui/icon'
import { useTheme } from '@/contexts/ThemeContext'
import { cn } from '@/lib/utils'
import type { Block, QuestionField, RunState } from './messages'
import './AgentBlocks.css'

type Response =
  | { type: 'permission'; approved: boolean }
  | { type: 'answer'; text: string; data?: Record<string, string | string[]> }
type Respond = (request: string, response: Response) => void
/** How a block answers the agent, and whether an answer is on its way. */
export const Responding = createContext<{ respond: Respond; busy: boolean }>({ respond: () => {}, busy: false })

const THEMES = { light: 'github-light-high-contrast', dark: 'github-dark-high-contrast' } as const
const code = createCodePlugin({ themes: [THEMES.light, THEMES.dark] })
const safeUrl = (url: string) => (/^(https?|mailto):/i.test(url) ? url : '')

// Streamdown draws a reply again when any of these is a new object.
const PLUGINS = { code }
const CONTROLS = { table: false, code: { copy: true, download: false } }
const COMPONENTS = {
  table: ({ children }: { children?: ReactNode }) => (
    <div data-streamdown="table-wrapper">
      <div
        role="region"
        aria-label="Table"
        tabIndex={0}
        className="max-h-80 overflow-auto focus-visible:-outline-offset-4"
      >
        <table className="w-full">{children}</table>
      </div>
    </div>
  ),
  // An image address could carry conversation text to another site, so show its description instead.
  img: ({ alt }: { alt?: string }) => alt ?? null,
  // Agents also link files in the Box, which have no address here.
  a: ({ href, children }: { href?: string; children?: ReactNode }) =>
    href ? (
      <a
        href={href}
        target="_blank"
        rel="noopener noreferrer"
        className="font-medium text-primary underline [overflow-wrap:anywhere]"
      >
        {children}
      </a>
    ) : (
      <span>{children}</span>
    ),
}

function Markdown({ text }: { text: string }) {
  return (
    <Streamdown
      skipHtml
      urlTransform={safeUrl}
      plugins={PLUGINS}
      controls={CONTROLS}
      lineNumbers={false}
      // The Console's type scale, so a heading in a reply never outranks the page title.
      className="agent-markdown min-w-0 text-body leading-relaxed [&_:is(h3,h4,h5,h6)]:text-body [&_h1]:text-section [&_h2]:text-em"
      components={COMPONENTS}
    >
      {text}
    </Streamdown>
  )
}
/** The end of a row that opens. */
const Fold = () => (
  <ChevronRight className="size-4 shrink-0 self-center text-muted-foreground transition-transform group-open:rotate-90 motion-reduce:transition-none" />
)

function Reasoning({ text }: { text: string }) {
  return (
    <details className="group text-body text-muted-foreground">
      <summary className="flex min-h-6 w-fit cursor-pointer items-center gap-1 rounded-control font-medium hover:text-foreground focus-visible:outline-ring">
        Reasoning
        <Fold />
      </summary>
      <p className="mt-1 whitespace-pre-wrap border-l border-border pl-3">{text}</p>
    </details>
  )
}

const STEP = {
  completed: { Icon: Check, name: 'Done', className: 'text-muted-foreground [&>svg]:text-success-foreground' },
  in_progress: { Icon: Loader2, name: 'Working', className: 'font-semibold [&>svg]:text-primary' },
  pending: { Icon: Circle, name: 'To do', className: 'text-muted-foreground' },
  cancelled: { Icon: X, name: 'Cancelled', className: 'text-muted-foreground line-through' },
}
function Plan({ steps }: { steps: Extract<Block, { type: 'plan' }>['steps'] }) {
  return (
    <ul aria-label="Plan" className="grid grid-cols-1 gap-2 rounded-surface bg-muted p-4 text-body">
      {steps.map((step, i) => {
        const { Icon, name, className } = STEP[step.status]
        return (
          <li key={i} className={`flex items-start gap-2 ${className}`}>
            <Icon className="mt-0.5 size-4 shrink-0" role="img" aria-label={name} />
            <span className="min-w-0 break-words">{step.content}</span>
          </li>
        )
      })}
    </ul>
  )
}

/** A longer change starts folded, so it does not push the conversation away. */
const OPEN_LINES = 40
function Patch({ kind, path, oldPath, patch }: Extract<Block, { type: 'patch' }>) {
  const { resolvedTheme } = useTheme()
  // The agent records hunks only, and the viewer reads file names from a header.
  const file = useMemo(() => {
    const before = kind === 'add' ? '/dev/null' : (oldPath ?? path)
    return `--- ${before}\n+++ ${kind === 'delete' ? '/dev/null' : path}\n${patch}\n`
  }, [kind, path, oldPath, patch])
  if (!/^@@/m.test(patch)) return <Run title={path} detail={patch} state="done" />
  const added = patch.match(/^\+/gm)?.length ?? 0
  const removed = patch.match(/^-/gm)?.length ?? 0
  return (
    <details
      open={added + removed <= OPEN_LINES}
      className="group min-w-0 overflow-hidden rounded-control border border-border text-meta"
    >
      <summary className="flex cursor-pointer items-center gap-2 bg-card px-3 py-2.5 font-mono hover:bg-control-hover focus-visible:-outline-offset-4">
        <Code2 aria-hidden className="size-4 shrink-0 text-muted-foreground" />
        <span className="min-w-0 flex-1 truncate group-open:whitespace-normal">
          {oldPath ? `${oldPath} → ${path}` : path}
        </span>
        {added > 0 && <span className="shrink-0 text-success-foreground">+{added}</span>}
        {removed > 0 && <span className="shrink-0 text-destructive-foreground">−{removed}</span>}
        <Fold />
      </summary>
      <PatchDiff
        patch={file}
        disableWorkerPool
        // Wrapped lines leave no sideways scroll area that a keyboard could not reach.
        options={{
          diffStyle: 'unified',
          overflow: 'wrap',
          disableFileHeader: true,
          theme: THEMES,
          themeType: resolvedTheme,
        }}
      />
    </details>
  )
}

const RUN_STATE: Record<Exclude<RunState, 'done'>, { label: string; tone: string }> = {
  running: { label: 'Running', tone: 'text-muted-foreground' },
  waiting: { label: 'Waiting for you', tone: 'text-warning-foreground' },
  stopped: { label: 'Stopped', tone: 'text-muted-foreground' },
  denied: { label: 'Denied', tone: 'text-muted-foreground' },
  failed: { label: 'Failed', tone: 'text-destructive-foreground' },
}

function Run({ title, detail, state }: Omit<Extract<Block, { type: 'run' }>, 'type'>) {
  const frame = 'min-w-0 rounded-control border border-border bg-card text-meta'
  const row = 'flex items-center gap-2 px-3 py-2.5'
  const heading = (
    <>
      <Terminal aria-hidden className="size-4 shrink-0 text-primary" />
      <span
        className={cn(
          'min-w-0 flex-1 font-mono [overflow-wrap:anywhere]',
          detail ? 'truncate group-open:whitespace-pre-wrap' : 'whitespace-pre-wrap',
        )}
        title={title}
      >
        {title}
      </span>
      {state !== 'done' && <span className={cn('shrink-0', RUN_STATE[state].tone)}>{RUN_STATE[state].label}</span>}
    </>
  )
  if (!detail) return <p className={cn(frame, row)}>{heading}</p>
  return (
    <details open={state === 'failed'} className={cn(frame, 'group overflow-hidden')}>
      <summary className={cn(row, 'cursor-pointer hover:bg-control-hover focus-visible:-outline-offset-4')}>
        {heading}
        <Fold />
      </summary>
      <pre
        tabIndex={0}
        aria-label={'Output of ' + title}
        className="max-h-60 overflow-auto whitespace-pre-wrap border-t border-border bg-background p-3 font-mono text-foreground [overflow-wrap:anywhere] focus-visible:-outline-offset-4"
      >
        {detail}
      </pre>
    </details>
  )
}

function Ask({ label, title, children }: { label: string; title: ReactNode; children: ReactNode }) {
  return (
    <section
      aria-label={label}
      className="min-w-0 rounded-surface border border-warning-separator bg-warning-background p-3 [overflow-wrap:anywhere] sm:p-4"
    >
      <h2 className="mb-3 flex items-center gap-2 text-body font-semibold text-warning-foreground">{title}</h2>
      {children}
    </section>
  )
}
function Approval({ request, tool, detail }: Extract<Block, { type: 'approval' }>) {
  const { respond, busy } = useContext(Responding)
  const reply = (approved: boolean) => respond(request, { type: 'permission', approved })
  return (
    <Ask
      label="Approval"
      title={
        <>
          <ShieldCheck className="size-4 shrink-0" />
          {tool === 'shell' ? 'Allow this command?' : `Allow ${tool}?`}
        </>
      }
    >
      <pre className="mb-3 whitespace-pre-wrap break-words rounded-control bg-background p-3 font-mono text-meta">
        {detail}
      </pre>
      <div className="flex flex-wrap gap-2">
        <Button size="sm" disabled={busy} onClick={() => reply(true)}>
          Allow once
        </Button>
        <Button size="sm" variant="outline" disabled={busy} onClick={() => reply(false)}>
          Deny
        </Button>
      </div>
    </Ask>
  )
}
const answerBox =
  'min-w-0 rounded-control border border-border bg-background px-3 py-1.5 text-body placeholder:text-muted-foreground'

function Question({ request, text, fields }: Extract<Block, { type: 'question' }>) {
  const { respond } = useContext(Responding)
  const [only] = fields
  if (!only) return <OneQuestion text={text} reply={(answer) => respond(request, { type: 'answer', text: answer })} />
  if (fields.length === 1 && !only.several)
    return (
      <OneQuestion
        text={only.text || text}
        field={only}
        reply={(answer) => respond(request, { type: 'answer', text: answer, data: { [only.key]: answer } })}
      />
    )
  return (
    <QuestionForm
      fields={fields}
      reply={(data) => respond(request, { type: 'answer', text: Object.values(data).flat().join(', '), data })}
    />
  )
}

/** One choice answers at once. */
function OneQuestion({ text, field, reply }: { text: string; field?: QuestionField; reply: (answer: string) => void }) {
  const { busy } = useContext(Responding)
  const [answer, setAnswer] = useState('')
  const options = field?.options ?? []
  return (
    <Ask label="Question" title={text}>
      {options.length > 0 && (
        <div className="grid gap-2">
          {options.map((option) => (
            <Button
              key={option.value}
              variant="outline"
              disabled={busy}
              onClick={() => reply(option.value)}
              className="h-auto min-h-9 w-full flex-col items-start justify-center gap-0 whitespace-normal bg-background px-3 py-2 text-left"
            >
              <span>{option.label}</span>
              {option.description && (
                <span className="text-meta font-normal text-muted-foreground">{option.description}</span>
              )}
            </Button>
          ))}
        </div>
      )}
      {(!field || field.custom) && (
        <form
          className={cn('flex gap-2', options.length > 0 && 'mt-2')}
          onSubmit={(event) => {
            event.preventDefault()
            if (answer.trim()) reply(answer.trim())
          }}
        >
          <input
            aria-label="Your answer"
            placeholder={options.length ? 'Something else' : undefined}
            value={answer}
            onChange={(event) => setAnswer(event.target.value)}
            className={cn(answerBox, 'flex-1')}
          />
          <Button type="submit" size="sm" disabled={busy || !answer.trim()}>
            Answer
          </Button>
        </form>
      )}
    </Ask>
  )
}

/** Several questions, or one that takes several choices, answer together. */
function QuestionForm({
  fields,
  reply,
}: {
  fields: QuestionField[]
  reply: (data: Record<string, string | string[]>) => void
}) {
  const { busy } = useContext(Responding)
  const [picked, setPicked] = useState<Record<string, string[]>>({})
  const [typed, setTyped] = useState<Record<string, string>>({})
  const answers = fields.map((field) => {
    const own = typed[field.key]?.trim()
    return [...(picked[field.key] ?? []), ...(own ? [own] : [])]
  })
  const complete = answers.every((answer) => answer.length > 0)
  return (
    <Ask label="Questions" title="The agent has some questions">
      <form
        className="grid gap-4"
        onSubmit={(event) => {
          event.preventDefault()
          if (!complete) return
          reply(Object.fromEntries(fields.map((field, i) => [field.key, field.several ? answers[i] : answers[i][0]])))
        }}
      >
        {fields.map((field) => (
          <fieldset key={field.key} className="grid min-w-0 grid-cols-1 gap-2 text-body">
            <legend className="mb-2 font-semibold">{field.text}</legend>
            {field.options.map((option) => {
              const chosen = picked[field.key] ?? []
              const on = chosen.includes(option.value)
              return (
                <label key={option.value} className="flex min-h-6 cursor-pointer items-start gap-2">
                  <input
                    type={field.several ? 'checkbox' : 'radio'}
                    name={`${field.key}-choice`}
                    checked={on}
                    className="mt-1"
                    onChange={() => {
                      const others = chosen.filter((value) => value !== option.value)
                      const next = field.several ? (on ? others : [...others, option.value]) : [option.value]
                      setPicked((old) => ({ ...old, [field.key]: next }))
                      if (!field.several) setTyped((old) => ({ ...old, [field.key]: '' }))
                    }}
                  />
                  <span>
                    {option.label}
                    {option.description && (
                      <span className="block text-meta text-muted-foreground">{option.description}</span>
                    )}
                  </span>
                </label>
              )
            })}
            {field.custom && (
              <input
                aria-label={field.options.length ? `Another answer to: ${field.text}` : field.text}
                placeholder={field.options.length ? 'Something else' : undefined}
                value={typed[field.key] ?? ''}
                className={answerBox}
                onChange={(event) => {
                  const { value } = event.target
                  setTyped((old) => ({ ...old, [field.key]: value }))
                  if (!field.several) setPicked((old) => ({ ...old, [field.key]: [] }))
                }}
              />
            )}
          </fieldset>
        ))}
        <Button type="submit" size="sm" className="justify-self-start" disabled={busy || !complete}>
          Answer
        </Button>
      </form>
    </Ask>
  )
}

function BlockPart({ args }: ToolCallMessagePartProps) {
  const block = args as unknown as Block
  switch (block.type) {
    case 'plan':
      return <Plan steps={block.steps} />
    case 'patch':
      return <Patch {...block} />
    case 'run':
      return <Run {...block} />
    case 'approval':
      return <Approval {...block} />
    case 'question':
      return <Question {...block} />
    case 'answered':
      return (
        <p className="rounded-control border border-border px-3 py-2 text-body">
          <span className="block text-muted-foreground">{block.question}</span>
          {block.answer}
        </p>
      )
    case 'stopped':
      return <p className="text-meta text-muted-foreground">This turn was stopped.</p>
    case 'error':
      return (
        <p
          role="alert"
          className="break-words rounded-control border border-destructive-separator bg-destructive-background p-3 text-body text-destructive-foreground"
        >
          {block.text}
        </p>
      )
  }
}

const parts = { Text: Markdown, Reasoning, tools: { Fallback: BlockPart } }
const PlainText = ({ text }: { text: string }) => text
export const messageComponents = {
  UserMessage: () => (
    <MessagePrimitive.Root className="ml-auto max-w-[85%] whitespace-pre-wrap rounded-surface rounded-br-inset bg-selection px-4 py-3 text-body leading-relaxed text-selection-foreground [overflow-wrap:anywhere]">
      <MessagePrimitive.Parts components={{ Text: PlainText }} />
    </MessagePrimitive.Root>
  ),
  AssistantMessage: () => (
    <MessagePrimitive.Root className="grid min-w-0 grid-cols-1 gap-3 [overflow-wrap:anywhere] empty:hidden">
      <MessagePrimitive.Parts components={parts} />
    </MessagePrimitive.Root>
  ),
}
