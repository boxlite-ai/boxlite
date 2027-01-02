/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { http, HttpResponse, type HttpResponseResolver } from 'msw'
import type {
  AgentItemPage,
  AgentState,
  NamedKey,
  SendOptions,
  SessionKey,
  StartInput,
  TerminalInput,
} from '@/api/agents'
import { harness } from '@/components/agents/catalog'
import { mockAccounts, mockAgentModels, mockAgents, mockMessage, mockModels, type MockAgent } from './agent-fixtures'
import { MOCK_BOXES } from './fixtures'

const base = '*/v1/:organizationId/boxes/:boxId/agents'
const missing = () => HttpResponse.json({ message: 'Not found' }, { status: 404 })
const PHASES = ['box', 'install', 'repository', 'agent', 'done'] as const
const START_BOX = 'mock-box-running'
/** The ID of an agent that has its own screen, and no conversation. */
const TERMINAL = 'terminal'

type Body = { text?: string; options?: SendOptions }
type Call = { agent: MockAgent; body: Body; param: (name: string) => string; query: URLSearchParams }

type Conversation = Pick<MockAgent, 'turns' | 'queue' | 'requests'>
export function stateOf({ turns, queue, requests }: Conversation): AgentState {
  const running = turns.find((turn) => turn.status === 'running')
  return {
    status: running ? 'busy' : 'ready',
    active_turn_id: running?.id ?? null,
    queued_turn_ids: queue.map(({ id }) => id),
    requests,
  }
}
/** Newest first. The token counts the items given before. */
export function itemsOf({ turns, queue }: Conversation, query: URLSearchParams): AgentItemPage {
  const start = Number(query.get('pageToken') ?? 0)
  const all = turns.flatMap((turn) => turn.items).reverse()
  const items = all.slice(start, start + Number(query.get('pageSize') ?? 50))
  const listed = new Set(items.map((item) => item.turn_id))
  const queued = start ? [] : queue.map(({ id, text }) => ({ id, status: 'queued', text, error: null })).reverse()
  const begun = turns
    .filter((turn) => listed.has(turn.id))
    .map(({ id, status, error = null }) => ({ id, status, text: null, error }))
  const end = start + items.length
  return {
    items,
    turns: [...queued, ...begun.reverse()],
    next_page_token: end < all.length ? String(end) : null,
  }
}

const configOf = (agent: MockAgent) => ({
  model: agent.model ?? mockAgentModels(agent)[0]?.id,
  reasoning: agent.reasoning ?? 'default',
})

