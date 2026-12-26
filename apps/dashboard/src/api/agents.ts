// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import type { AxiosInstance } from 'axios'
import type { AgentEvent } from './agent-live'
import { BoxliteError } from './errors'

export type AgentEntry = {
  box_id: string
  box_name: string
  box_state: string
  agent_id: string
  provider: string
  title: string | null
  turn_id: string | null
  updated_at: string
  /** Set only for the person who started the agent, so nobody is asked to sign in to the agent of someone else. */
  account?: string | null
  repository?: string | null
  /** The agent can never use an account again, even one that is connected again. */
  key_revoked?: boolean
}
export type AgentRequest = {
  id: string
  kind: { type: string; text?: string; schema?: unknown; tool?: string; arguments?: unknown }
}
export type AgentTurn = {
  id: string
  status: string
  result?: { text?: string | null; error?: string | null } | null
  requests?: AgentRequest[]
}
export type HistoryTurn = { id: string; status?: string; input?: { text?: string }; items: unknown[] }
export type HistoryPage = { items: HistoryTurn[]; queue?: { id: string }[]; next_page_token?: string }

/** A sign-in a person connects once and every agent they start can use. */
export type AgentAccount = {
  provider: string
  name?: string
  status: 'connected' | 'expired' | 'none' | 'unavailable'
  /** Why a connected account cannot be used here. Without it, `unavailable` means not offered yet. */
  message?: string
  connected_at?: string
  expires_at?: string
  /** What each agent can run with this account. Agents name the same model differently. */
  models: Record<string, string[]>
}
export type AgentStart = {
  id: string
  task: string
  agent: string
  phase: 'box' | 'install' | 'repository' | 'agent' | 'done'
  error?: string
  box_id?: string
  agent_id?: string
}
/** What the provider's sign-in page sends back through the browser. */
export type SignInAnswer = { code: string; state: string; client_id: string }
export type StartInput = { task: string; agent: string; account: string; model: string; repository?: string }

export type AgentStatus = 'needs_input' | 'working' | 'idle' | 'failed'
const RUNNING = ['running', 'queued', 'interrupting']

export function agentStatus(boxState: string, turn?: AgentTurn): { status: AgentStatus; need?: string } {
  // A sleeping Box keeps its conversation, so the agent waits rather than fails.
  if (boxState !== 'started') return { status: 'idle' }
  const request = turn?.requests?.[0]
  if (request)
    return {
      status: 'needs_input',
      need: request.kind.type === 'permission' ? 'Approval needed' : 'Asked a question',
    }
  if (turn && RUNNING.includes(turn.status)) return { status: 'working' }
  return { status: turn?.status === 'failed' ? 'failed' : 'idle' }
}

/** Whether nobody can tell if the server did what it was asked: it is still at it, or its answer got lost. */
export const isUnanswered = (error: unknown) =>
  !(error instanceof BoxliteError) ||
  !error.statusCode ||
  [502, 504].includes(error.statusCode) ||
  error.code === 'idempotency_in_progress'

const segment = encodeURIComponent

