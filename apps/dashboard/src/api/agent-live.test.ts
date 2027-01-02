// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { expect, it } from 'vitest'
import { followText, NOTHING_LIVE, type AgentEvent } from './agent-live'

const codex = (itemId: string, delta: string): AgentEvent => ({
  kind: 'item/agentMessage/delta',
  data: { itemId, delta },
})
const openCode = (step: string, data: object): AgentEvent => ({
  kind: 'session.text.' + step,
  data: {
    type: 'session.text.' + step,
    data: { sessionID: 'ses_1', assistantMessageID: 'msg_1', ordinal: 0, ...data },
  },
})
const texts = (agent: string, ...events: AgentEvent[]) =>
  events.reduce((live, event) => followText(live, event, agent), NOTHING_LIVE).texts.map(({ text }) => text)

it('builds each message from its pieces, for both agents', () => {
  const start = { kind: 'turn/started', data: { status: 'inProgress' } }
  expect(texts('codex_1', start, codex('a', 'Hel'), codex('a', 'lo'), codex('b', 'Done'))).toEqual(['Hello', 'Done'])
  expect(
    texts('ses_1', openCode('started', {}), openCode('delta', { delta: 'Hel' }), openCode('delta', { delta: 'lo' })),
  ).toEqual(['Hello'])
})

it('marks a message whose beginning was missed', () => {
  expect(texts('codex_1', codex('a', 'lo'), codex('b', 'Done'))).toEqual(['… lo', 'Done'])
})

it('starts over with the next turn', () => {
  expect(texts('codex_1', codex('a', 'Old'), { kind: 'turn/started' }, codex('b', 'New'))).toEqual(['New'])
})

it('keeps the reply when a subagent starts', () => {
  const start = (sessionID: string) => ({ kind: 'session.execution.started', data: { data: { sessionID } } })
  const reply = openCode('delta', { delta: 'Hello' })
  expect(texts('ses_1', start('ses_1'), reply, start('ses_child'))).toEqual(['Hello'])
  expect(texts('ses_1', reply, start('ses_1'))).toEqual([])
})

it('leaves out the text of a subagent', () => {
  expect(texts('ses_1', openCode('delta', { sessionID: 'ses_child', delta: 'Hidden' }))).toEqual([])
})

it('streams Claude subscription text only for the current agent and resets at a new turn', () => {
  const agent_id = 'claude_1'
  const start = { kind: 'claude.turn.started', agent_id }
  const part = (delta: string) => ({ kind: 'claude.text.delta', agent_id, data: { itemId: 'a', delta } })
  expect(
    texts(
      agent_id,
      part('Old'),
      start,
      part('Hel'),
      { ...start, agent_id: 'other' },
      { ...part('Hidden'), agent_id: 'other' },
      { kind: 'claude.item', agent_id },
      part('lo'),
    ),
  ).toEqual(['Hello'])
})
