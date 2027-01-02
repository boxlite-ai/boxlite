// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { z } from 'zod'

export type AgentEvent = { kind: string; agent_id?: string; data?: unknown }
/** Text the agent is still writing. Its saved history has a message only once it is complete. */
export type LiveText = { id: string; text: string }
/** `whole` is false until this connection has seen a message begin, so the first text may lack its start. */
export type Live = { whole: boolean; texts: LiveText[] }
export const NOTHING_LIVE: Live = { whole: false, texts: [] }

const itemDelta = z.object({ itemId: z.string(), delta: z.string() })
const openCodeText = z.object({
  data: z.object({
    sessionID: z.string(),
    assistantMessageID: z.string(),
    ordinal: z.number(),
    delta: z.string().default(''),
  }),
})

/** The first event of an OpenCode run. A subagent has its own, on the same stream. */
const openCodeRun = z.object({ data: z.object({ sessionID: z.string() }) })

function readText({ kind, data }: AgentEvent, agentId: string): (LiveText & { begins?: boolean }) | undefined {
  if (kind === 'item/agentMessage/delta' || kind === 'claude.text.delta') {
    const item = itemDelta.safeParse(data).data
    return item && { id: item.itemId, text: item.delta }
  }
  if (kind === 'session.text.started' || kind === 'session.text.delta') {
    const item = openCodeText.safeParse(data).data?.data
    // A subagent's text arrives on the same stream but belongs to its own conversation.
    if (item?.sessionID !== agentId) return
    return {
      id: `${item.assistantMessageID}:${item.ordinal}`,
      text: item.delta,
      begins: kind === 'session.text.started',
    }
  }
}

/** Returns `live` itself when the event carries no text, so the caller can tell the two apart. */
export function followText(live: Live, event: AgentEvent, agentId: string): Live {
  if (event.kind.startsWith('claude.') && event.agent_id !== agentId) return live
  const run = event.kind === 'session.execution.started' && openCodeRun.safeParse(event.data).data?.data
  if (run && run.sessionID !== agentId) return live
  if (['turn/started', 'session.execution.started', 'claude.turn.started'].includes(event.kind))
    return { whole: true, texts: [] }
  const next = readText(event, agentId)
  if (!next) return live
  const last = live.texts.at(-1)
  if (last?.id === next.id)
    return { ...live, texts: [...live.texts.slice(0, -1), { id: last.id, text: last.text + next.text }] }
  const whole = live.whole || !!next.begins || !!last
  return { whole, texts: [...live.texts, { id: next.id, text: (whole ? '' : '… ') + next.text }] }
}
