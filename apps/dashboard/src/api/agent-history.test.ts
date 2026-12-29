// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { expect, it } from 'vitest'
import {
  joinEarlier,
  joinNewest,
  latestTurn,
  readEarlier,
  readLatestTurn,
  readNewest,
  type History,
  type ReadPage,
} from './agent-history'
import type { AgentItem, AgentTurn } from './agents'

const item = (turn: string, id: string, type: AgentItem['type'], status: AgentItem['status'] = 'completed') =>
  ({ id, turn_id: turn, type, status, text: id }) as AgentItem
/** A turn as the agent holds it, oldest item first. */
type Saved = { id: string; status: string; items: AgentItem[] }
const turn = (id: string, size: number, status = 'completed'): Saved => ({
  id,
  status,
  items: Array.from({ length: size }, (_, i) => item(id, `${id}-${i}`, i ? 'agent_message' : 'user_message')),
})

/** Serves a conversation the way the API does. Tokens name the last item given, so new items do not move a page. */
function serve(conversation: Saved[], mostPerPage = Infinity) {
  const reads: number[] = []
  const read: ReadPage = async ({ pageSize, pageToken }) => {
    const all = conversation.flatMap(({ items }) => items).reverse()
    const start = pageToken ? all.findIndex(({ id }) => id === pageToken) + 1 : 0
    const items = all.slice(start, start + Math.min(pageSize, mostPerPage))
    reads.push(items.length)
    const isListed = ({ id }: Saved) => {
      const newest = all.findIndex(({ turn_id }) => turn_id === id)
      return newest >= start && newest < start + items.length
    }
    const turns = conversation
      .filter(isListed)
      .map(({ id, status }): AgentTurn => ({ id, status, text: null, error: null }))
    const end = start + items.length
    return {
      items: structuredClone(items),
      turns: turns.reverse(),
      next_page_token: end < all.length ? all[end - 1].id : null,
    }
  }
  return { read, reads }
}
const everything = async (read: ReadPage) => {
  let all: History = await readNewest(read)
  while (all.next) all = joinEarlier(all, all.next, await readEarlier(read, all.next))
  return all
}
const refresh = async (read: ReadPage, held?: History) => joinNewest(held, await readNewest(read, held))

it.each([1, 3, 50, 100])('shows what one full read shows, at %i items a page', async (size) => {
  const conversation = [turn('a', 5), turn('b', 130), turn('c', 2, 'running')]
  const { read } = serve(conversation, size)
  let held = await refresh(read)
  const running = conversation[2]
  for (const grow of [1, 40, 150]) {
    running.items.push(...Array.from({ length: grow }, (_, i) => item('c', `c-${grow}-${i}`, 'agent_message')))
    held = await refresh(read, held)
    if (held.next) held = joinEarlier(held, held.next, await readEarlier(read, held.next))
  }
  running.status = 'completed'
  conversation.push(turn('d', 3))
  held = await refresh(read, held)
  while (held.next) held = joinEarlier(held, held.next, await readEarlier(read, held.next))
  expect(held).toEqual(await everything(read))
  expect(held.items).toHaveLength(new Set(held.items.map(({ id }) => id)).size)
})

it('keeps the first message of a long turn', async () => {
  const running = turn('b', 300, 'running')
  const { read } = serve([turn('a', 5), running])
  let held = await refresh(read)
  expect(held.items.at(-1)?.id).toBe('b-0')
  running.items.push(item('b', 'b-new', 'agent_message'))
  held = await refresh(read, held)
  expect(held.items.map(({ id }) => id)).toEqual(expect.arrayContaining(['b-new', 'b-0']))
})

it('reads one small page while an ended conversation does not change', async () => {
  const { read, reads } = serve([turn('a', 500)])
  const held = await refresh(read)
  reads.length = 0
  expect(await refresh(read, held)).toEqual(held)
  expect(reads).toEqual([20])
})

