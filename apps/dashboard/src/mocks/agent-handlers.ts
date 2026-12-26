/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { http, HttpResponse, type HttpResponseResolver } from 'msw'
import type { StartInput } from '@/api/agents'
import { mockAccounts, mockAgents, type MockAgent } from './agent-fixtures'
import { MOCK_BOXES } from './fixtures'

const base = '*/v1/:organizationId/boxes/:boxId/agents'
const missing = () => HttpResponse.json({ message: 'Not found' }, { status: 404 })
const PHASES = ['box', 'install', 'repository', 'agent', 'done'] as const
const START_BOX = 'mock-box-running'

type Body = { text?: string }
type Call = { agent: MockAgent; body: Body; param: (name: string) => string }

/** Each call starts from the untouched samples. */
export function createAgentHandlers() {
  const agents = mockAgents()
  const accounts = mockAccounts()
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
      return reply({ agent, body: text ? JSON.parse(text) : {}, param: (name) => String(params[name]) })
    }
  const forAccount =
    (reply: (account: (typeof accounts)[number]) => Response): HttpResponseResolver =>
    ({ params }) => {
      const account = accounts.find((item) => item.provider === params.provider)
      return account ? reply(account) : missing()
    }
  const current = (agent: MockAgent) => {
    const turn = agent.turns.at(-1)
    if (!turn) return { id: '', status: 'idle', requests: [] }
    return { id: turn.id, status: turn.status ?? 'unknown', requests: agent.requests }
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
    http.get('*/v1/:organizationId/agent-accounts', () => HttpResponse.json({ items: accounts })),
    // The code is a sample, so the account connects as soon as the dialog asks for one.
    http.post(
      '*/v1/:organizationId/agent-accounts/:provider/connect',
      forAccount((account) => {
        account.status = 'connected'
        account.connected_at = new Date().toISOString()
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
      const id = `start_mock${nextId++}`
      starts.set(id, { ...input, agentId: `ses_mock${nextId++}`, reads: 0 })
      return HttpResponse.json({ id }, { status: 201 })
    }),
    // Each read moves the start one phase on, so the progress shows without a timer.
    http.get('*/v1/:organizationId/agent-starts/:startId', ({ params }) => {
      const start = starts.get(String(params.startId))
      if (!start) return missing()
      const phase = PHASES[Math.min(start.reads++, PHASES.length - 1)]
      const { agentId, agent: provider, account, repository, task } = start
      if (phase === 'done' && !agents.some((agent) => agent.id === agentId)) {
        const id = `msg_mock${nextId++}`
        const turns = [{ id, status: 'running', items: [{ id, type: 'user', text: task }] }]
        const title = task.split('\n')[0]
        agents.unshift({
          id: agentId,
          boxId: START_BOX,
          provider,
          title,
          account,
          repository,
          turns,
          queue: [],
          requests: [],
        })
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
      `${base}/:agentId/status`,
      forAgent(({ agent }) => HttpResponse.json(current(agent))),
    ),
    http.get(
      `${base}/:agentId/turns`,
      forAgent(({ agent }) => HttpResponse.json({ items: [...agent.turns].reverse(), queue: agent.queue })),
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
        const message = { id, type: 'user', text: body.text }
        if (agent.turns.at(-1)?.status === 'running') {
          agent.queue.push(message)
          return HttpResponse.json({ id, status: 'queued' }, { status: 201 })
        }
        agent.turns.push({ id, status: 'running', items: [message] })
        return HttpResponse.json(current(agent), { status: 201 })
      }),
    ),
    http.post(
      `${base}/:agentId/turns/:turnId/steer`,
      forAgent(({ agent, body, param }) => {
        const turn = agent.turns.find((t) => t.id === param('turnId'))
        if (!turn) return missing()
        const id = `msg_mock${nextId++}`
        turn.items.push({ id, type: 'user', text: body.text })
        return HttpResponse.json({ id, turn_id: turn.id, status: 'accepted' })
      }),
    ),
    http.post(
      `${base}/:agentId/turns/:turnId/promote`,
      forAgent(({ agent, param }) => {
        const message = agent.queue.find((m) => m.id === param('turnId'))
        if (!message) return missing()
        agent.queue = agent.queue.filter((m) => m !== message)
        agent.turns.at(-1)?.items.push(message)
        return HttpResponse.json(current(agent))
      }),
    ),
    http.post(
      `${base}/:agentId/turns/:turnId/interrupt`,
      forAgent(({ agent, param }) => {
        const turn = agent.turns.find((t) => t.id === param('turnId'))
        if (!turn) return missing()
        turn.status = 'cancelled'
        agent.requests = []
        return new HttpResponse(null, { status: 204 })
      }),
    ),
    http.post(
      `${base}/:agentId/requests/:requestId/respond`,
      forAgent(({ agent, param }) => {
        if (!agent.requests.some((r) => r.id === param('requestId'))) return missing()
        agent.requests = agent.requests.filter((r) => r.id !== param('requestId'))
        return HttpResponse.json(current(agent))
      }),
    ),
  ]
}

export const agentHandlers = createAgentHandlers()
