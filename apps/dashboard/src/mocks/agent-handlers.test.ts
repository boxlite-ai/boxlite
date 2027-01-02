// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import axios from 'axios'
import { setupServer } from 'msw/node'
import { afterAll, beforeAll, expect, it } from 'vitest'
import { readNewest } from '@/api/agent-history'
import { agentsApi, agentStatus } from '@/api/agents'
import { agentHandlers } from './agent-handlers'
import { MOCK_BOXES, MOCK_ORGANIZATION_ID as org } from './fixtures'

const server = setupServer(...agentHandlers)
const http = axios.create({ baseURL: 'https://agents.test', adapter: 'fetch' })
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterAll(() => server.close())

const api = agentsApi(http, org)
async function find(provider: string) {
  const entry = (await api.list()).find((e) => e.provider === provider)
  if (!entry) throw Error('Missing sample: ' + provider)
  const ids = [entry.box_id, entry.agent_id] as const
  return {
    ids,
    state: () => api.state(...ids),
    shown: async () => agentStatus(entry.box_state, await api.now(entry)),
    history: () => readNewest(api.items(...ids)),
  }
}

it('lists one agent per provider in Boxes the console also lists', async () => {
  const entries = await api.list()
  expect(entries.map((e) => e.provider).sort()).toEqual(['codex', 'opencode'])
  for (const entry of entries) expect(MOCK_BOXES.find((b) => b.id === entry.box_id)?.name).toBe(entry.box_name)
})

it('keeps a request pending until it is answered', async () => {
  const agent = await find('opencode')
  const respond = (id: string) => api.respond(...agent.ids, id, { type: 'permission', approved: true })
  expect(await agent.shown()).toEqual({ status: 'needs_input', need: 'Approval needed' })
  await expect(respond('unknown')).rejects.toMatchObject({ response: { status: 404 } })
  expect((await agent.shown()).status).toBe('needs_input')
  await respond((await agent.state()).requests[0].id)
  expect((await agent.shown()).status).toBe('working')
})

it('queues a follow-up during a turn, promotes it and stops that turn', async () => {
  const agent = await find('opencode')
  const active = (await agent.state()).active_turn_id ?? ''
  const queued = await api.send(...agent.ids, 'Then add docs')
  expect((await agent.history()).turns).toMatchObject([
    { id: queued.id, status: 'queued', text: 'Then add docs' },
    { id: active, status: 'running' },
  ])
  await api.promote(...agent.ids, queued.id)
  expect(await agent.state()).toMatchObject({ active_turn_id: active, queued_turn_ids: [] })
  expect((await agent.history()).items[0]).toMatchObject({ turn_id: queued.id, text: 'Then add docs' })
  await api.interrupt(...agent.ids, active)
  expect(await agent.state()).toMatchObject({ status: 'ready', active_turn_id: null, requests: [] })
  expect((await agent.shown()).status).toBe('idle')
})

it('takes back a queued message, and keeps the others waiting after a stop', async () => {
  const agent = await find('opencode')
  const active = await api.send(...agent.ids, 'Go')
  const [first, second] = [await api.send(...agent.ids, 'One'), await api.send(...agent.ids, 'Two')]
  await api.remove(...agent.ids, first.id)
  await expect(api.remove(...agent.ids, active.id)).rejects.toMatchObject({ response: { status: 409 } })
  expect((await agent.state()).queued_turn_ids).toEqual([second.id])
  await api.interrupt(...agent.ids, active.id)
  expect(await agent.state()).toMatchObject({ queued_turn_ids: [second.id], resting: true })
  expect((await agent.shown()).status).toBe('idle')
})

it('records a sent message as the newest turn', async () => {
  const agent = await find('codex')
  const sent = await api.send(...agent.ids, 'Check the tests')
  const { items, turns } = await agent.history()
  expect(turns[0]).toMatchObject({ id: sent.id, status: 'running' })
  expect(items[0]).toMatchObject({ turn_id: sent.id, text: 'Check the tests' })
  expect((await agent.shown()).status).toBe('working')
})

