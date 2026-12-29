// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import type { AgentItem, AgentItemPage, AgentTurn } from './agents'

/** A conversation as far as it was read, newest first. `next` reads what came before. */
export type History = { items: AgentItem[]; turns: AgentTurn[]; next: string | null }
export type ReadPage = (page: { pageSize: number; pageToken?: string }) => Promise<AgentItemPage>

const PAGE = 100
/** Newer items that a repeated read expects, so it seldom needs a second page. */
const ROOM = 20
const MAX_ITEMS = 1000
const MAX_PAGES = 20

const keyOf = (item: AgentItem) => `${item.turn_id}/${item.id}`
export const isEnded = (turn?: AgentTurn) => !!turn && ['completed', 'cancelled', 'failed'].includes(turn.status)

/** The newest turn that has begun. */
export function latestTurn({ items, turns }: Pick<History, 'items' | 'turns'>): AgentTurn | undefined {
  const id = items.find((item) => item.turn_id)?.turn_id
  return turns.find((turn) => turn.id === id)
}

/** An older page can list a turn without its end, so `unknown` never replaces a known outcome. */
function joinTurns(newer: AgentTurn[], older: AgentTurn[]): AgentTurn[] {
  const before = new Map(older.map((turn) => [turn.id, turn]))
  const joined = newer.map((turn) => {
    const known = before.get(turn.id)
    before.delete(turn.id)
    return known && turn.status === 'unknown' && isEnded(known) ? known : turn
  })
  return [...joined, ...before.values()]
}

/** Reads pages from `token` back until `isDone`, or until the bound. */
async function readBack(
  read: ReadPage,
  isDone: (items: AgentItem[]) => boolean,
  token: string | null = null,
  pageSize = PAGE,
): Promise<History> {
  let found: History = { items: [], turns: [], next: token }
  for (let pages = 0; pages < MAX_PAGES && found.items.length < MAX_ITEMS; pages++) {
    const page = await read({ pageSize, pageToken: found.next ?? undefined })
    found = {
      items: [...found.items, ...page.items],
      turns: joinTurns(found.turns, page.turns),
      next: page.next_page_token,
    }
    if (!found.next || isDone(page.items)) break
  }
  return found
}
/** One turn can fill a page, so read on until the reader can see what the agent was asked. */
const hasMessage = (items: AgentItem[]) => items.some((item) => item.type === 'user_message')

/**
 * Where a repeated read can stop: the newest item that, like every item before it, can no longer
 * change. A message can join a turn that goes on after later ones, so any running turn counts.
 */
function settledItem(held: History): { item?: AgentItem; index: number } {
  const latest = latestTurn(held)?.id
  const open = new Set(
    held.turns
      .filter(({ id, status }) => status === 'running' || (status === 'unknown' && id === latest))
      .map((t) => t.id),
  )
  const canChange = ({ status, turn_id }: AgentItem) =>
    status === 'pending' || status === 'in_progress' || (!!turn_id && open.has(turn_id))
  const settled = [...held.items].reverse().findIndex(canChange)
  const index = settled < 0 ? 0 : Math.max(Math.min(held.items.length - settled, held.items.length - 1), 0)
  return { item: held.items[index], index }
}

/** Reads the newest items: all that can have changed since `held`, or the newest turn without it. */
export function readNewest(read: ReadPage, held?: History): Promise<History> {
  const { item, index } = held ? settledItem(held) : { item: undefined, index: 0 }
  if (!item) return readBack(read, hasMessage)
  const stop = keyOf(item)
  return readBack(read, (items) => items.some((read) => keyOf(read) === stop), null, Math.min(index + ROOM, PAGE))
}

/** Puts the newest items on top of the held ones they reach. Without an item in common they replace them. */
export function joinNewest(held: History | undefined, fresh: History): History {
  const last = fresh.items.at(-1)
  const at = held && last ? held.items.findIndex((item) => keyOf(item) === keyOf(last)) : -1
  if (!held || at < 0) return fresh
  const waiting = (turn: AgentTurn) => turn.status === 'queued'
  return {
    items: [...fresh.items, ...held.items.slice(at + 1)],
    turns: joinTurns(
      fresh.turns,
      held.turns.filter((turn) => !waiting(turn)),
    ),
    next: held.next,
  }
}

export const readEarlier = (read: ReadPage, token: string) => readBack(read, hasMessage, token)

/** Puts earlier items under the held ones. Those may have grown or been replaced since that read began. */
export function joinEarlier(held: History, token: string, earlier: History): History {
  const last = held.items.at(-1)
  const at = last ? earlier.items.findIndex((item) => keyOf(item) === keyOf(last)) : -1
  if (held.next !== token && at < 0) return held
  return {
    items: [...held.items, ...earlier.items.slice(at + 1)],
    turns: joinTurns(held.turns, earlier.turns),
    next: earlier.next,
  }
}

/** How the newest turn stands. A page can be empty and still have a next one. */
export async function readLatestTurn(read: ReadPage): Promise<AgentTurn | undefined> {
  return latestTurn(await readBack(read, (items) => items.some((item) => item.turn_id), null, 1))
}
