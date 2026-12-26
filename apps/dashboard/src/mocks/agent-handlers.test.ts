// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import axios from 'axios'
import { setupServer } from 'msw/node'
import { afterAll, beforeAll, expect, it } from 'vitest'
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
    status: () => api.status(entry),
    shown: async () => agentStatus(entry.box_state, await api.status(entry)),
    turns: () => api.history(...ids),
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
  await respond((await agent.status()).requests?.[0].id ?? '')
  expect((await agent.shown()).status).toBe('working')
})

it('queues a follow-up during a turn, promotes it and stops that turn', async () => {
  const agent = await find('opencode')
  const [active] = (await agent.turns()).items
  const queued = await api.send(...agent.ids, 'Then add docs')
  expect(await agent.turns()).toMatchObject({ items: [{ id: active.id }], queue: [{ id: queued.id }] })
  await api.promote(...agent.ids, queued.id)
  const promoted = await agent.turns()
  expect(promoted.queue).toEqual([])
  expect(promoted.items).toHaveLength(1)
  expect(JSON.stringify(promoted.items[0].items.at(-1))).toContain('Then add docs')
  await api.interrupt(...agent.ids, active.id)
  expect((await agent.turns()).items.map((t) => t.status)).toEqual(['cancelled'])
})

it('records a sent message as the newest turn', async () => {
  const agent = await find('codex')
  const before = (await agent.turns()).items.length
  const sent = await api.send(...agent.ids, 'Check the tests')
  const { items } = await agent.turns()
  expect(items).toHaveLength(before + 1)
  expect(items[0].id).toBe(sent.id)
  expect(JSON.stringify(items[0].items)).toContain('Check the tests')
  expect((await agent.shown()).status).toBe('working')
})

it('starts an agent phase by phase, then lists it', async () => {
  const input = { task: 'Add docs', agent: 'opencode', account: 'chatgpt', model: 'openai/gpt-6.2' }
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
  await expect(api.starting('unknown')).rejects.toMatchObject({ response: { status: 404 } })
})

it('connects, tests and removes an account', async () => {
  const status = async () => (await api.accounts()).find((account) => account.provider === 'claude')?.status
  await expect(api.test('claude')).rejects.toMatchObject({ response: { status: 409 } })
  await api.connect('claude')
  expect(await status()).toBe('connected')
  await api.test('claude')
  await api.disconnect('claude')
  expect(await status()).toBe('none')
})
