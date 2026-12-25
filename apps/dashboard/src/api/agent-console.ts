// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
export type Entry = {
  box_id: string
  box_name: string
  box_state: string
  agent_id: string
  provider: string
  title: string | null
  turn_id: string | null
  updated_at: string
}
export type Turn = {
  id: string
  status: string
  result?: { text?: string; error?: unknown } | null
  requests?: { id: string; kind: { type: string; text?: string; tool?: string; arguments?: unknown } }[]
}
export type NativeMessage = {
  id: string
  type: string
  content?: unknown
  text?: string
  input?: unknown
  error?: unknown
}
export type HistoryTurn = { id: string; status?: string; items: NativeMessage[] }
export type Snapshot = { items: HistoryTurn[]; queue: NativeMessage[]; next_page_token?: string }
export function inGroup(group: string, turn?: Turn) {
  return group === 'Recent' || groupFor(turn) === group
}

export const agentPath = (org: string, e: Entry) =>
  '/v1/' +
  encodeURIComponent(org) +
  '/boxes/' +
  encodeURIComponent(e.box_id) +
  '/agents/' +
  encodeURIComponent(e.agent_id)
export function groupFor(turn?: Turn) {
  if (turn?.requests?.length || turn?.status === 'waiting_input') return 'Needs you'
  return turn && ['running', 'queued', 'interrupting'].includes(turn.status) ? 'Working' : 'Recent'
}
export function describePart(part: unknown): string {
  if (typeof part === 'string') return part
  if (Array.isArray(part)) return part.map(describePart).join('\n')
  if (!part || typeof part !== 'object') return ''
  if ('text' in part && typeof part.text === 'string') return part.text
  return JSON.stringify(part, null, 2).slice(0, 12000)
}

// Runner emits one JSON data line per frame. Chunks may split a UTF-8 character or a frame.
export async function readAgentEvents(
  stream: ReadableStream<Uint8Array>,
  receive: (kind: string, data: unknown) => void,
) {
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
        if (typeof event?.kind === 'string') receive(event.kind, event.data)
      }
    }
  } finally {
    await reader.cancel()
  }
}
