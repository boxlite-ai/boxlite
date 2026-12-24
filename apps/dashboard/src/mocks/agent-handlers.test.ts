// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import axios from 'axios'
import { setupServer } from 'msw/node'
import { afterAll, beforeAll, expect, it } from 'vitest'
import { agentPath, groupFor, type Entry, type Snapshot, type Turn } from '@/api/agent-console'
import { agentHandlers } from './agent-handlers'
import { MOCK_BOXES, MOCK_ORGANIZATION_ID as org } from './fixtures'

const server = setupServer(...agentHandlers)
const http = axios.create({ baseURL: 'https://agents.test', adapter: 'fetch' })
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterAll(() => server.close())

const list = async () => (await http.get<{ items: Entry[] }>(`/v1/${org}/agents`)).data.items
async function find(provider: string) {
  const entry = (await list()).find((e) => e.provider === provider)
  if (!entry) throw Error('Missing sample: ' + provider)
  return agentPath(org, entry)
}
const status = async (path: string) => (await http.get<Turn>(path + '/status')).data
const turns = async (path: string) => (await http.get<Snapshot>(path + '/turns')).data

it('lists one agent per provider in Boxes the console also lists', async () => {
  const entries = await list()
  expect(entries.map((e) => e.provider).sort()).toEqual(['codex', 'opencode'])
  for (const entry of entries) expect(MOCK_BOXES.find((b) => b.id === entry.box_id)?.name).toBe(entry.box_name)
})

it('keeps a request pending until it is answered', async () => {
  const path = await find('opencode')
  const waiting = await status(path)
  expect(groupFor(waiting)).toBe('Needs you')
  const respond = (id?: string) =>
    http.post(`${path}/requests/${id}/respond`, { response: { type: 'permission', approved: true } })
  await expect(respond('unknown')).rejects.toMatchObject({ response: { status: 404 } })
  expect(groupFor(await status(path))).toBe('Needs you')
  await respond(waiting.requests?.[0].id)
  expect(groupFor(await status(path))).toBe('Working')
})

it('queues a follow-up during an OpenCode turn, promotes it and stops that turn', async () => {
  const path = await find('opencode')
  const [active] = (await turns(path)).items
  const queued = (await http.post<Turn>(path + '/turns', { text: 'Then add docs' })).data
  expect(await turns(path)).toMatchObject({ items: [{ id: active.id }], queue: [{ id: queued.id }] })
  await http.post(`${path}/turns/${queued.id}/promote`)
  const promoted = await turns(path)
  expect(promoted.queue).toEqual([])
  expect(promoted.items).toHaveLength(1)
  expect(JSON.stringify(promoted.items[0].items.at(-1))).toContain('Then add docs')
  await http.post(`${path}/turns/${active.id}/interrupt`)
  expect((await turns(path)).items.map((t) => t.status)).toEqual(['cancelled'])
})

it('records a sent message, then stops the turn on interrupt', async () => {
  const path = await find('codex')
  const before = (await turns(path)).items.length
  const sent = (await http.post<Turn>(path + '/turns', { text: 'Check the tests' })).data
  const [newest] = (await turns(path)).items
  expect((await turns(path)).items).toHaveLength(before + 1)
  expect(newest.id).toBe(sent.id)
  expect(JSON.stringify(newest.items)).toContain('Check the tests')
  expect(groupFor(await status(path))).toBe('Working')
  await http.post(`${path}/turns/${sent.id}/interrupt`)
  expect((await status(path)).status).toBe('cancelled')
})

it('refuses to create an agent in a stopped Box', async () => {
  const create = (box: string) => http.post(`/v1/${org}/boxes/${box}/agents`, { agent: 'codex' })
  await expect(create('mock-box-stopped')).rejects.toMatchObject({ response: { status: 409 } })
  const { data } = await create('mock-box-running')
  expect((await list())[0]).toMatchObject({ agent_id: data.id, provider: 'codex', box_id: 'mock-box-running' })
})
