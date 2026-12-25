// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import { useInfiniteQuery, useQuery, useQueryClient } from '@tanstack/react-query'
import { Button } from '@/components/ui/button'
import { generatePath } from 'react-router-dom'
import { RoutePath } from '@/enums/RoutePath'
import {
  Activity,
  AlertCircle,
  ArrowDown,
  ArrowLeft,
  Bot,
  CheckCircle,
  Clock,
  Pencil,
  Plus,
  RefreshCw,
  ShieldCheck,
  SquareTerminal,
} from '@/components/ui/icon'
import { Textarea } from '@/components/ui/textarea'
import { Input } from '@/components/ui/input'
import { Dialog, DialogContent, DialogTitle, DialogDescription } from '@/components/ui/dialog'
import { useApi } from '@/hooks/useApi'
import { AgentSetup } from '@/components/AgentSetup'
import { CreateBoxDialog } from '@/components/Box/CreateBoxDialog'
import { useBoxQuery } from '@/hooks/queries/useBoxQuery'
import { ListBoxesPaginatedStatesEnum } from '@boxlite-ai/api-client'
import { getBoxesQueryKey, useBoxes } from '@/hooks/useBoxes'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { usePageTitle } from '@/hooks/usePageTitle'
import { cn } from '@/lib/utils'
import {
  agentPath,
  describePart,
  groupFor,
  inGroup,
  readAgentEvents,
  type Entry,
  type Turn,
  type Snapshot,
} from '@/api/agent-console'

const groups = ['Recent', 'Needs you', 'Working'] as const
const keyOf = (e: Entry) => JSON.stringify([e.box_id, e.agent_id])
const field = 'w-full rounded-control border border-border bg-background px-3 py-2 text-body'
const problem = (e: unknown) => (e instanceof Error ? e.message : 'Unable to complete this operation.')
const providerLabel = (e: Entry) =>
  e.provider === 'opencode' ? 'OpenCode' : e.provider === 'codex' ? 'Codex' : e.provider
const label = (e: Entry) => e.title || providerLabel(e) + ' · ' + e.agent_id.slice(-7)

type PendingRequest = NonNullable<Turn['requests']>[number]
function requestTitle(kind: PendingRequest['kind']) {
  if (kind.type !== 'permission') return kind.text || 'Answer required'
  return kind.tool === 'read' ? 'Review read access' : 'Review ' + (kind.tool || 'permission')
}

function requestedArguments(args: unknown) {
  if (
    args &&
    typeof args === 'object' &&
    'resources' in args &&
    Object.keys(args).length === 1 &&
    Array.isArray(args.resources) &&
    args.resources.length &&
    args.resources.every((resource) => typeof resource === 'string')
  ) {
    return args.resources.map((resource) => JSON.stringify(resource)).join('\n')
  }
  return JSON.stringify(args, null, 2) ?? 'No arguments supplied'
}

function sessionState(entry: Entry, turn?: Turn) {
  if (entry.box_state !== 'started') return { icon: Clock, title: 'Box ' + entry.box_state }
  const request = turn?.requests?.[0]?.kind
  if (groupFor(turn) === 'Needs you') {
    const title = request ? requestTitle(request) : 'Waiting for input'
    return { icon: ShieldCheck, title, color: 'text-warning-foreground' }
  }
  if (!turn) return { icon: Clock, title: 'Checking status…' }
  if (turn.status === 'unknown') return { icon: AlertCircle, title: 'Status unavailable' }
  if (turn.status === 'failed') return { icon: AlertCircle, title: 'Failed', color: 'text-destructive' }
  if (turn.status === 'completed') return { icon: CheckCircle, title: 'Completed', color: 'text-success-foreground' }
  return { icon: groupFor(turn) === 'Working' ? Activity : Clock, title: turn.status.replaceAll('_', ' ') }
}

export default function Agents() {
  usePageTitle('Agents')
  const { selectedOrganization } = useSelectedOrganization()
  return selectedOrganization ? <Workspace key={selectedOrganization.id} org={selectedOrganization.id} /> : null
}

