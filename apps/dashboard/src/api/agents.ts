// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import type { AxiosInstance } from 'axios'
import { z } from 'zod'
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
export const isClaudeChat = (entry: AgentEntry) => entry.provider === 'claude' && entry.agent_id.startsWith('claude_')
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
  /** Messages wait and nothing runs. Set by the page, which reads the state twice to tell. */
  resting?: boolean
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
export type AgentModel = { id: string; name: string; reasoning_levels: string[] }
/** Without `reasoning`, a different model starts at its own default. */
export type SendOptions = { model?: string; reasoning?: string }
/** What an agent can run, and what it runs now. */
export type AgentModels = { models: AgentModel[]; current: SendOptions }
export type AgentItemPage = { items: AgentItem[]; turns: AgentTurn[]; next_page_token: string | null }

export type KeyScope = 'personal' | 'organization'
type ClaudeConnection = { id?: string; scope: KeyScope; label: string; keep_chats?: boolean }
type ClaudePolicy = { personal_only: boolean } | { automatic_fallback: boolean }
type ClaudeProof = { attempt_id: string; code: string } | { token: string }
const claudeAttempt = z.object({
  id: z.uuid(),
  url: z.string().regex(/^https:\/\/claude\.ai\/oauth\/authorize\?[^\s#]+$/),
  expires_at: z.string().refine((value) => Date.parse(value) > Date.now()),
})
export type ClaudeAttempt = z.infer<typeof claudeAttempt>
export type UsageWindow = { utilization: number; reset_at?: string }
export type KeyUsage = {
  remaining?: number
  limit?: number
  reset_at?: string
  five_hour?: UsageWindow
  seven_day?: UsageWindow
}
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
  fallback_agent?: FallbackAgent['agent']
  model?: string
  status: 'active' | 'quota' | 'expired' | 'revoked'
  next?: { label: string; scope: KeyScope; revision: string }
  reset_at?: string
  usage?: KeyUsage
  usage_at?: string
}
export type AgentAccount = {
  provider: string
  /** Named keys and Claude plans have an ID. Other accounts use the provider alone. */
  id?: string
  label?: string
  scope?: KeyScope
  /** Eligible named keys by agent and full model ID, e.g. opencode/foundry/production. */
  fallback_ids_by_model?: Record<string, string[]>
  is_default?: boolean
  allowed_models?: string[]
  usage?: KeyUsage
  usage_at?: string
  limited_until?: string
  name?: string
  /** `in_box`: the person signs in inside each agent, so there is nothing to connect. */
  status: 'connected' | 'expired' | 'none' | 'in_box' | 'unavailable'
  /** Why a connected account cannot be used here. Without it, `unavailable` means not offered yet. */
  message?: string
  /** Why the last one-time code did not connect this account. */
  sign_in_error?: string
  connected_at?: string
  expires_at?: string
  auto_renew?: boolean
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
export type SignInAnswer = { code: string; state: string; client_id?: string }
export type FallbackAgent = {
  agent: 'codex' | 'opencode'
  account: string
  credential_id?: string
  model: string
}
export type StartInput = {
  task: string
  agent: string
  account: string
  model: string
  repository?: string
  credential_id?: string
  fallback_ids?: string[]
  fallback_agent?: FallbackAgent
}
export type TerminalInput = { task?: string; repository?: string } & (
  | { agent: string; account?: never; model?: never }
  | { agent: 'codex'; account: 'chatgpt'; model: string }
)

export type AgentStatus = 'needs_input' | 'working' | 'idle' | 'failed' | 'unavailable'
/** What an agent does now, and the newest turn when that is needed to tell. */
export type AgentNow = { state: AgentState; latest?: AgentTurn }
/** Whether `state` alone says what to show. An agent at rest also needs its newest turn. */
export const isBusy = ({ status, queued_turn_ids, requests }: AgentState) =>
  status === 'busy' || queued_turn_ids.length > 0 || requests.length > 0

const isResting = ({ active_turn_id, queued_turn_ids, requests }: AgentState) =>
  !active_turn_id && queued_turn_ids.length > 0 && !requests.length
/** A message that was just sent looks the same as one that waits after a stop, until the agent takes it. */
const TAKES_A_MESSAGE_MS = 1000

export function agentStatus(boxState: string, now?: AgentNow): { status: AgentStatus; need?: string } {
  // A sleeping Box keeps its conversation, so the agent waits rather than fails.
  if (boxState !== 'started') return { status: 'idle' }
  if (!now) return { status: 'unavailable' }
  const { state, latest } = now
  const [request] = state.requests
  if (request)
    return {
      status: 'needs_input',
      need: request.kind.type === 'permission' ? 'Approval needed' : 'Asked a question',
    }
  if (state.resting && latest?.status === 'cancelled') return { status: 'idle' }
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
  const claude = base + '/agent-accounts/claude-plan'
  const box = (id: string) => `${base}/boxes/${segment(id)}`
  const agent = (boxId: string, id: string) => `${box(boxId)}/agents/${segment(id)}`
  const get = async <T>(url: string, signal?: AbortSignal, params?: object) =>
    (await http.get<T>(url, { signal, params })).data
  const post = async <T>(url: string, body?: object, headers?: Record<string, string>) =>
    (await http.post<T>(url, body, { headers })).data

  // An intermediary may drop the response while the API still holds the original sign-in.
  const watchClaude = async (connection: ClaudeConnection, attempt: ClaudeAttempt, signal: AbortSignal) => {
    const expires = Date.parse(attempt.expires_at)
    let backoff = 0
    while (!signal.aborted && Date.now() < expires) {
      try {
        const { data } = await http.post<{ waiting: boolean }>(
          claude + '/attempt',
          { ...connection, attempt_id: attempt.id, action: 'check' },
          { signal, timeout: Math.max(1, Math.min(expires - Date.now(), 10_000)) },
        )
        if (data.waiting !== true) return
        backoff = 0
      } catch (error) {
        // Retry only status reads within the original deadline, never the one-use code.
        if (!isUnanswered(error) && !(error instanceof BoxliteError && error.statusCode === 503)) throw error
        backoff = Math.min(10_000, backoff ? backoff * 2 : 500)
      }
      if (signal.aborted) return
      const delay = Math.min(expires - Date.now(), backoff || 10_000)
      await new Promise<void>((resolve) => {
        const done = () => {
          clearTimeout(timer)
          signal.removeEventListener('abort', done)
          resolve()
        }
        const timer = setTimeout(done, delay)
        signal.addEventListener('abort', done, { once: true })
      })
    }
  }

  const state = async (boxId: string, id: string, signal?: AbortSignal): Promise<AgentState> => {
    const read = () => get<AgentState>(agent(boxId, id) + '/state', signal)
    const first = await read()
    if (!isResting(first)) return first
    await new Promise((resolve) => setTimeout(resolve, TAKES_A_MESSAGE_MS))
    const second = await read()
    return { ...second, resting: isResting(second) }
  }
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
      return isBusy(now.state) && !now.state.resting
        ? now
        : { ...now, latest: await readLatestTurn(items(box_id, agent_id, signal)) }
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
    /** Fails with 409 when `options` name another model or effort than the agent uses while it works. */
    send: (boxId: string, id: string, text: string, options?: SendOptions) =>
      post<{ id: string }>(agent(boxId, id) + '/turns', { text, options }),
    models: async (boxId: string, id: string, signal?: AbortSignal): Promise<AgentModels> => {
      const [{ models }, { config }] = await Promise.all([
        get<{ models: AgentModel[] }>(agent(boxId, id) + '/models', signal),
        get<{ config: SendOptions }>(agent(boxId, id), signal),
      ])
      return { models, current: { model: config.model, reasoning: config.reasoning } }
    },
    /** Returns the ID the message has while it waits for the next step. */
    steer: (boxId: string, id: string, turn: string, text: string) =>
      post<{ id: string }>(`${agent(boxId, id)}/turns/${segment(turn)}/steer`, { text }),
    promote: (boxId: string, id: string, turn: string) => post(`${agent(boxId, id)}/turns/${segment(turn)}/promote`),
    /** Takes back a message that waits. It fails with 409 once the message started, and never stops a turn. */
    remove: (boxId: string, id: string, turn: string) => post(`${agent(boxId, id)}/turns/${segment(turn)}/remove`),
    /** Writes one file to `path` in the Box, and creates the folders on the way. */
    upload: (boxId: string, path: string, file: File) =>
      http.put(box(boxId) + '/files', tar(file), {
        params: { path },
        headers: { 'Content-Type': 'application/x-tar' },
      }),
    interrupt: (boxId: string, id: string, turn: string) =>
      post(`${agent(boxId, id)}/turns/${segment(turn)}/interrupt`),
    respond: (boxId: string, id: string, request: string, response: object) =>
      post(`${agent(boxId, id)}/requests/${segment(request)}/respond`, { response }),

    accounts: (signal?: AbortSignal) =>
      get<{
        items: AgentAccount[]
        can_manage?: boolean
        shared?: boolean
        claude_personal_only?: boolean
        claude_automatic_fallback?: boolean
      }>(base + '/agent-accounts', signal),
    claudePolicy: (policy: ClaudePolicy) => post<void>(claude + '/policy', policy),
    refreshClaudeUsage: (id: string) => post<void>(claude + '/usage', { id }),
    orderClaude: (ids: string[]) => post<void>(claude + '/order', { ids }),
    removeClaude: async (id: string) => (await http.delete<void>(claude + '/' + segment(id))).data,
    completeClaude: (connection: ClaudeConnection, proof: ClaudeProof) =>
      post<{ id: string }>(claude + '/complete', { ...connection, ...proof }),
    cancelClaude: (connection: ClaudeConnection, attempt_id: string) =>
      post(claude + '/attempt', { ...connection, attempt_id, action: 'cancel' }),
    // The replica that owns the sign-in stays alive while this response is open.
    connectClaude: async (
      connection: ClaudeConnection,
      signal: AbortSignal,
      ready: (attempt: ClaudeAttempt) => void,
    ) => {
      const { data } = await http.post<ReadableStream<Uint8Array>>(claude + '/connect', connection, {
        adapter: 'fetch',
        responseType: 'stream',
        signal,
        headers: { Accept: 'application/x-ndjson' },
      })
      const reader = data.pipeThrough(new TextDecoderStream()).getReader()
      let first = ''
      let attempt: ClaudeAttempt | undefined
      try {
        while (true) {
          const { done, value } = await reader.read()
          if (done) return
          if (attempt) continue
          first += value
          if (first.length > 16_384) throw Error('Sign-in response too large')
          if (first.includes('\n')) {
            attempt = claudeAttempt.parse(JSON.parse(first.split('\n')[0]))
            ready(attempt)
          }
        }
      } catch (error) {
        if (!attempt || signal.aborted) throw error
        await watchClaude(connection, attempt, signal)
      } finally {
        await reader.cancel().catch(() => undefined)
      }
    },
    addKey: (input: NamedKey) => post(base + '/agent-keys', input),
    testKey: (id: string) => post(`${base}/agent-keys/${segment(id)}/test`),
    removeKey: async (id: string) =>
      (await http.delete<{ revoked?: boolean }>(`${base}/agent-keys/${segment(id)}`)).data,
    sessionKey: async (boxId: string, signal?: AbortSignal) =>
      (await get<SessionKey | null>(`${base}/agent-keys/boxes/${segment(boxId)}`, signal)) || null,
    switchKey: (boxId: string, revision: string) =>
      post<void>(`${base}/agent-keys/boxes/${segment(boxId)}/switch`, { revision }),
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
    open: (input: TerminalInput, key: string) =>
      post<{ id: string }>(base + '/agent-starts/terminal', input, { 'Idempotency-Key': key }),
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

/** An archive of one file, as the files route expects. The file gets its name from the path it is written to. */
function tar(file: File): Blob {
  const header = new Uint8Array(512)
  const put = (at: number, text: string) => header.set(new TextEncoder().encode(text), at)
  const octal = (value: number, digits: number) => value.toString(8).padStart(digits, '0')
  put(0, 'file')
  put(100, octal(0o644, 7))
  put(108, octal(0, 7))
  put(116, octal(0, 7))
  put(124, octal(file.size, 11))
  put(136, octal(Math.floor(Date.now() / 1000), 11))
  // The checksum counts its own field as spaces.
  put(148, ' '.repeat(8))
  put(156, '0')
  put(257, 'ustar\x0000')
  put(
    148,
    octal(
      header.reduce((sum, byte) => sum + byte, 0),
      6,
    ) + '\0 ',
  )
  // The content fills whole blocks, and two empty blocks end the archive.
  return new Blob([header, file, new Uint8Array((512 - (file.size % 512)) % 512), new Uint8Array(1024)])
}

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