it('switches the model of an idle agent, and refuses that while it works', async () => {
  const [entry] = (await api.list()).filter((e) => e.provider === 'codex')
  const ids = [entry.box_id, entry.agent_id] as const
  const { models } = await api.models(...ids)
  const other = models[1].id
  const state = await api.state(...ids)
  if (state.active_turn_id) await api.interrupt(...ids, state.active_turn_id)
  const { id } = await api.send(...ids, 'Use another model', { model: other })
  expect((await api.models(...ids)).current).toMatchObject({ model: other })
  await expect(api.send(...ids, 'And back', { model: models[0].id })).rejects.toMatchObject({
    response: { status: 409 },
  })
  // A message that names the model in use waits like any other, also after a stop.
  await api.send(...ids, 'Same model', { model: other })
  await api.interrupt(...ids, id)
  await expect(api.send(...ids, 'And back', { model: models[0].id })).rejects.toMatchObject({
    response: { status: 409 },
  })
})

it('offers models once an account is connected', async () => {
  const models = async () => (await api.accounts()).items.find(({ provider }) => provider === 'grok')?.models
  expect(await models()).toEqual({})
  await api.connectKey('grok', 'sample')
  expect((await models())?.opencode).toHaveLength(1)
})

it('refuses to open a private terminal for Codex', async () => {
  await expect(api.open({ agent: 'codex' }, 'key-2')).rejects.toMatchObject({ response: { status: 400 } })
})

it('opens an agent that has its own screen', async () => {
  const { id } = await api.open({ agent: 'claude' }, 'key-1')
  let start = await api.starting(id)
  for (let read = 0; read < 5 && start.phase !== 'done'; read++) start = await api.starting(id)
  expect(start).toMatchObject({ phase: 'done', agent: 'claude', agent_id: 'terminal' })
  expect((await api.list()).find(({ agent_id }) => agent_id === 'terminal')).toMatchObject({
    provider: 'claude',
    box_id: start.box_id,
    turn_id: null,
  })
})

it('pages through a conversation', async () => {
  const agent = await find('codex')
  const read = api.items(...agent.ids)
  const whole = await read({ pageSize: 100 })
  const first = await read({ pageSize: 2 })
  const rest = await read({ pageSize: 100, pageToken: first.next_page_token ?? '' })
  expect([...first.items, ...rest.items]).toEqual(whole.items)
  expect([first.next_page_token, rest.next_page_token]).toEqual(['2', null])
})

it('starts an agent phase by phase, then lists it', async () => {
  const input = { task: 'Add docs', agent: 'opencode', account: 'chatgpt', model: 'openai/gpt-6.2-mini' }
  const { id } = await api.start({ ...input, repository: 'octocat/Hello-World' }, crypto.randomUUID())
  const phases: string[] = []
  let start = await api.starting(id)
  for (; start.phase !== 'done' && phases.length < 10; start = await api.starting(id)) phases.push(start.phase)
  expect(phases).toEqual(['box', 'install', 'repository', 'agent'])
  expect((await api.list())[0]).toMatchObject({
    agent_id: start.agent_id,
    box_id: start.box_id,
    title: 'Add docs',
    repository: 'octocat/Hello-World',
  })
  const { current } = await api.models(start.box_id ?? '', start.agent_id ?? '')
  expect(current).toMatchObject({ model: 'openai/gpt-6.2-mini' })
  await expect(api.starting('unknown')).rejects.toMatchObject({ response: { status: 404 } })
})

it('connects, tests and removes an account', async () => {
  const status = async () => (await api.accounts()).items.find((account) => account.provider === 'claude')?.status
  await expect(api.test('claude')).rejects.toMatchObject({ response: { status: 409 } })
  await api.connect('claude')
  expect(await status()).toBe('connected')
  await api.test('claude')
  await api.disconnect('claude')
  expect(await status()).toBe('none')
})

it('lists matching named keys without exposing credentials or mismatched endpoints and formats', async () => {
  const account = { provider: 'openai-compatible', scope: 'personal' as const, key: 'mock-secret' }
  const fields = { address: 'https://example.test/v1' }
  await api.addKey({ ...account, label: 'Primary', fields })
  await api.addKey({ ...account, label: 'Peer', fields })
  await api.addKey({ ...account, label: 'Other server', fields: { address: 'https://other.test/v1' } })
  await api.addKey({ ...account, label: 'Other format', fields: { ...fields, format: 'responses' } })
  const { items } = await api.accounts()
  const peer = items.find((item) => item.label === 'Peer')
  expect(peer?.id).toBeTruthy()
  expect(items.find((item) => item.label === 'Primary')?.fallback_ids_by_model).toEqual({
    'opencode/openai-compatible/example-model': [peer?.id],
  })
  expect(JSON.stringify(items)).not.toContain('mock-secret')
})