function Workspace({ org }: { org: string }) {
  const { axiosInstance: http } = useApi()
  const [selection, select] = useState<Entry>()
  const [search, filter] = useState('')
  const [group, setGroup] = useState<(typeof groups)[number]>('Recent')
  const [creating, create] = useState(false)
  const base = '/v1/' + encodeURIComponent(org)
  const list = useQuery({
    queryKey: ['agents', org],
    queryFn: async ({ signal }) => (await http.get<{ items: Entry[] }>(base + '/agents', { signal })).data.items,
    refetchInterval: 15000,
    retry: false,
  })
  const entries = list.data ?? []
  const selected = entries.find((e) => selection && keyOf(e) === keyOf(selection)) ?? selection
  const visible = entries.filter((e) =>
    [label(e), e.provider, e.box_name, e.agent_id].join(' ').toLowerCase().includes(search.toLowerCase()),
  )
  const observations = useQuery({
    queryKey: ['agent-summary', org, entries.map((e) => [keyOf(e), e.turn_id, e.box_state])],
    enabled: entries.length > 0,
    refetchInterval: 15000,
    queryFn: async ({ signal }) => {
      const states: Record<string, Turn> = {}
      const todo = entries.filter((e) => e.box_state === 'started')

      await Promise.all(
        Array.from({ length: 4 }, async () => {
          while (todo.length && !signal.aborted) {
            const e = todo.shift()
            if (!e) break
            try {
              states[keyOf(e)] = (
                await http.get<Turn>(agentPath(org, e) + '/status', {
                  signal,
                  timeout: 4500,
                })
              ).data
            } catch {
              states[keyOf(e)] = { id: e.turn_id ?? '', status: 'unknown' }
            }
          }
        }),
      )
      return states
    },
  })
  const matches = (name: string) => visible.filter((e) => inGroup(name, observations.data?.[keyOf(e)]))
  const rows = matches(group)
  const refresh = () => {
    void list.refetch()
    if (entries.length) void observations.refetch()
  }
  return (
    <div className="flex h-[var(--app-content-height)] min-h-[28rem] flex-col p-3 sm:p-5">
      <header className="mb-3 flex items-center justify-between gap-2">
        <h1 className="font-display text-page font-semibold tracking-tight">Agents</h1>
        <Button onClick={() => create(true)}>
          <Plus aria-hidden /> New agent
        </Button>
      </header>
      <div className="flex min-h-0 flex-1 overflow-hidden rounded-surface border border-border bg-background">
        <aside
          className={cn(
            'w-full shrink-0 overflow-y-auto border-border bg-muted/20 p-3 md:block md:w-72 md:border-r xl:w-80',
            selected && 'hidden',
          )}
        >
          <div className="mb-2 flex items-center justify-between">
            <h2 className="text-body font-semibold">Sessions</h2>
            <Button
              size="icon-sm"
              variant="quiet"
              aria-label="Refresh sessions"
              title="Refresh sessions"
              onClick={refresh}
            >
              <RefreshCw aria-hidden />
            </Button>
          </div>
          <Input
            type="search"
            aria-label="Search agents"
            placeholder="Search agents or Boxes"
            value={search}
            onChange={(e) => filter(e.target.value)}
          />
          <div className="my-3 flex flex-wrap justify-between gap-1" role="group" aria-label="Filter sessions">
            {groups.map((name) => (
              <Button
                key={name}
                size="sm"
                variant="quiet"
                className="gap-1 px-1.5"
                aria-pressed={name === group}
                onClick={() => setGroup(name)}
              >
                {name} <span className="tabular-nums">{name === group ? rows.length : matches(name).length}</span>
              </Button>
            ))}
          </div>
          {list.isLoading && (
            <p role="status" className="p-3">
              Finding sessions…
            </p>
          )}
          {list.isError && (
            <p role="alert" className="p-3">
              {problem(list.error)}{' '}
              <Button variant="outline" onClick={refresh}>
                Retry
              </Button>
            </p>
          )}
          {list.isSuccess && !rows.length && (
            <p className="p-3 text-body text-muted-foreground">
              {search
                ? 'No matching sessions.'
                : !entries.length
                  ? 'Create a session in a running Box to get started.'
                  : observations.isLoading
                    ? 'Checking sessions…'
                    : 'No sessions in this filter.'}
            </p>
          )}
          {rows.map((e) => {
            const state = sessionState(e, observations.data?.[keyOf(e)])
            const Icon = state.icon
            const current = !!selected && keyOf(selected) === keyOf(e)
            return (
              <button
                key={keyOf(e)}
                className="mb-1 block w-full rounded-control border border-transparent px-3 py-2.5 text-left hover:bg-accent focus-visible:outline focus-visible:outline-ring aria-[current=true]:border-primary/30 aria-[current=true]:bg-selection"
                aria-current={current || undefined}
                onClick={() => select(e)}
              >
                <span className="block truncate text-body font-semibold">{label(e)}</span>
                <span className="mt-0.5 block truncate text-meta text-muted-foreground">
                  {e.box_name} · {providerLabel(e)}
                </span>
                <span className={cn('mt-1.5 flex items-center gap-1.5 text-meta text-muted-foreground', state.color)}>
                  <Icon aria-hidden className="size-3.5 shrink-0" />
                  <span className={cn('truncate first-letter:uppercase', current && 'text-foreground')}>
                    {state.title}
                  </span>
                </span>
              </button>
            )
          })}
        </aside>
        {!selected ? (
          <div className="hidden flex-1 flex-col items-center justify-center gap-3 p-8 text-center md:flex">
            <Bot aria-hidden className="size-8 text-muted-foreground" />
            <h2 className="font-display text-section font-semibold">What should your agent work on?</h2>
            <p className="max-w-sm text-body text-muted-foreground">
              Start a task inside a running Box or pick a session to continue working.
            </p>
            <Button variant="outline" onClick={() => create(true)}>
              Start a session
            </Button>
          </div>
        ) : (
          <Conversation
            key={keyOf(selected)}
            org={org}
            entry={selected}
            back={() => select(undefined)}
            refresh={refresh}
          />
        )}
      </div>
      {creating && (
        <NewAgent
          org={org}
          close={() => create(false)}
          opened={(entry) => {
            select(entry)
            setGroup('Recent')
            filter('')
            create(false)
            refresh()
          }}
        />
      )}
    </div>
  )
}

