// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { useEffect, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Dialog, DialogContent, DialogTitle, DialogDescription } from '@/components/ui/dialog'
import { useApi } from '@/hooks/useApi'
import { getBoxesQueryKey, useBoxes } from '@/hooks/useBoxes'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { usePageTitle } from '@/hooks/usePageTitle'
import { cn } from '@/lib/utils'
import {
  agentPath,
  describePart,
  groupFor,
  readAgentEvents,
  type Entry,
  type Turn,
  type Snapshot,
} from '@/api/agent-console'

const groups = ['Needs you', 'Working', 'Recent']
const keyOf = (e: Entry) => JSON.stringify([e.box_id, e.agent_id])
const field = 'w-full rounded-control border border-border bg-background px-3 py-2 text-body'
const problem = (e: unknown) => (e instanceof Error ? e.message : 'Unable to complete this operation.')
const label = (e: Entry) => e.title || e.provider + ' · ' + e.agent_id.slice(-7)
export default function Agents() {
  usePageTitle('Agents')
  const { selectedOrganization } = useSelectedOrganization()
  return selectedOrganization ? <Workspace key={selectedOrganization.id} org={selectedOrganization.id} /> : null
}

function Workspace({ org }: { org: string }) {
  const { axiosInstance: http } = useApi()
  const [selection, select] = useState<Entry>()
  const [search, filter] = useState('')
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
      const todo = entries
        .filter((e) => e.box_state === 'started' && e.turn_id && e.provider === 'opencode')
        .slice(0, 20)
      await Promise.all(
        Array.from({ length: 4 }, async () => {
          while (todo.length && !signal.aborted) {
            const e = todo.shift()!
            try {
              states[keyOf(e)] = (
                await http.get<Turn>(agentPath(org, e) + '/turns/' + encodeURIComponent(e.turn_id!) + '/observe', {
                  signal,
                  timeout: 4500,
                })
              ).data
            } catch {
              states[keyOf(e)] = { id: e.turn_id!, status: 'unknown' }
            }
          }
        }),
      )
      return states
    },
  })
  const refresh = () => {
    void list.refetch()
    if (entries.length) void observations.refetch()
  }
  return (
    <div className="flex h-full min-h-0 flex-col p-3 sm:p-6">
      <header className="mb-5 flex items-center justify-between gap-2">
        <h1 className="text-xl font-semibold tracking-tight">Agents</h1>
        <Button onClick={() => create(true)}>+ New agent</Button>
      </header>
      <div className="flex min-h-0 flex-1 overflow-hidden rounded-xl border border-border bg-background">
        <aside
          className={cn(
            'w-full shrink-0 overflow-y-auto border-border p-3 md:block md:w-72 md:border-r',
            selected && 'hidden',
          )}
        >
          <Input
            type="search"
            aria-label="Search agents"
            placeholder="Search agents or Boxes"
            value={search}
            onChange={(e) => filter(e.target.value)}
          />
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
          {list.isSuccess && !visible.length && (
            <p className="p-3 text-body text-muted-foreground">
              {search ? 'No matching sessions.' : 'Sessions created after the preview is enabled will appear here.'}
            </p>
          )}
          {groups.map((group) => {
            const rows = visible.filter((e) => groupFor(observations.data?.[keyOf(e)]) === group)
            return (
              rows.length > 0 && (
                <section key={group}>
                  <h2 className="mb-1 mt-5 px-2 text-meta font-semibold text-muted-foreground">
                    {group} · {rows.length}
                  </h2>
                  {rows.map((e) => (
                    <button
                      key={keyOf(e)}
                      className="mb-1 block w-full rounded-control p-2.5 text-left hover:bg-accent aria-current:bg-selection"
                      aria-current={selected && keyOf(selected) === keyOf(e) ? 'true' : undefined}
                      onClick={() => select(e)}
                    >
                      <span className="block truncate text-body font-semibold">{label(e)}</span>
                      <span className="mt-1 block truncate text-meta text-muted-foreground">
                        {e.box_name} ·{' '}
                        {e.box_state === 'started'
                          ? (observations.data?.[keyOf(e)]?.status ?? e.provider)
                          : e.box_state}
                      </span>
                    </button>
                  ))}
                </section>
              )
            )
          })}
          <Button className="mt-4" size="sm" variant="quiet" onClick={refresh}>
            Refresh sessions
          </Button>
        </aside>
        {!selected ? (
          <div className="hidden flex-1 flex-col items-center justify-center gap-3 p-8 text-center md:flex">
            <h2 className="text-lg font-semibold">What should your agent work on?</h2>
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
  const params = { page: 1, pageSize: 100 }
  const boxes = useBoxes(getBoxesQueryKey(org, params), params)
  const running = boxes.data?.items.filter((b) => b.state === 'started') ?? []
  const [error, report] = useState('')
  const [busy, setBusy] = useState(false)
  return (
    <Dialog
      open
      onOpenChange={(v) => {
        if (!v && !busy) close()
      }}
    >
      <DialogContent>
        <DialogTitle>New agent</DialogTitle>
        <DialogDescription>
          Choose a running Box with model credentials configured. Send your first instruction after the session opens.
        </DialogDescription>
        <form
          className="grid gap-4"
          onSubmit={async (e) => {
            e.preventDefault()
            const data = new FormData(e.currentTarget)
            const box = running.find((b) => b.id === data.get('box'))
            if (!box || busy) return
            setBusy(true)
            report('')
            const provider = String(data.get('provider'))
            const cwd = String(data.get('cwd')).trim(),
              model = String(data.get('model')).trim()
            try {
              const { data: agent } = await http.post<{ id: string }>(
                '/v1/' + encodeURIComponent(org) + '/boxes/' + encodeURIComponent(box.id) + '/agents',
                { agent: provider, options: { ...(cwd ? { cwd } : {}), ...(model ? { config: { model } } : {}) } },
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
              report(problem(err) + ' Check the list before retrying.')
              setBusy(false)
            }
          }}
        >
          <label>
            Box
            <select className={field} name="box" required>
              {running.map((b) => (
                <option key={b.id} value={b.id}>
                  {b.name}
                </option>
              ))}
            </select>
          </label>
          {!running.length && (
            <p role="status">
              {boxes.isLoading
                ? 'Loading Boxes…'
                : boxes.error
                  ? problem(boxes.error)
                  : 'Start a Box from Boxes first.'}
            </p>
          )}
          <label>
            Agent
            <select className={field} name="provider">
              <option value="opencode">OpenCode</option>
              <option value="codex">Codex</option>
            </select>
          </label>
          <label>
            Working directory
            <Input name="cwd" placeholder="Box default" />
          </label>
          <label>
            Model
            <Input name="model" placeholder="Use configured default" />
          </label>
          {error && <p role="alert">{error}</p>}
          <Button disabled={!running.length || busy}>{busy ? 'Starting…' : 'Create agent'}</Button>
        </form>
      </DialogContent>
    </Dialog>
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
  const native = entry.provider === 'opencode'
  const [text, write] = useState('')
  const [last, setLast] = useState<Turn>()
  const [transcript, append] = useState<string[]>([])
  const [events, activity] = useState<string[]>([])
  const [online, connected] = useState(false)
  const [attempt, retry] = useState(0)
  const [error, report] = useState('')
  const [busy, lock] = useState(false)
  const [editing, rename] = useState(false)
  const [newName, setName] = useState(label(entry))
  const bottom = useRef<HTMLDivElement>(null)
  const history = useQuery({
    queryKey: ['agent-history', path],
    enabled: running && native,
    retry: false,
    gcTime: 0,
    queryFn: async ({ signal }) => (await http.get<Snapshot>(path + '/preview', { signal })).data,
  })
  const messages = history.data?.messages ?? []
  const queued = history.data?.queue ?? []
  const current = messages.find((m) => m.type === 'user')?.id
  const turnId = current ?? last?.id ?? entry.turn_id
  const detail = useQuery<Turn>({
    queryKey: ['agent-turn', path, turnId],
    enabled: running && !!turnId,
    retry: false,
    gcTime: 0,
    refetchInterval: (q) => (q.state.data && groupFor(q.state.data) === 'Recent' ? false : 3500),
    queryFn: async ({ signal }) =>
      (await http.get<Turn>(path + '/turns/' + encodeURIComponent(turnId!), { signal })).data,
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
  useEffect(() => {
    bottom.current?.scrollIntoView({ block: 'nearest' })
  }, [messages.length, transcript.length, turn?.status])
  async function run(action: () => Promise<void>) {
    if (busy) return
    lock(true)
    report('')
    try {
      await action()
      refresh()
      if (native) void history.refetch()
      if (turnId) void detail.refetch()
    } catch (e) {
      report(problem(e) + ' Check the current state before retrying.')
    } finally {
      lock(false)
    }
  }
  const turnPath = path + '/turns/' + encodeURIComponent(turn?.id ?? '')
  async function send(steer = false) {
    const message = text.trim()
    if (!message) return
    await run(async () => {
      if (steer) await http.post(turnPath + '/steer', { text: message })
      else {
        const sent = (await http.post<Turn>(path + '/turns', { text: message })).data
        setLast(sent)
      }
      if (!native)
        append((old) => [...old, ...(turn?.result?.text ? ['Agent · ' + turn.result.text] : []), 'You · ' + message])
      activity([])
      write('')
    })
  }
  return (
    <section className="flex min-w-0 flex-1 flex-col">
      <header className="flex flex-wrap items-center gap-2 border-b border-border px-4 py-3">
        <Button variant="quiet" size="sm" className="md:hidden" onClick={back}>
          Back
        </Button>
        <div className="min-w-0 flex-1">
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
              <h2 className="truncate font-semibold">{label(entry)}</h2>
              <Button size="sm" variant="quiet" onClick={() => rename(true)}>
                Rename
              </Button>
            </div>
          )}
          <p className="truncate text-meta text-muted-foreground" title={entry.agent_id}>
            {entry.box_name} / {entry.provider} · {entry.agent_id}
          </p>
        </div>
        {active && (
          <Button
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
      <div className="min-h-0 flex-1 overflow-y-auto p-4 sm:p-6">
        <div className="mx-auto grid max-w-3xl gap-5 break-words [overflow-wrap:anywhere]">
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
              {!native && (
                <p className="text-meta text-muted-foreground">
                  Codex · This preview shows the current conversation and latest saved result.
                </p>
              )}
              {!messages.length && !transcript.length && !turn && (
                <p className="py-10 text-center text-muted-foreground">Send a task to get started.</p>
              )}
              {messages
                .slice()
                .reverse()
                .map((m, i) => {
                  const content = m.content ?? m.text ?? m.error
                  if (!content) return null
                  return (
                    <article
                      key={m.id || i}
                      className={cn(
                        'max-w-full whitespace-pre-wrap text-body leading-relaxed',
                        m.type === 'user' && 'ml-auto rounded-xl bg-muted px-4 py-3',
                      )}
                    >
                      <h3 className="mb-1 text-meta font-semibold text-muted-foreground">
                        {m.type === 'user' ? 'You' : entry.provider}
                      </h3>
                      {(Array.isArray(content) ? content : [content]).map((part, j) =>
                        part && typeof part === 'object' && part.type !== 'text' ? (
                          <details key={j} className="my-2 rounded-control border border-border p-3">
                            <summary className="cursor-pointer font-mono text-meta">
                              {String(part.tool ?? part.type ?? 'Details')}
                            </summary>
                            <pre className="mt-2 whitespace-pre-wrap text-meta">{describePart(part)}</pre>
                          </details>
                        ) : (
                          <span key={j}>{describePart(part)}</span>
                        ),
                      )}
                    </article>
                  )
                })}
              {transcript.map((t, i) => (
                <p key={i} className="whitespace-pre-wrap">
                  {t}
                </p>
              ))}
              {(!native || history.isError) && turn?.result?.text && (
                <p className="whitespace-pre-wrap">{turn.result.text}</p>
              )}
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
              {turn?.requests?.map((req) => (
                <div className="rounded-xl border border-border p-4" key={req.id}>
                  <h3 className="font-semibold">
                    {req.kind.type === 'permission' ? 'Permission required' : req.kind.text}
                  </h3>
                  {req.kind.type === 'permission' ? (
                    <>
                      <pre className="my-3 max-h-48 overflow-auto whitespace-pre-wrap text-meta">
                        {req.kind.tool} {JSON.stringify(req.kind.arguments, null, 2)}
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
                            {approved ? 'Allow' : 'Deny'}
                          </Button>
                        ))}
                      </div>
                    </>
                  ) : (
                    <form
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
          <div ref={bottom} />
        </div>
      </div>
      <footer className="border-t border-border p-4">
        {error && (
          <p role="alert" className="mb-2 text-destructive">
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
          <textarea
            className={cn(field, 'min-h-20 resize-y')}
            aria-label="Message"
            placeholder="Describe a task or ask a follow-up…"
            value={text}
            disabled={busy || !running}
            onChange={(e) => write(e.target.value)}
            onKeyDown={(e) => {
              if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && online) {
                e.preventDefault()
                void send()
              }
            }}
          />
          <div className="mt-2 flex flex-wrap items-center gap-2">
            <span role="status" className="mr-auto text-meta text-muted-foreground">
              {online ? '● Live' : running ? 'Stream offline' : 'Offline'} · {turn?.status ?? entry.box_state}
            </span>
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
              <Button
                type="button"
                variant="outline"
                disabled={!online || busy || !text.trim()}
                onClick={() => send(true)}
              >
                Steer
              </Button>
            )}
            <Button disabled={!online || busy || !text.trim() || (!!active && !native)}>
              {active && native ? 'Queue' : 'Send'}
            </Button>
          </div>
        </form>
      </footer>
    </section>
  )
}
