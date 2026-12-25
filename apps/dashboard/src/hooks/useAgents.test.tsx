// @vitest-environment jsdom
// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import axios from 'axios'
import { delay, http, HttpResponse } from 'msw'
import { setupServer } from 'msw/node'
import { afterAll, afterEach, beforeAll, beforeEach, expect, it, vi } from 'vitest'
import type { AgentEvent } from '@/api/agent-live'
import { agentKeys, useAgentList, useConversation } from './useAgents'

const api = vi.hoisted(() => ({}) as Record<string, unknown>)
vi.mock('./useApi', () => ({ useApi: () => api }))
vi.mock('./useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({ selectedOrganization: { id: 'org-1' } }),
}))

const server = setupServer()
let root: Root
let client: QueryClient
let shown: ReturnType<typeof useConversation>
function Conversation({ isNew }: { isNew: boolean }) {
  shown = useConversation('box-1', 'ses_1', true, isNew)
  return null
}

beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterAll(() => server.close())
beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  api.axiosInstance = axios.create({ baseURL: 'http://agents.test', adapter: 'fetch' })
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  root = createRoot(document.createElement('div'))
})
afterEach(() => {
  act(() => root.unmount())
  client.clear()
  server.resetHandlers()
})

const open = (isNew = false) =>
  act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        <Conversation isNew={isNew} />
      </QueryClientProvider>,
    ),
  )
const until = (check: () => void) => act(() => vi.waitFor(check, { timeout: 4500, interval: 25 }))
const agent = (path: string) => 'http://agents.test/v1/org-1/boxes/box-1/agents/ses_1' + path
const working = { id: 'turn_1', status: 'running', requests: [] }
const text = (delta: string, kind = 'session.text.delta') => ({
  kind,
  data: { data: { sessionID: 'ses_1', assistantMessageID: 'msg_1', ordinal: 0, delta } },
})

type Stream = { send: (event: AgentEvent) => void; close: () => void }
/** Answers each connection to the event stream with what `play` sends on it. */
function events(play: (stream: Stream, connection: number, signal: AbortSignal) => void) {
  let connections = 0
  return http.get(agent('/events'), ({ request }) => {
    const body = new ReadableStream<Uint8Array>({
      start(out) {
        const send = (event: AgentEvent) => out.enqueue(new TextEncoder().encode(`data: ${JSON.stringify(event)}\n\n`))
        play({ send, close: () => out.close() }, connections++, request.signal)
      },
    })
    return new HttpResponse(body, { headers: { 'Content-Type': 'text/event-stream' } })
  })
}

it('keeps reading the history while events arrive faster than a read finishes', async () => {
  let read = 0
  server.use(
    http.get(agent('/status'), () => HttpResponse.json(working)),
    http.get(agent('/turns'), async () => {
      const id = `turn_${read++}`
      await delay(500)
      return HttpResponse.json({ items: [{ id, items: [] }] })
    }),
    events(({ send }, _, signal) => {
      const timer = setInterval(() => (signal.aborted ? clearInterval(timer) : send({ kind: 'item/updated' })), 50)
    }),
  )
  await open()
  const seen = new Set<string>()
  await until(() => {
    const id = shown.history.data?.pages[0]?.items[0]?.id
    if (id) seen.add(id)
    expect(seen.size).toBeGreaterThanOrEqual(4)
  })
})

it('marks the missing beginning of a reply after the connection is lost', async () => {
  server.use(
    http.get(agent('/status'), () => HttpResponse.json(working)),
    http.get(agent('/turns'), () => HttpResponse.json({ items: [] })),
    events(({ send, close }, connection) => {
      if (connection) return send(text('second half'))
      send(text('', 'session.text.started'))
      send(text('first half'))
      close()
    }),
  )
  await open(true)
  await until(() => expect(shown.live.at(-1)?.text).toBe('first half'))
  await until(() => expect(shown.live.at(-1)?.text).toBe('… second half'))
})

it('reads the status again when a turn ends during a read, then closes the stream', async () => {
  let status = 'running'
  let closed = false
  server.use(
    http.get(agent('/status'), async () => {
      const answer = { ...working, status }
      await delay(500)
      return HttpResponse.json(answer)
    }),
    http.get(agent('/turns'), () => HttpResponse.json({ items: [] })),
    events(({ send }, _, signal) => {
      signal.addEventListener('abort', () => (closed = true))
      send({ kind: 'item/updated' })
      // The first event starts a read after 300 ms, so this one arrives while it runs.
      setTimeout(() => {
        status = 'completed'
        send({ kind: 'turn/completed' })
      }, 450)
    }),
  )
  await open()
  await until(() => expect(closed).toBe(true))
})

it('marks the missing beginning of a reply that goes on after an approval', async () => {
  let turn: object = working
  server.use(
    http.get(agent('/status'), () => HttpResponse.json(turn)),
    http.get(agent('/turns'), () => HttpResponse.json({ items: [] })),
    events(({ send }, connection) => {
      if (connection) return send(text('second half'))
      send(text('', 'session.text.started'))
      send(text('first half'))
      turn = { ...working, requests: [{ id: 'per_1', kind: { type: 'permission' } }] }
      send({ kind: 'permission.asked' })
    }),
  )
  await open(true)
  await until(() => expect(shown.turn.data?.requests).toHaveLength(1))
  turn = working
  await act(() => shown.refresh())
  await until(() => expect(shown.live.at(-1)?.text).toBe('… second half'))
})

it('keeps the last known status of an agent when one read of it fails', async () => {
  let list: ReturnType<typeof useAgentList> | undefined
  function List() {
    list = useAgentList()
    return null
  }
  let reads = 0
  const request = { id: 'per_1', kind: { type: 'permission' } }
  server.use(
    http.get('http://agents.test/v1/org-1/agents', () =>
      HttpResponse.json({ items: [{ box_id: 'box-1', box_state: 'started', agent_id: 'ses_1' }] }),
    ),
    http.get(agent('/status'), () =>
      ++reads === 2
        ? HttpResponse.json({}, { status: 502 })
        : HttpResponse.json({ id: 'turn_1', status: 'running', requests: [request] }),
    ),
  )
  await act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        <List />
      </QueryClientProvider>,
    ),
  )
  await until(() => expect(list?.agents?.[0]?.status).toBe('needs_input'))
  await act(async () => {
    await client.refetchQueries({ queryKey: agentKeys.statuses('org-1') })
    // The page draws the result just after the read ends.
    await delay(20)
  })
  expect(reads).toBe(2)
  expect(list?.agents?.[0]?.status).toBe('needs_input')
})
