// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { expect, it } from 'vitest'
import type { AgentRequest, HistoryTurn } from '@/api/agents'
import { hasArrived, saidIds, toMessages, toQueue, withLive } from './messages'

const user = { type: 'user', text: 'Go' }
const tool = (name: string, state: object) => ({ type: 'tool', name, state })
const turn = (status: string, content: object[], ...rest: object[]): HistoryTurn => ({
  id: 'turn_1',
  status,
  items: [user, { type: 'assistant', content }, ...rest],
})
const blocks = (entry: HistoryTurn, status = entry.status ?? '', requests: AgentRequest[] = []) =>
  toMessages([{ items: [entry] }], { id: entry.id, status, requests })
    .filter((message) => message.role === 'assistant')
    .flatMap((message) => (typeof message.content === 'string' ? [] : message.content))
    .map((part) => ('args' in part ? part.args : part))

const interrupted = { type: 'assistant', content: [], error: { type: 'aborted', message: 'Step interrupted' } }

it('shows a stopped turn as stopped, not failed', () => {
  const command = tool('shell', {
    status: 'error',
    input: { command: 'sleep 120' },
    error: { message: 'Tool execution interrupted' },
  })
  const shown = blocks(turn('cancelled', [command], interrupted))
  expect(shown).toMatchObject([{ type: 'run', title: 'sleep 120', state: 'stopped' }, { type: 'stopped' }])
})

it('shows every command a stop interrupted as stopped, and one that failed before it as failed', () => {
  const command = (line: string, message: string) =>
    tool('shell', { status: 'error', input: { command: line }, error: { message } })
  const commands = [
    command('cat a', 'No such file'),
    command('sleep 1', 'Tool execution interrupted'),
    command('sleep 2', 'Tool execution interrupted'),
  ]
  expect(blocks(turn('cancelled', commands, interrupted))).toMatchObject([
    { title: 'cat a', state: 'failed' },
    { title: 'sleep 1', state: 'stopped' },
    { title: 'sleep 2', state: 'stopped' },
    { type: 'stopped' },
  ])
})

it('keeps the failure of a command that ended before the stop', () => {
  const state = { status: 'error', input: { command: 'cat a' }, error: { message: 'No such file' } }
  expect(blocks(turn('cancelled', [tool('shell', state)], interrupted))).toMatchObject([
    { title: 'cat a', state: 'failed' },
    { type: 'stopped' },
  ])
})

it('shows a denied command as denied and keeps later errors', () => {
  const denied = tool('shell', {
    status: 'error',
    input: { command: 'rm a' },
    error: { message: 'The user declined this tool call' },
  })
  expect(blocks(turn('completed', [denied], interrupted))).toEqual([
    { type: 'run', title: 'rm a', detail: '', state: 'denied' },
  ])
  const failed = tool('shell', { status: 'error', input: { command: 'rm b' }, error: { message: 'No such file' } })
  expect(blocks(turn('failed', [failed], interrupted))).toMatchObject([
    { type: 'run', state: 'failed', detail: 'No such file' },
    { type: 'error', text: 'Step interrupted' },
  ])
})

it('says what a waiting command waits for', () => {
  const push = tool('shell', { status: 'running', input: { command: 'git push' } })
  const request = { id: 'per_1', kind: { type: 'permission', tool: 'shell', arguments: { resources: ['git push'] } } }
  expect(blocks(turn('running', [push]))).toMatchObject([{ type: 'run', state: 'running' }])
  expect(blocks(turn('running', [push]), 'running', [request])).toMatchObject([
    { type: 'run', state: 'waiting' },
    { type: 'approval', request: 'per_1', tool: 'shell', detail: 'git push' },
  ])
})

it('shows all that an approval is for', () => {
  const detail = (args: unknown) => {
    const request = { id: 'per_1', kind: { type: 'permission', tool: 'shell', arguments: args } }
    return blocks(turn('running', []), 'running', [request]).map((part) => (part as { detail: string }).detail)
  }
  expect(detail({ resources: ['git push', 'rm a'] })).toEqual(['git push\nrm a'])
  // Told apart from the two above.
  expect(detail({ resources: ['git push\nrm a', 'ls'] })[0]).toContain('"git push\\nrm a"')
  expect(detail({ resources: ['git *'], command: 'git push --force' })[0]).toContain('git push --force')
  expect(detail({ resources: [] })[0]).toContain('resources')
})

it('shows a request that the saved history does not have yet', () => {
  const request = { id: 'per_1', kind: { type: 'permission', tool: 'shell', arguments: { resources: ['git push'] } } }
  const latest = { id: 'turn_2', status: 'running', requests: [request] }
  const approval = [{ type: 'tool-call', toolName: 'approval' }]
  expect(toMessages([], latest)).toMatchObject([{ role: 'assistant', content: approval }])
  expect(toMessages([{ items: [turn('completed', [])] }], latest).at(-1)).toMatchObject({ content: approval })
})