function NewAgent({ org, close, opened }: { org: string; close: () => void; opened: (e: Entry) => void }) {
  const { axiosInstance: http } = useApi()
  const [page, setPage] = useState(1)
  const [creating, create] = useState(false)
  const [created, track] = useState('')
  const [selected, select] = useState('')
  const [agent, choose] = useState<'codex' | 'opencode'>('opencode')
  const [authorizing, signingIn] = useState(false)
  function changePage(next: number) {
    select('')
    setPage(next)
  }
  const pending = useBoxQuery(created)
  const params = { page, pageSize: 100, filters: { states: [ListBoxesPaginatedStatesEnum.STARTED] } }
  const boxes = useBoxes(getBoxesQueryKey(org, params), params)
  const running = boxes.data?.items.filter((b) => b.state === 'started') ?? []
  if (pending.data?.state === 'started' && !running.some((b) => b.id === created)) running.unshift(pending.data)
  const boxId = selected || running[0]?.id || ''
  const ready = running.some((b) => b.id === boxId)
  const [error, report] = useState('')
  const [busy, setBusy] = useState(false)
  return (
    <Dialog
      open
      onOpenChange={(v) => {
        if (!v && !busy) close()
      }}
    >
      <DialogContent className="max-h-[90svh] overflow-y-auto">
        <DialogTitle>New agent</DialogTitle>
        <DialogDescription>
          Choose a running Box or create one. Send your first instruction after the session opens.
        </DialogDescription>
        <form
          className="grid gap-4"
          inert={busy}
          onSubmit={async (e) => {
            e.preventDefault()
            const data = new FormData(e.currentTarget)
            const box = running.find((b) => b.id === data.get('box'))
            if (!box || busy || authorizing) return
            setBusy(true)
            report('')
            const provider = String(data.get('provider'))
            const cwd = String(data.get('cwd')).trim(),
              model = String(data.get('model') ?? '').trim()
            const reasoning = data.get('reasoning')
            try {
              const { data: agent } = await http.post<{ id: string }>(
                '/v1/' + encodeURIComponent(org) + '/boxes/' + encodeURIComponent(box.id) + '/agents',
                {
                  agent: provider,
                  options: {
                    ...(cwd ? { cwd } : {}),
                    ...(model ? { config: { model, ...(reasoning ? { reasoning } : {}) } } : {}),
                  },
                },
              )
              opened({
                agent_id: agent.id,
                provider,
                box_id: box.id,
                box_name: box.name ?? box.id,
                box_state: box.state ?? 'started',
                title: null,
                turn_id: null,
                updated_at: new Date().toISOString(),
              })
            } catch (err) {
              const message = problem(err)
              report(
                /missing (?:required )?dependencies|executable file not found|no such file or directory.*\/opt\/boxlite\/agents/i.test(
                  message,
                )
                  ? 'This Box is missing agent dependencies. Create a new Box with the official agent image.'
                  : message + ' Check the list before retrying.',
              )
              setBusy(false)
            }
          }}
        >
          <label>
            Box
            <select className={field} name="box" required value={boxId} onChange={(e) => select(e.target.value)}>
              {!ready && (
                <option value={boxId}>
                  {created && boxId === created ? 'Waiting for new Box…' : 'Select a running Box'}
                </option>
              )}
              {running.map((b) => (
                <option key={b.id} value={b.id}>
                  {b.name}
                </option>
              ))}
            </select>
          </label>
          <div className="flex flex-wrap gap-2">
            <Button type="button" variant="outline" size="sm" onClick={() => create(true)}>
              Create new Box
            </Button>
            {page > 1 && (
              <Button type="button" variant="quiet" size="sm" onClick={() => changePage(page - 1)}>
                Previous Boxes
              </Button>
            )}
            {page < (boxes.data?.totalPages ?? 0) && (
              <Button type="button" variant="quiet" size="sm" onClick={() => changePage(page + 1)}>
                More Boxes
              </Button>
            )}
          </div>
          {created && !ready && (pending.error || pending.data?.state === 'error') ? (
            <p role="alert">Could not open the new Box. Check its status in Boxes.</p>
          ) : (
            !running.length &&
            !created && (
              <p role="status">
                {boxes.isLoading
                  ? 'Loading Boxes…'
                  : boxes.error
                    ? problem(boxes.error)
                    : 'Create a Box to start your first session.'}
              </p>
            )
          )}
          <label>
            Agent
            <select
              className={field}
              name="provider"
              value={agent}
              onChange={(e) => choose(e.target.value === 'codex' ? 'codex' : 'opencode')}
            >
              <option value="opencode">OpenCode</option>
              <option value="codex">Codex</option>
            </select>
          </label>
          <label>
            Working directory
            <Input name="cwd" placeholder="Box default" />
          </label>
          {ready && (
            <AgentSetup
              key={JSON.stringify([org, boxId, agent])}
              org={org}
              box={boxId}
              agent={agent}
              field={field}
              signingIn={signingIn}
            />
          )}
          {error && <p role="alert">{error}</p>}
          <Button disabled={!ready || busy || authorizing}>{busy ? 'Starting…' : 'Create agent'}</Button>
        </form>
        {creating && (
          <CreateBoxDialog
            open
            onOpenChange={create}
            navigateOnCreate={false}
            prefillImage="ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0"
            onCreated={(box) => {
              track(box.id)
              select(box.id)
              report('')
            }}
          />
        )}
      </DialogContent>
    </Dialog>
  )
}