it('reads an unfinished item again, however old it is', async () => {
  const conversation = [turn('a', 3), turn('b', 200)]
  const step = conversation[0].items[1]
  step.status = 'in_progress'
  const { read } = serve(conversation)
  const held = await everything(read)
  step.status = 'completed'
  expect(await refresh(read, held)).toEqual(await everything(read))
})

it('learns how a turn ended that ran on after a later one', async () => {
  const conversation = [turn('a', 3, 'running'), turn('b', 150)]
  const { read } = serve(conversation)
  const held = await everything(read)
  conversation[0].status = 'cancelled'
  const next = await refresh(read, held)
  expect(next.turns.find(({ id }) => id === 'a')?.status).toBe('cancelled')
})

it('keeps a known outcome when a page only says unknown', async () => {
  const conversation = [turn('a', 2, 'failed'), turn('b', 2)]
  const { read } = serve(conversation)
  const held = await everything(read)
  conversation[0].status = 'unknown'
  const fresh = await everything(read)
  expect(joinNewest(held, fresh).turns.map(({ status }) => status)).toEqual(['completed', 'failed'])
  // A running turn is not known to have ended, so here the newer word counts.
  const running = { ...held, turns: held.turns.map((t) => ({ ...t, status: 'running' })) }
  expect(joinNewest(running, fresh).turns.map(({ status }) => status)).toEqual(['completed', 'unknown'])
})

it('takes the waiting messages from the newest page only', async () => {
  const { read } = serve([turn('a', 2, 'running')])
  const held = await refresh(read)
  const queued = { id: 'q', status: 'queued', text: 'Next', error: null }
  const waiting = { ...held, turns: [queued, ...held.turns] }
  expect(joinNewest(waiting, held).turns).toEqual(held.turns)
  expect(joinNewest(held, waiting).turns).toEqual(waiting.turns)
  expect(latestTurn(waiting)?.id).toBe('a')
})

it('keeps both when earlier messages arrive while a newer read is on its way', async () => {
  const conversation = [turn('a', 4), turn('b', 4, 'running')]
  const { read } = serve(conversation, 4)
  const held = await refresh(read)
  const token = held.next ?? ''
  conversation[1].items.push(item('b', 'b-new', 'agent_message'))
  const newer = await readNewest(read, held)
  const earlier = await readEarlier(read, token)
  const expected = await everything(read)
  expect(joinNewest(joinEarlier(held, token, earlier), newer)).toEqual(expected)
  expect(joinEarlier(joinNewest(held, newer), token, earlier)).toEqual(expected)
})

it('starts afresh when the held items are gone, and drops earlier ones that no longer fit', async () => {
  const old = await refresh(serve([turn('a', 3), turn('b', 3)], 3).read)
  const { read } = serve([turn('c', 3)])
  const next = await refresh(read, old)
  expect(next).toEqual(await everything(read))
  expect(joinEarlier(next, old.next ?? '', old)).toBe(next)
})

it('reads one page when that shows what the agent was asked', async () => {
  const { read, reads } = serve([turn('a', 80), turn('b', 80)])
  await refresh(read)
  expect(reads).toEqual([100])
})

it('stops at its bound and goes on from there', async () => {
  const { read, reads } = serve([turn('a', 1500)])
  const held = await refresh(read)
  expect(held.items).toHaveLength(1000)
  expect(reads).toHaveLength(10)
  expect((await everything(read)).items).toHaveLength(1500)
})

it('finds the newest turn behind empty pages', async () => {
  const failed = {
    items: [item('a', '1', 'user_message')],
    turns: [{ id: 'a', status: 'failed', text: null, error: 'No' }],
  }
  const read: ReadPage = async ({ pageToken }) =>
    pageToken ? { ...failed, next_page_token: null } : { items: [], turns: [], next_page_token: 'more' }
  expect(await readLatestTurn(read)).toMatchObject({ id: 'a', status: 'failed' })
  expect(await readLatestTurn(async () => ({ items: [], turns: [], next_page_token: null }))).toBeUndefined()
})