it('asks a question once, then keeps the answer', () => {
  const input = { questions: [{ question: 'Which format?' }] }
  const schema = [
    { key: 'q0', type: 'string', description: 'Which format?', custom: true, options: [{ value: 'CSV' }] },
  ]
  const request = { id: 'frm_1', kind: { type: 'question', text: 'Which format?', schema } }
  expect(blocks(turn('running', [tool('question', { status: 'running', input })]), 'running', [request])).toEqual([
    {
      type: 'question',
      request: 'frm_1',
      text: 'Which format?',
      fields: [
        { key: 'q0', text: 'Which format?', several: false, custom: true, options: [{ value: 'CSV', label: 'CSV' }] },
      ],
    },
  ])
  const answered = tool('question', { status: 'completed', input, metadata: { answers: [['CSV']] } })
  expect(blocks(turn('completed', [answered]))).toEqual([
    { type: 'answered', question: 'Which format?', answer: 'CSV' },
  ])
})

it('puts the oldest turn first and splits a turn where someone added to it', () => {
  const reply = (text: string) => ({ type: 'assistant', content: [{ type: 'text', text }] })
  const first = {
    id: 'a',
    status: 'completed',
    items: [user, reply('one'), { type: 'user', text: 'Also' }, reply('two')],
  }
  const second = { id: 'b', status: 'completed', items: [{ type: 'user', text: 'Next' }] }
  const read = toMessages([{ items: [second, first] }]).map(({ role, content }) => [
    role,
    typeof content === 'string' ? content : content.map((part) => ('text' in part ? part.text : '')).join(),
  ])
  expect(read).toEqual([
    ['user', 'Go'],
    ['assistant', 'one'],
    ['user', 'Also'],
    ['assistant', 'two'],
    ['user', 'Next'],
  ])
})

it('gives the reason when a turn fails before the agent writes anything', () => {
  const entry = { id: 'turn_1', status: 'failed', items: [user] }
  const [, reply] = toMessages([{ items: [entry] }], {
    id: 'turn_1',
    status: 'failed',
    result: { error: 'Model not found' },
  })
  expect(reply.content).toMatchObject([{ args: { type: 'error', text: 'Model not found' } }])
})

it('says that a turn failed after the agent had written something', () => {
  const failed = { type: 'error', text: 'The agent could not finish.' }
  expect(blocks(turn('failed', [{ type: 'text', text: 'Looking' }]))).toMatchObject([{ text: 'Looking' }, failed])
})

it('tells a message for the next step from one for the next turn', () => {
  const queue = [
    { id: 'm1', delivery: 'steer', payload: { text: 'Now' } },
    { id: 'm2', delivery: 'queue', payload: { text: 'Later' } },
    { id: 'turn_1', text: 'Already a turn' },
  ]
  expect(toQueue([{ items: [turn('running', [])], queue }])).toEqual([
    { id: 'm1', text: 'Now', steering: true },
    { id: 'm2', text: 'Later', steering: false },
  ])
})

it('knows when a sent message reached the records, even when it repeats an earlier one', () => {
  const history = (...ids: string[]) =>
    toMessages([{ items: ids.map((id) => ({ id, items: [{ type: 'user', text: 'Go on' }] })) }])
  const sent = { text: 'Go on', as: 'message' as const, before: saidIds(history('turn_1'), []) }
  expect(hasArrived(sent, history('turn_1'), [])).toBe(false)
  expect(hasArrived(sent, history('turn_2', 'turn_1'), [])).toBe(true)
  expect(hasArrived(sent, history('turn_1'), [{ id: 'turn_2', text: 'Go on' }])).toBe(true)
})

it('keeps an unsaved reply above the note that its turn was stopped', () => {
  const messages = toMessages([{ items: [{ id: 'turn_1', status: 'cancelled', items: [user] }] }])
  const [, reply] = withLive(messages, [{ id: 'm', text: 'Half a rep' }])
  expect(reply?.content).toMatchObject([{ type: 'text', text: 'Half a rep' }, { toolName: 'stopped' }])
})

it('draws live text that repeats what the person wrote', () => {
  const asked = { id: 'turn_1', status: 'running', items: [{ type: 'user', text: 'Say exactly Hello' }] }
  expect(withLive(toMessages([{ items: [asked] }]), [{ id: 'm', text: 'Hello' }]).at(-1)).toMatchObject({
    role: 'assistant',
    content: [{ type: 'text', text: 'Hello' }],
  })
})

it('draws a reply once when the same run goes on to a queued message', () => {
  const first = { ...turn('completed', [{ type: 'text', text: 'About a heron' }]), id: 'turn_1' }
  const queued = { ...turn('running', []), id: 'turn_2' }
  const messages = toMessages([{ items: [queued, first] }])
  const live = [
    { id: 'm1', text: 'About a heron' },
    { id: 'm2', text: 'About the' },
  ]
  const drawn = JSON.stringify(withLive(messages, live))
  expect(drawn.split('About a heron')).toHaveLength(2)
  expect(drawn).toContain('About the')
})

it('draws live text only until a saved message has it', () => {
  const live = [{ id: 'm', text: '… and done' }]
  const working = toMessages([{ items: [turn('running', [{ type: 'text', text: 'Looking' }])] }])
  expect(withLive(working, live).at(-1)?.content).toHaveLength(2)
  const saved = toMessages([{ items: [turn('completed', [{ type: 'text', text: 'Fixed and done' }])] }])
  expect(withLive(saved, live)).toBe(saved)
})