function recordText(record: unknown, key: string) {
  if (!record || typeof record !== 'object') return
  const value = Reflect.get(record, key)
  return typeof value === 'string' ? value : undefined
}

function RecordedPart({ part }: { part: unknown }) {
  if (!part || typeof part !== 'object' || ('type' in part && part.type === 'text'))
    return <span>{describePart(part)}</span>
  const state = 'state' in part ? part.state : undefined
  const status = recordText(state, 'status') || recordText(part, 'status')
  const input = state && typeof state === 'object' && 'input' in state ? state.input : undefined
  const name =
    recordText(part, 'command') ||
    recordText(input, 'command') ||
    recordText(part, 'name') ||
    recordText(part, 'tool') ||
    recordText(part, 'type') ||
    'Details'
  const target = recordText(input, 'filePath')
  return (
    <details className="my-1.5 rounded-control border border-border bg-muted/20">
      <summary className="cursor-pointer px-3 py-2 font-mono text-meta focus-visible:outline-ring">
        {name}
        {target && ' ' + target}
        {status && (
          <span
            className={cn(
              'ml-2 font-sans text-muted-foreground',
              ['failed', 'error'].includes(status) && 'text-destructive',
            )}
          >
            {' · '}
            {status}
          </span>
        )}
      </summary>
      <pre className="max-h-60 overflow-auto whitespace-pre-wrap border-t border-border p-3 text-meta">
        {JSON.stringify(part, null, 2).slice(0, 12000)}
      </pre>
    </details>
  )
}