export function agentsApi(http: AxiosInstance, org: string) {
  const base = '/v1/' + segment(org)
  const box = (id: string) => `${base}/boxes/${segment(id)}`
  const agent = (boxId: string, id: string) => `${box(boxId)}/agents/${segment(id)}`
  const get = async <T>(url: string, signal?: AbortSignal, params?: object) =>
    (await http.get<T>(url, { signal, params })).data
  const post = async <T>(url: string, body?: object, headers?: Record<string, string>) =>
    (await http.post<T>(url, body, { headers })).data

  return {
    list: async (signal?: AbortSignal) => (await get<{ items: AgentEntry[] }>(base + '/agents', signal)).items,
    status: (e: { box_id: string; agent_id: string }, signal?: AbortSignal) =>
      get<AgentTurn>(agent(e.box_id, e.agent_id) + '/status', signal),
    history: async (boxId: string, id: string, pageToken?: string, signal?: AbortSignal) => {
      const read = () => get<HistoryPage>(agent(boxId, id) + '/turns', signal, { pageSize: 30, pageToken })
      try {
        return await read()
      } catch (error) {
        // History only reads. After a Box starts, its agent service runs once something asks for the agent.
        if (!(error instanceof BoxliteError && error.statusCode === 502)) throw error
        await get(agent(boxId, id), signal)
        return read()
      }
    },
    events: async (boxId: string, id: string, signal: AbortSignal) =>
      (
        await http.get<ReadableStream<Uint8Array>>(agent(boxId, id) + '/events', {
          adapter: 'fetch',
          responseType: 'stream',
          signal,
          headers: { Accept: 'text/event-stream' },
        })
      ).data,
    send: (boxId: string, id: string, text: string) => post<AgentTurn>(agent(boxId, id) + '/turns', { text }),
    steer: (boxId: string, id: string, turn: string, text: string) =>
      post(`${agent(boxId, id)}/turns/${segment(turn)}/steer`, { text }),
    promote: (boxId: string, id: string, turn: string) => post(`${agent(boxId, id)}/turns/${segment(turn)}/promote`),
    interrupt: (boxId: string, id: string, turn: string) =>
      post(`${agent(boxId, id)}/turns/${segment(turn)}/interrupt`),
    respond: (boxId: string, id: string, request: string, response: object) =>
      post(`${agent(boxId, id)}/requests/${segment(request)}/respond`, { response }),

    accounts: async (signal?: AbortSignal) =>
      (await get<{ items: AgentAccount[] }>(base + '/agent-accounts', signal)).items,
    connect: (provider: string) =>
      post<{ url: string; code?: string }>(`${base}/agent-accounts/${segment(provider)}/connect`),
    connectKey: (provider: string, key: string) => post(`${base}/agent-accounts/${segment(provider)}/connect`, { key }),
    /** The state starts with the organization the sign-in began in, which this tab may not have selected. */
    finishSignIn: (provider: string, answer: SignInAnswer) =>
      post(`/v1/${segment(answer.state.split('.')[0])}/agent-accounts/${segment(provider)}/complete`, answer),
    test: (provider: string) => post(`${base}/agent-accounts/${segment(provider)}/test`),
    /** `revoked` is false when the provider did not confirm that the session ended. */
    disconnect: async (provider: string) =>
      (await http.delete<{ revoked?: boolean }>(`${base}/agent-accounts/${segment(provider)}`)).data,

    /** The server answers a repeated `key` with the start it already made. */
    start: (input: StartInput, key: string) =>
      post<{ id: string }>(base + '/agent-starts', input, { 'Idempotency-Key': key }),
    starting: (id: string, signal?: AbortSignal) => get<AgentStart>(`${base}/agent-starts/${segment(id)}`, signal),

    wake: (boxId: string) => post(box(boxId) + '/start'),
    /** Ports something in the Box listens on, without the agents' own services. */
    ports: async (boxId: string) => {
      const { stdout } = await post<{ stdout: string }>(box(boxId) + '/exec', {
        command: 'sh',
        args: ['-c', 'cat /proc/net/tcp /proc/net/tcp6 2>/dev/null; true'],
        sync: true,
      })
      return listening(stdout)
    },
  }
}
export type AgentsApi = ReturnType<typeof agentsApi>

// OpenCode and Codex
const AGENT_SERVICE_PORTS = [47096, 47098]
const LISTEN = '0A'
export function listening(table: string): number[] {
  const ports = table.split('\n').flatMap((line) => {
    const [, local, , state] = line.trim().split(/\s+/)
    return state === LISTEN && local ? [parseInt(local.split(':').at(-1) ?? '', 16)] : []
  })
  return [...new Set(ports)].filter((port) => port && !AGENT_SERVICE_PORTS.includes(port)).sort((a, b) => a - b)
}

// The Runner emits one JSON data line per frame. Chunks may split a UTF-8 character or a frame.
export async function readAgentEvents(stream: ReadableStream<Uint8Array>, receive: (event: AgentEvent) => void) {
  const reader = stream.pipeThrough(new TextDecoderStream()).getReader()
  let rest = ''
  try {
    while (true) {
      const { value, done } = await reader.read()
      if (done) break
      rest += value
      const frames = rest.split(/\r?\n\r?\n/)
      rest = frames.pop() ?? ''
      if (rest.length > 2 * 1024 * 1024) throw Error('Event too large')
      for (const frame of frames) {
        const line = frame.split(/\r?\n/).find((v) => v.startsWith('data:'))
        if (!line) continue
        const event = JSON.parse(line.slice(5))
        if (typeof event?.kind === 'string') receive(event)
      }
    }
  } finally {
    await reader.cancel()
  }
}