/** Each call starts from the untouched samples. */
export function createAgentHandlers() {
  const agents = mockAgents()
  const accounts = mockAccounts()
  const endpoints = new Map<string, string>()
  const payers = new Map<string, SessionKey>()
  const revoked = new Set<MockAgent>()
  const starts = new Map<string, StartInput & { agentId: string; reads: number }>()
  let nextId = 1

  // Resolve the agent once, so each route below only describes its own effect.
  const forAgent =
    (reply: (call: Call) => Response): HttpResponseResolver =>
    async ({ params, request }) => {
      const agent = agents.find((a) => a.id === params.agentId && a.boxId === params.boxId)
      if (!agent) return missing()
      const text = await request.text()
      const query = new URL(request.url).searchParams
      return reply({ agent, body: text ? JSON.parse(text) : {}, param: (name) => String(params[name]), query })
    }
  const forAccount =
    (reply: (account: (typeof accounts)[number]) => Response): HttpResponseResolver =>
    ({ params }) => {
      const account = accounts.find((item) => item.provider === params.provider)
      return account ? reply(account) : missing()
    }
  const begin = (agent: MockAgent, id: string, text = '') =>
    agent.turns.push({ id, status: 'running', items: [mockMessage(id, id, text)] })
  const addStart = (input: StartInput, agentId: string) => {
    const id = `start_mock${nextId++}`
    starts.set(id, { ...input, agentId, reads: 0 })
    return HttpResponse.json({ id }, { status: 201 })
  }
  /** A message that joins the running turn begins a turn of its own in OpenCode, but not in Codex. */
  const join = (agent: MockAgent, id: string, text = '') => {
    const turn = agent.turns.at(-1)
    if (agent.provider === 'codex' && turn) turn.items.push(mockMessage(turn.id, id, text))
    else begin(agent, id, text)
  }

  return [
    http.get('*/v1/:organizationId/agents', () =>
      HttpResponse.json({
        items: agents.flatMap((agent) => {
          const box = MOCK_BOXES.find((b) => b.id === agent.boxId)
          if (!box) return []
          return {
            box_id: box.id,
            box_name: box.name,
            box_state: box.state,
            agent_id: agent.id,
            provider: agent.provider,
            title: agent.title,
            turn_id: agent.turns.at(-1)?.id ?? null,
            updated_at: box.updatedAt,
            account: agent.account,
            repository: agent.repository,
            key_revoked: revoked.has(agent),
          }
        }),
      }),
    ),
    http.get('*/v1/:organizationId/agent-accounts', () => {
      const items = accounts.map((account) => {
        if (!account.id) return account
        const endpoint = endpoints.get(account.id)
        const fallback_ids_by_model: Record<string, string[]> = {}
        if (endpoint) {
          const peers = [...endpoints].flatMap(([id, other]) => (id !== account.id && endpoint === other ? [id] : []))
          if (peers.length)
            for (const [agent, models] of Object.entries(account.models))
              for (const model of models) fallback_ids_by_model[`${agent}/${model}`] = peers
        }
        return { ...account, fallback_ids_by_model }
      })
      return HttpResponse.json({ items, can_manage: true })
    }),
    http.get('*/v1/:organizationId/agent-keys/boxes/:boxId', ({ params }) =>
      HttpResponse.json(payers.get(String(params.boxId)) ?? null),
    ),
    http.post('*/v1/:organizationId/agent-keys', async ({ request }) => {
      const {
        id = crypto.randomUUID(),
        provider,
        label,
        scope,
        fields = {},
        is_default,
        allowed_models,
      } = (await request.json()) as NamedKey
      if (provider === 'opencode-go' && scope === 'organization') return new HttpResponse(null, { status: 400 })
      if (provider !== 'opencode-go')
        endpoints.set(
          id,
          JSON.stringify([provider, fields.address, fields.region, fields.resource, fields.format ?? 'chat']),
        )
      const account = {
        id,
        provider,
        label,
        scope,
        is_default,
        allowed_models,
        status: 'connected' as const,
        models: mockModels(provider),
      }
      const row = accounts.findIndex((item) => item.id === id)
      if (row < 0) accounts.push(account)
      else accounts[row] = account
      return HttpResponse.json({ id })
    }),
    http.post('*/v1/:organizationId/agent-keys/:id/test', ({ params }) =>
      accounts.some((item) => item.id === params.id) ? new HttpResponse(null, { status: 204 }) : missing(),
    ),
    http.delete('*/v1/:organizationId/agent-keys/:id', ({ params }) => {
      const row = accounts.findIndex((item) => item.id === params.id)
      if (row < 0) return missing()
      endpoints.delete(String(params.id))
      accounts.splice(row, 1)
      return new HttpResponse(null, { status: 204 })
    }),
    // Mock sign-ins are approved as soon as the dialog opens.
    http.post(
      '*/v1/:organizationId/agent-accounts/:provider/connect',
      forAccount((account) => {
        account.status = 'connected'
        account.connected_at = new Date().toISOString()
        if (!account.models.opencode) account.models = mockModels(account.provider)
        if (account.provider === 'chatgpt') return HttpResponse.json({ url: 'https://example.com/approve' })
        return HttpResponse.json({ url: 'https://example.com/device', code: 'MOCK-CODE' })
      }),
    ),
    http.post(
      '*/v1/:organizationId/agent-accounts/:provider/test',
      forAccount((account) => new HttpResponse(null, { status: account.status === 'connected' ? 204 : 409 })),
    ),
    http.delete(
      '*/v1/:organizationId/agent-accounts/:provider',
      forAccount((account) => {
        account.status = 'none'
        for (const agent of agents) if (agent.account === account.provider) revoked.add(agent)
        return HttpResponse.json({ revoked: true })
      }),
    ),
    http.post('*/v1/:organizationId/agent-starts', async ({ request }) => {
      const input = (await request.json()) as StartInput
      return addStart(input, ['codex', 'opencode'].includes(input.agent) ? `ses_mock${nextId++}` : TERMINAL)
    }),
    http.post('*/v1/:organizationId/agent-starts/terminal', async ({ request }) => {
      const { agent, task, repository } = (await request.json()) as TerminalInput
      const choices = harness(agent).accounts
      if (!accounts.some((item) => item.status === 'in_box' && choices.includes(item.provider)))
        return HttpResponse.json({ message: 'This agent is not available yet.' }, { status: 400 })
      return addStart({ task: task || agent, agent, repository, account: '', model: '' }, TERMINAL)
    }),
    // Each read moves the start one phase on, so the progress shows without a timer.
    http.get('*/v1/:organizationId/agent-starts/:startId', ({ params }) => {
      const start = starts.get(String(params.startId))
      if (!start) return missing()
      const phase = PHASES[Math.min(start.reads++, PHASES.length - 1)]
      const { agentId, agent: provider, account, repository, task } = start
      if (phase === 'done' && !agents.some((agent) => agent.id === agentId)) {
        const payment = start.credential_id && accounts.find((item) => item.id === start.credential_id)
        if (payment && payment.label && payment.scope)
          payers.set(START_BOX, { label: payment.label, scope: payment.scope, status: 'active', switched: false })
        const id = `msg_mock${nextId++}`
        const title = agentId === TERMINAL ? null : task.split('\n')[0]
        const started: MockAgent = {
          id: agentId,
          boxId: START_BOX,
          provider,
          title,
          account,
          repository,
          turns: [],
          queue: [],
          requests: [],
          model: start.model || undefined,
        }
        if (agentId !== TERMINAL) begin(started, id, task)
        agents.unshift(started)
      }
      return HttpResponse.json({
        id: params.startId,
        task,
        agent: provider,
        phase,
        box_id: START_BOX,
        agent_id: agentId,
      })
    }),
    http.get(
      `${base}/:agentId/models`,
      forAgent(({ agent }) => HttpResponse.json({ models: mockAgentModels(agent) })),
    ),
    http.get(
      `${base}/:agentId`,
      forAgent(({ agent }) => HttpResponse.json({ id: agent.id, config: configOf(agent) })),
    ),
    http.get(
      `${base}/:agentId/state`,
      forAgent(({ agent }) => HttpResponse.json(stateOf(agent))),
    ),
    http.get(
      `${base}/:agentId/items`,
      forAgent(({ agent, query }) => HttpResponse.json(itemsOf(agent, query))),
    ),
    // The stream stays open and silent. The page also polls, so sample turns still update.
    http.get(
      `${base}/:agentId/events`,
      forAgent(() => new HttpResponse(new ReadableStream(), { headers: { 'Content-Type': 'text/event-stream' } })),
    ),
    http.post(
      `${base}/:agentId/turns`,
      forAgent(({ agent, body }) => {
        const id = `msg_mock${nextId++}`
        const waits = agent.turns.at(-1)?.status === 'running'
        const now = configOf(agent)
        const { model = now.model, reasoning = model === now.model ? now.reasoning : 'default' } = body.options ?? {}
        const changes = model !== now.model || reasoning !== now.reasoning
        if (changes && (waits || agent.queue.length))
          return HttpResponse.json({ message: 'The agent is working.' }, { status: 409 })
        Object.assign(agent, { model, reasoning })
        if (waits) agent.queue.push({ id, text: body.text ?? '' })
        else begin(agent, id, body.text)
        return HttpResponse.json({ id, status: waits ? 'queued' : 'running' }, { status: 201 })
      }),
    ),
    http.post(
      `${base}/:agentId/turns/:turnId/steer`,
      forAgent(({ agent, body, param }) => {
        const turn = agent.turns.find((t) => t.id === param('turnId'))
        if (!turn) return missing()
        const id = `msg_mock${nextId++}`
        join(agent, id, body.text)
        return HttpResponse.json({ id, turn_id: turn.id, status: 'accepted' })
      }),
    ),
    http.post(
      `${base}/:agentId/turns/:turnId/promote`,
      forAgent(({ agent, param }) => {
        const message = agent.queue.find((m) => m.id === param('turnId'))
        if (!message) return missing()
        agent.queue = agent.queue.filter((m) => m !== message)
        join(agent, message.id, message.text)
        return HttpResponse.json({ id: message.id, status: 'accepted' })
      }),
    ),
    http.post(
      `${base}/:agentId/turns/:turnId/remove`,
      forAgent(({ agent, param }) => {
        const message = agent.queue.find((m) => m.id === param('turnId'))
        if (!message) return HttpResponse.json({ message: 'This message is no longer waiting.' }, { status: 409 })
        agent.queue = agent.queue.filter((m) => m !== message)
        return HttpResponse.json({ id: message.id, status: 'removed' })
      }),
    ),
    http.put('*/v1/:organizationId/boxes/:boxId/files', () => new HttpResponse(null, { status: 204 })),
    http.post(
      `${base}/:agentId/turns/:turnId/interrupt`,
      forAgent(({ agent, param }) => {
        const id = param('turnId')
        const waits = agent.queue.some((m) => m.id === id)
        const turn = agent.turns.find((t) => t.id === id)
        if (!waits && !turn) return missing()
        agent.queue = agent.queue.filter((m) => m.id !== id)
        if (turn?.status !== 'running') return new HttpResponse(null, { status: 204 })
        for (const other of agent.turns) if (other.status === 'running') other.status = 'cancelled'
        agent.requests = []
        return new HttpResponse(null, { status: 204 })
      }),
    ),
    http.post(
      `${base}/:agentId/requests/:requestId/respond`,
      forAgent(({ agent, param }) => {
        if (!agent.requests.some((r) => r.id === param('requestId'))) return missing()
        agent.requests = agent.requests.filter((r) => r.id !== param('requestId'))
        return HttpResponse.json({})
      }),
    ),
  ]
}

export const agentHandlers = createAgentHandlers()