function Conversation({
  org,
  entry,
  back,
  refresh,
}: {
  org: string
  entry: Entry
  back: () => void
  refresh: () => void
}) {
  const { axiosInstance: http } = useApi()
  const cache = useQueryClient()
  const path = agentPath(org, entry)
  const running = entry.box_state === 'started'
  const { data: model } = useQuery({
    queryKey: ['agent-model', path],
    enabled: running,
    retry: false,
    queryFn: async ({ signal }) => {
      const { data } = await http.get<{ config?: { model?: string } }>(path, { signal })
      return typeof data.config?.model === 'string' ? data.config.model : null
    },
  })
  const native = entry.provider === 'opencode'
  const [text, write] = useState('')
  const [last, setLast] = useState<Turn>()

  const [events, activity] = useState<string[]>([])
  const [online, connected] = useState(false)
  const [attempt, retry] = useState(0)
  const [error, report] = useState('')
  const [busy, lock] = useState(false)
  const [editing, rename] = useState(false)
  const [newName, setName] = useState(label(entry))
  const transcript = useRef<HTMLDivElement>(null)
  const opened = useRef(false)
  const firstTurn = useRef<HTMLElement>(null)
  const anchor = useRef<{ element: HTMLElement; top: number } | null>(null)
  function rememberScroll() {
    const pending = anchor.current
    if (pending) pending.top = pending.element.getBoundingClientRect().top
  }
  function latest() {
    const el = transcript.current
    if (el) el.scrollTop = el.scrollHeight
  }
  const history = useInfiniteQuery({
    queryKey: ['agent-history', path],
    enabled: running,
    retry: false,
    gcTime: 0,
    initialPageParam: '',
    getNextPageParam: (page: Snapshot) => page.next_page_token,
    queryFn: async ({ signal, pageParam }) =>
      (await http.get<Snapshot>(path + '/turns', { signal, params: { pageToken: pageParam } })).data,
  })
  function loadEarlier() {
    const element = firstTurn.current
    if (element) anchor.current = { element, top: element.getBoundingClientRect().top }
    void history.fetchNextPage()
  }
  useLayoutEffect(() => {
    if (history.isFetchingNextPage || !anchor.current) return
    const { element, top } = anchor.current
    anchor.current = null
    if (element.isConnected && transcript.current)
      transcript.current.scrollTop += element.getBoundingClientRect().top - top
  }, [history.isFetchingNextPage, history.data])
  const turns = history.data?.pages.flatMap((p) => p.items).reverse() ?? []
  const queued = history.data?.pages[0]?.queue ?? []
  const detail = useQuery<Turn>({
    queryKey: ['agent-turn', path],
    enabled: running,
    retry: false,
    gcTime: 0,
    refetchInterval: 5000,
    queryFn: async ({ signal }) => (await http.get<Turn>(path + '/status', { signal })).data,
  })
  const turn = detail.data ?? last
  const active = turn && ['running', 'waiting_input'].includes(turn.status)
  useEffect(() => {
    if (!running) return
    const controller = new AbortController()
    const signal = controller.signal
    let timer: ReturnType<typeof setTimeout> | undefined
    const sync = () => {
      void cache.invalidateQueries({ queryKey: ['agent-history', path] })
      void cache.invalidateQueries({ queryKey: ['agent-turn', path] })
    }
    async function open() {
      try {
        const response = await http.get<ReadableStream<Uint8Array>>(path + '/events', {
          adapter: 'fetch',
          responseType: 'stream',
          signal,
          headers: { Accept: 'text/event-stream' },
        })
        if (signal.aborted) return
        connected(true)
        sync()
        await readAgentEvents(response.data, (kind, data) => {
          if (signal.aborted) return
          const delta =
            data && typeof data === 'object' && 'delta' in data && typeof data.delta === 'string' ? data.delta : ''
          activity((old) =>
            delta ? [...old.slice(0, -1), (old.at(-1) ?? '') + delta].slice(-5) : [...old, kind].slice(-5),
          )
          if (!timer)
            timer = setTimeout(() => {
              timer = undefined
              sync()
            }, 1200)
        })
      } catch (err) {
        if (!signal.aborted) report(problem(err))
      } finally {
        if (!signal.aborted) connected(false)
      }
    }
    void open()
    return () => {
      controller.abort()
      clearTimeout(timer)
    }
  }, [path, http, attempt, running, cache])
  useLayoutEffect(() => {
    if (history.isSuccess && !opened.current && running) {
      latest()
      opened.current = true
    }
  }, [history.isSuccess, running])
  async function run(action: () => Promise<void>) {
    if (busy) return
    lock(true)
    report('')
    try {
      await action()
      refresh()
      void history.refetch()
      void detail.refetch()
    } catch (e) {
      void detail.refetch()
      report(problem(e) + ' Check the current state before retrying.')
    } finally {
      lock(false)
    }
  }
  const turnPath = path + '/turns/' + encodeURIComponent(turn?.id ?? '')
  const canWrite = online && running && !busy && !!text.trim()
  const canSend = canWrite && (!active || native)
  const canSteer = canWrite && !!active
  async function send(steer = false) {
    if (!(steer ? canSteer : canSend)) return
    const message = text.trim()
    await run(async () => {
      if (steer) await http.post(turnPath + '/steer', { text: message })
      else {
        const sent = (await http.post<Turn>(path + '/turns', { text: message })).data
        setLast(sent)
      }
      activity([])
      write('')
    })
  }
  return (
    <section className="flex min-h-0 min-w-0 flex-1 flex-col">
      <header className="flex flex-wrap items-center gap-2 border-b border-border px-3 py-2.5 sm:px-4">
        <Button variant="quiet" size="icon-sm" aria-label="Back to sessions" className="md:hidden" onClick={back}>
          <ArrowLeft aria-hidden />
        </Button>
        <div className={cn('min-w-0 flex-1', editing && 'basis-full')}>
          {editing ? (
            <form
              className="flex gap-2"
              onSubmit={(e) => {
                e.preventDefault()
                void run(async () => {
                  await http.patch(path, { title: newName.trim() })
                  rename(false)
                })
              }}
            >
              <Input
                autoFocus
                aria-label="Session name"
                value={newName}
                maxLength={120}
                onChange={(e) => setName(e.target.value)}
              />
              <Button disabled={busy || !newName.trim()}>Save</Button>
              <Button type="button" variant="quiet" onClick={() => rename(false)}>
                Cancel
              </Button>
            </form>
          ) : (
            <div className="flex items-center gap-2">
              <h2 className="truncate text-body font-semibold" title={label(entry)}>
                {label(entry)}
              </h2>
              <Button
                size="icon-sm"
                variant="quiet"
                aria-label="Rename session"
                title="Rename session"
                onClick={() => {
                  setName(label(entry))
                  rename(true)
                }}
              >
                <Pencil aria-hidden />
              </Button>
            </div>
          )}
          <p className="truncate text-meta text-muted-foreground" title={entry.agent_id}>
            {entry.box_name} · {providerLabel(entry)} {model && ' · ' + model}{' '}
            <span className="hidden xl:inline">· {entry.agent_id}</span>
          </p>
        </div>
        {running && (
          <Button variant="outline" size="sm" className="px-2" asChild>
            <a
              href={generatePath(RoutePath.BOX_TERMINAL, { boxId: encodeURIComponent(entry.box_id) })}
              target="_blank"
              rel="noreferrer"
              aria-label={'Open terminal for ' + entry.box_name + ' in a new tab'}
              title="Open terminal in a new tab"
            >
              <SquareTerminal aria-hidden />
              <span className="hidden lg:inline">Terminal</span>
            </a>
          </Button>
        )}
        {running && active && (
          <Button
            size="sm"
            variant="danger"
            disabled={busy}
            onClick={() =>
              run(async () => {
                await http.post(turnPath + '/interrupt')
              })
            }
          >
            Stop
          </Button>
        )}
      </header>
      <div
        ref={transcript}
        onScroll={rememberScroll}
        role="region"
        aria-label="Conversation"
        tabIndex={0}
        className="min-h-0 flex-1 overflow-y-auto overscroll-contain p-3 focus-visible:outline-ring focus-visible:-outline-offset-2 sm:p-5"
      >
        <div className="mx-auto grid max-w-3xl grid-cols-1 gap-5 break-words [overflow-wrap:anywhere]">
          {!running ? (
            <p>Box {entry.box_state}. Start it from Boxes, then refresh sessions.</p>
          ) : (
            <>
              {history.isLoading && <p role="status">Loading recent messages…</p>}
              {history.isError && (
                <p role="alert">
                  History unavailable.{' '}
                  <Button variant="outline" size="sm" onClick={() => history.refetch()}>
                    Retry
                  </Button>
                </p>
              )}
              {history.hasNextPage && (
                <Button variant="outline" disabled={history.isFetchingNextPage} onClick={loadEarlier}>
                  {history.isFetchingNextPage ? 'Loading…' : 'Load earlier turns'}
                </Button>
              )}
              {history.isSuccess && !turns.length && !queued.length && (
                <p className="py-10 text-center text-muted-foreground">Send a task to get started.</p>
              )}
              {turns.map((t) => (
                <section
                  key={t.id}
                  ref={t === turns[0] ? firstTurn : null}
                  className="grid min-w-0 grid-cols-1 gap-3 border-t border-border pt-4 first:border-0 first:pt-0"
                >
                  <h2 className="text-meta text-muted-foreground">
                    Turn {t.id.slice(-8)} ·{' '}
                    {(t.id === turn?.id ? turn.status : t.status)?.replaceAll('_', ' ') || 'Unknown'}
                  </h2>
                  {t.items.map((m, i) => {
                    const content = m.content ?? m.text ?? m.error ?? (m.type === 'idle' ? null : m)
                    if (!content) return null
                    return (
                      <article
                        key={m.id || i}
                        className={cn(
                          'max-w-full whitespace-pre-wrap text-body leading-relaxed',
                          m.type === 'user' && 'ml-auto rounded-surface bg-muted px-4 py-3',
                        )}
                      >
                        <h3 className="mb-1 text-meta font-semibold text-muted-foreground">
                          {m.type === 'user' ? 'You' : providerLabel(entry)}
                        </h3>
                        {(Array.isArray(content) ? content : [content]).map((part, j) => (
                          <RecordedPart key={j} part={part} />
                        ))}
                      </article>
                    )
                  })}
                </section>
              ))}
              {history.isError && turn?.result?.text && <p className="whitespace-pre-wrap">{turn.result.text}</p>}
              {turn?.result?.error != null && <p role="alert">{describePart(turn.result.error)}</p>}
              {detail.isError && (
                <p role="alert">
                  Could not read the latest turn.{' '}
                  <Button variant="quiet" onClick={() => detail.refetch()}>
                    Retry
                  </Button>
                </p>
              )}
              {events.length > 0 && (
                <details open={!!active} className="text-meta text-muted-foreground">
                  <summary className="cursor-pointer">Live activity</summary>
                  <pre className="max-h-32 overflow-auto whitespace-pre-wrap">{events.join('\n')}</pre>
                </details>
              )}
              {queued.map((item) => (
                <div
                  key={item.id}
                  className="flex items-center justify-between gap-2 rounded-control border border-border p-3"
                >
                  <span>Queued · {describePart(item.content ?? item.input ?? item.text) || item.id}</span>
                  <Button
                    variant="outline"
                    disabled={busy || !active}
                    onClick={() =>
                      run(async () => {
                        await http.post(path + '/turns/' + encodeURIComponent(item.id) + '/promote')
                      })
                    }
                  >
                    Promote
                  </Button>
                </div>
              ))}
            </>
          )}
        </div>
      </div>
      {running && !!turn?.requests?.length && (
        <section
          aria-label="Needs you"
          className="max-h-[32%] shrink-0 divide-y divide-warning-separator overflow-y-auto border-t border-warning-separator bg-warning-background"
        >
          {turn.requests.map((req) => (
            <div className="mx-auto max-w-3xl space-y-2 break-words p-3 [overflow-wrap:anywhere] sm:px-4" key={req.id}>
              <h3 className="flex items-start gap-2 text-body font-semibold text-warning-foreground">
                <ShieldCheck aria-hidden className="mt-0.5 size-4 shrink-0" />
                {requestTitle(req.kind)}
              </h3>
              {req.kind.type === 'permission' ? (
                <>
                  <pre
                    tabIndex={0}
                    aria-label="Requested arguments"
                    className="max-h-[9svh] focus-visible:outline focus-visible:outline-ring overflow-auto whitespace-pre-wrap rounded-control border border-warning-separator bg-background px-3 py-2 text-meta"
                  >
                    {requestedArguments(req.kind.arguments)}
                  </pre>
                  <div className="flex gap-2">
                    {[false, true].map((approved) => (
                      <Button
                        key={String(approved)}
                        variant={approved ? 'default' : 'outline'}
                        disabled={busy}
                        onClick={() =>
                          run(async () => {
                            await http.post(path + '/requests/' + encodeURIComponent(req.id) + '/respond', {
                              response: { type: 'permission', approved },
                            })
                          })
                        }
                      >
                        {approved ? 'Allow once' : 'Deny'}
                      </Button>
                    ))}
                  </div>
                </>
              ) : (
                <form
                  className="flex items-center gap-2"
                  onSubmit={(e) => {
                    e.preventDefault()
                    const answer = new FormData(e.currentTarget).get('answer')
                    void run(async () => {
                      await http.post(path + '/requests/' + encodeURIComponent(req.id) + '/respond', {
                        response: { type: 'answer', text: answer },
                      })
                    })
                  }}
                >
                  <Input name="answer" aria-label="Your answer" required />
                  <Button disabled={busy}>Reply</Button>
                </form>
              )}
            </div>
          ))}
        </section>
      )}
      <footer className="shrink-0 border-t border-border p-3 sm:px-4">
        {error && (
          <p role="alert" className="mb-2 max-h-14 overflow-auto text-meta text-destructive [overflow-wrap:anywhere]">
            {error}
          </p>
        )}
        <form
          className="mx-auto max-w-3xl"
          onSubmit={(e) => {
            e.preventDefault()
            void send()
          }}
        >
          <Textarea
            className="max-h-[14svh] min-h-12 resize-none"
            aria-label="Message"
            placeholder={active ? 'Guide the current task or add a follow-up…' : 'Describe a task or ask a follow-up…'}
            value={text}
            disabled={busy || !running}
            onChange={(e) => write(e.target.value)}
            onKeyDown={(e) => {
              if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && !e.nativeEvent.isComposing) {
                e.preventDefault()
                void send()
              }
            }}
          />
          <div className="mt-2 flex flex-wrap items-center gap-1.5">
            <span role="status" className="mr-auto inline-flex items-center gap-1.5 text-meta text-muted-foreground">
              <span className={cn('size-1.5 rounded-full', online ? 'bg-success' : 'bg-muted-foreground')} />
              {online ? 'Live' : running ? 'Stream offline' : 'Box ' + entry.box_state}
            </span>
            {running && !!turns.length && (
              <Button
                variant="quiet"
                size="sm"
                type="button"
                onClick={() => {
                  latest()
                  rememberScroll()
                }}
                aria-label="Latest message"
                className="px-1.5"
                title="Latest message"
              >
                <ArrowDown aria-hidden />
                <span className="hidden lg:inline">Latest</span>
              </Button>
            )}
            {!online && running && (
              <Button
                type="button"
                variant="quiet"
                onClick={() => {
                  report('')
                  retry((i) => i + 1)
                }}
              >
                Reconnect
              </Button>
            )}
            {active && (
              <Button type="button" variant="outline" size="sm" disabled={!canSteer} onClick={() => send(true)}>
                Steer now
              </Button>
            )}
            <Button size="sm" disabled={!canSend}>
              {active && native ? 'Queue next' : 'Send'}
            </Button>
          </div>
        </form>
      </footer>
    </section>
  )
}
