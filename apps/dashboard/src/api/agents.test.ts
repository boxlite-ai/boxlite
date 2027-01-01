// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import axios from 'axios'
import { expect, it, vi } from 'vitest'
import { agentsApi, agentStatus, listening, readAgentEvents, type AgentState, type AgentTurn } from './agents'

const at = (status: string, fields: Partial<AgentState> = {}): AgentState => ({
  status,
  active_turn_id: null,
  queued_turn_ids: [],
  requests: [],
  ...fields,
})
const latest = (status: string): AgentTurn => ({ id: 't', status, text: null, error: null })
const permission = [{ id: 'per_1', kind: { type: 'permission' } }]

it.each([
  ['a request', { state: at('busy', { requests: permission }) }, 'needs_input'],
  ['a running turn', { state: at('busy') }, 'working'],
  ['a message that waits', { state: at('ready', { queued_turn_ids: ['q'] }), latest: latest('completed') }, 'working'],
  ['a turn that began just now', { state: at('ready'), latest: latest('running') }, 'working'],
  ['a failed OpenCode turn', { state: at('ready'), latest: latest('failed') }, 'failed'],
  ['a failed Codex turn', { state: at('unknown'), latest: latest('failed') }, 'failed'],
  ['a stopped turn', { state: at('ready'), latest: latest('cancelled') }, 'idle'],
  ['a turn nobody knows the end of', { state: at('unknown'), latest: latest('unknown') }, 'idle'],
  ['no turn', { state: at('ready') }, 'idle'],
])('shows the status for %s', (_, now, status) => {
  expect(agentStatus('started', now).status).toBe(status)
  expect(agentStatus('stopped', now).status).toBe('idle')
})

it('marks a missing status read unavailable only for a running Box', () => {
  expect(agentStatus('started').status).toBe('unavailable')
  expect(agentStatus('stopped').status).toBe('idle')
})

it('says what an agent needs', () => {
  const need = (type: string) =>
    agentStatus('started', { state: at('busy', { requests: [{ id: 'r', kind: { type } }] }) }).need
  expect(need('permission')).toBe('Approval needed')
  expect(need('question')).toBe('Asked a question')
})

it('reads the newest turn only for an agent at rest', async () => {
  const asked: string[] = []
  const answers: Record<string, object> = {
    '/v1/org/boxes/b/agents/rest/state': at('unknown'),
    '/v1/org/boxes/b/agents/busy/state': at('busy'),
    '/v1/org/boxes/b/agents/rest/items': {
      items: [{ id: 'i', turn_id: 't' }],
      turns: [latest('failed')],
      next_page_token: null,
    },
  }
  const http = axios.create({
    adapter: async (config) => {
      asked.push(config.url ?? '')
      return { data: answers[config.url ?? ''], status: 200, statusText: '', headers: {}, config }
    },
  })
  const api = agentsApi(http, 'org')
  expect(await api.now({ box_id: 'b', agent_id: 'rest' })).toEqual({ state: at('unknown'), latest: latest('failed') })
  expect(await api.now({ box_id: 'b', agent_id: 'busy' })).toEqual({ state: at('busy') })
  expect(asked).toEqual(['rest/state', 'rest/items', 'busy/state'].map((path) => '/v1/org/boxes/b/agents/' + path))
})

it('lists listening ports once, without the agent services', () => {
  const row = (port: number, state: string) =>
    `   0: 00000000:${port.toString(16).toUpperCase().padStart(4, '0')} 00000000:0000 ${state} 00000000:00000000`
  const table = ['  sl  local_address rem_address   st', row(8000, '0A'), row(8000, '0A'), row(3000, '0A')]
  expect(listening([...table, row(47096, '0A'), row(47098, '0A'), row(5000, '01')].join('\n'))).toEqual([3000, 8000])
})

it('reads events that arrive split across chunks', async () => {
  const bytes = new TextEncoder().encode('data: {"kind":"turn","text":"é"}\n\n: ping\n\ndata: {"kind":"item"}\n\n')
  const stream = new ReadableStream<Uint8Array>({
    start(out) {
      for (const byte of bytes) out.enqueue(Uint8Array.of(byte))
      out.close()
    },
  })
  const kinds: string[] = []
  await readAgentEvents(stream, ({ kind }) => kinds.push(kind))
  expect(kinds).toEqual(['turn', 'item'])
})

it.each([
  ['is not JSON', 'data: {invalid}\r\n\r\n', SyntaxError],
  ['is too large', 'x'.repeat(2 * 1024 * 1024 + 1), 'Event too large'],
])('closes the stream when an event %s', async (_, frame, error) => {
  const cancel = vi.fn()
  const receive = vi.fn()
  const stream = new ReadableStream<Uint8Array>({
    start: (out) => out.enqueue(new TextEncoder().encode(frame)),
    cancel,
  })
  await expect(readAgentEvents(stream, receive)).rejects.toThrow(error)
  await vi.waitFor(() => expect(cancel).toHaveBeenCalledOnce())
  expect(receive).not.toHaveBeenCalled()
})
