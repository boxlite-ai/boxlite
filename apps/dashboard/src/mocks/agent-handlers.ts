/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { http, HttpResponse, type HttpResponseResolver } from 'msw'
import { BoxState } from '@boxlite-ai/api-client'
import { mockAgents, type MockAgent } from './agent-fixtures'
import { MOCK_BOXES } from './fixtures'

const agents = mockAgents()
const base = '*/v1/:organizationId/boxes/:boxId/agents'
const missing = () => HttpResponse.json({ message: 'Not found' }, { status: 404 })
let nextId = 1

type Body = { agent?: string; text?: string; title?: string }
type Call = { agent: MockAgent; body: Body; param: (name: string) => string }

// Resolve the agent once, so each route below only describes its own effect.
const forAgent =
  (reply: (call: Call) => Response): HttpResponseResolver =>
  async ({ params, request }) => {
    const agent = agents.find((a) => a.id === params.agentId && a.boxId === params.boxId)
    if (!agent) return missing()
    const text = await request.text()
    return reply({ agent, body: text ? JSON.parse(text) : {}, param: (name) => String(params[name]) })
  }
const current = (agent: MockAgent) => {
  const turn = agent.turns.at(-1)
  if (!turn) return { id: '', status: 'idle', requests: [] }
  return { id: turn.id, status: turn.status ?? 'unknown', requests: agent.requests }
}

export const agentHandlers = [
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
        }
      }),
    }),
  ),
  http.post(base, async ({ params, request }) => {
    const box = MOCK_BOXES.find((b) => b.id === params.boxId)
    if (!box) return missing()
    if (box.state !== BoxState.STARTED) return HttpResponse.json({ message: 'Box is not running' }, { status: 409 })
    const provider = ((await request.json()) as Body).agent === 'codex' ? 'codex' : 'opencode'
    const id = `${provider === 'codex' ? 'codex' : 'ses'}_mock${nextId++}`
    agents.unshift({ id, boxId: box.id, provider, title: null, turns: [], queue: [], requests: [] })
    return HttpResponse.json({ id }, { status: 201 })
  }),
  http.patch(
    `${base}/:agentId`,
    forAgent(({ agent, body }) => {
      agent.title = body.title ?? agent.title
      return HttpResponse.json({ title: agent.title })
    }),
  ),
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
