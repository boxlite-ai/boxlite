// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import type { AxiosInstance } from 'axios'
import { readLatestTurn, type ReadPage } from './agent-history'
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
  turn_id?: string
  kind: { type: string; text?: string; schema?: unknown; tool?: string; arguments?: unknown }
}
/** What an agent does at this moment. It does not say how the last turn ended. */
export type AgentState = {
  status: string
  active_turn_id: string | null
  queued_turn_ids: string[]
  requests: AgentRequest[]
}
/** `text` is the message of a turn that waits. Any other turn has its message among the items. */
export type AgentTurn = { id: string; status: string; text: string | null; error: string | null }
export type FileChange = {
  kind: 'add' | 'delete' | 'modify' | 'move' | 'copy'
  path: string
  old_path: string | null
  patch: string | null
}
export type AgentTool = {
  name: string
  title: string | null
  input: unknown
  output: string | null
  changes: FileChange[]
}
export type PlanEntry = { content: string; status: 'pending' | 'in_progress' | 'completed' }
export type AgentItem = {
  id: string
  turn_id: string | null
  type: 'user_message' | 'agent_message' | 'reasoning' | 'tool_call' | 'plan' | 'compaction'
  status: 'pending' | 'in_progress' | 'completed' | 'failed'
  text: string | null
  tool: AgentTool | null
  plan: PlanEntry[] | null
  error: { message: string } | null
  truncated: boolean
}
export type AgentItemPage = { items: AgentItem[]; turns: AgentTurn[]; next_page_token: string | null }

export type KeyScope = 'personal' | 'organization'
export type KeyUsage = { remaining?: number; limit?: number; reset_at?: string }
export type NamedKey = {
  id?: string
  provider: string
  key: string
  fields?: Record<string, string>
  label: string
  scope: KeyScope
  is_default?: boolean
  allowed_models?: string[]
}
export type SessionKey = {
  label: string
  scope: KeyScope
  switched: boolean
  status: 'active' | 'quota' | 'expired' | 'revoked'
  reset_at?: string
  usage?: KeyUsage
}
export type AgentAccount = {
  provider: string
  /** Only named keys have an ID. A provider alone identifies a personal connection. */
  id?: string
  label?: string
  scope?: KeyScope
  /** Eligible named keys by agent and full model ID, e.g. opencode/foundry/production. */
  fallback_ids_by_model?: Record<string, string[]>
  is_default?: boolean
  allowed_models?: string[]
  usage?: KeyUsage
  name?: string
  /** `in_box`: the person signs in inside each agent, so there is nothing to connect. */
  status: 'connected' | 'expired' | 'none' | 'in_box' | 'unavailable'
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
export type StartInput = {
  task: string
  agent: string
  account: string
  model: string
  repository?: string
  credential_id?: string
  fallback_ids?: string[]
}

export type AgentStatus = 'needs_input' | 'working' | 'idle' | 'failed'
/** What an agent does now, and the newest turn when that is needed to tell. */
export type AgentNow = { state: AgentState; latest?: AgentTurn }
/** Whether `state` alone says what to show. An agent at rest also needs its newest turn. */
export const isBusy = ({ status, queued_turn_ids, requests }: AgentState) =>
  status === 'busy' || queued_turn_ids.length > 0 || requests.length > 0

export function agentStatus(boxState: string, now?: AgentNow): { status: AgentStatus; need?: string } {
  // A sleeping Box keeps its conversation, so the agent waits rather than fails.
  if (boxState !== 'started' || !now) return { status: 'idle' }
  const { state, latest } = now
  const [request] = state.requests
  if (request)
    return {
      status: 'needs_input',
      need: request.kind.type === 'permission' ? 'Approval needed' : 'Asked a question',
    }
  if (isBusy(state) || latest?.status === 'running') return { status: 'working' }
  // Codex does not go back to `ready` after a turn that failed, so the turn decides.
  return { status: latest?.status === 'failed' ? 'failed' : 'idle' }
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

  const state = (boxId: string, id: string, signal?: AbortSignal) =>
    get<AgentState>(agent(boxId, id) + '/state', signal)
  const items =
    (boxId: string, id: string, signal?: AbortSignal): ReadPage =>
    (page) =>
      get<AgentItemPage>(agent(boxId, id) + '/items', signal, page)

  return {
    list: async (signal?: AbortSignal) => (await get<{ items: AgentEntry[] }>(base + '/agents', signal)).items,
    state,
    items,
    now: async ({ box_id, agent_id }: Pick<AgentEntry, 'box_id' | 'agent_id'>, signal?: AbortSignal) => {
      const now: AgentNow = { state: await state(box_id, agent_id, signal) }
      return isBusy(now.state) ? now : { ...now, latest: await readLatestTurn(items(box_id, agent_id, signal)) }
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
    send: (boxId: string, id: string, text: string) => post<{ id: string }>(agent(boxId, id) + '/turns', { text }),
    /** Returns the ID the message has while it waits for the next step. */
    steer: (boxId: string, id: string, turn: string, text: string) =>
      post<{ id: string }>(`${agent(boxId, id)}/turns/${segment(turn)}/steer`, { text }),
    promote: (boxId: string, id: string, turn: string) => post(`${agent(boxId, id)}/turns/${segment(turn)}/promote`),
    interrupt: (boxId: string, id: string, turn: string) =>
      post(`${agent(boxId, id)}/turns/${segment(turn)}/interrupt`),
    respond: (boxId: string, id: string, request: string, response: object) =>
      post(`${agent(boxId, id)}/requests/${segment(request)}/respond`, { response }),

    accounts: (signal?: AbortSignal) =>
      get<{ items: AgentAccount[]; can_manage?: boolean; shared?: boolean }>(base + '/agent-accounts', signal),
    addKey: (input: NamedKey) => post(base + '/agent-keys', input),
    testKey: (id: string) => post(`${base}/agent-keys/${segment(id)}/test`),
    removeKey: async (id: string) =>
      (await http.delete<{ revoked?: boolean }>(`${base}/agent-keys/${segment(id)}`)).data,
    sessionKey: async (boxId: string, signal?: AbortSignal) =>
      (await get<SessionKey | null>(`${base}/agent-keys/boxes/${segment(boxId)}`, signal)) || null,
    connect: (provider: string) =>
      post<{ url: string; code?: string }>(`${base}/agent-accounts/${segment(provider)}/connect`),
    /** `fields` is what the provider needs besides the key, such as a region. */
    connectKey: (provider: string, key: string, fields?: Record<string, string>) =>
      post(`${base}/agent-accounts/${segment(provider)}/connect`, { key, fields }),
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
    /** Opens an agent that has its own screen and sign-in. */
    open: (agent: string, key: string, task?: string, repository?: string) =>
      post<{ id: string }>(base + '/agent-starts/terminal', { agent, task, repository }, { 'Idempotency-Key': key }),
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
