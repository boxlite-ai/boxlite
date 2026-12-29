// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { expect, it } from 'vitest'
import type { AgentItem, AgentRequest, AgentTool, AgentTurn } from '@/api/agents'
import { hasArrived, saidIds, toMessages, toQueue, withLive } from './messages'

let made = 0
const item = (type: AgentItem['type'], fields: Partial<AgentItem> = {}): AgentItem => ({
  id: `i${made++}`,
  turn_id: 'turn_1',
  type,
  status: 'completed',
  text: null,
  tool: null,
  plan: null,
  error: null,
  truncated: false,
  ...fields,
})
const said = (text: string, fields: Partial<AgentItem> = {}) => item('user_message', { text, ...fields })
const wrote = (text: string) => item('agent_message', { text })
const reported = (message: string) => item('agent_message', { status: 'failed', error: { message } })
const tool = (name: string, call: Partial<AgentTool>, fields: Partial<AgentItem> = {}) =>
  item('tool_call', { tool: { name, title: null, input: null, output: null, changes: [], ...call }, ...fields })
const run = (command: string, message?: string) =>
  tool('shell', { input: { command } }, message ? { status: 'failed', error: { message } } : {})
const running = (command: string) => tool('shell', { input: { command } }, { status: 'in_progress' })

type Turn = { id: string; status: string; error?: string; items: AgentItem[] }
/** What the API returns for turns given oldest first. */
const history = (...turns: Turn[]) => ({
  items: turns.flatMap(({ id, items }) => items.map((entry) => ({ ...entry, turn_id: id }))).reverse(),
  turns: turns.map(({ id, status, error = null }): AgentTurn => ({ id, status, text: null, error })).reverse(),
})
const turn = (status: string, items: AgentItem[], fields: Partial<Turn> = {}): Turn => ({
  id: 'turn_1',
  status,
  items: [said('Go'), ...items],
  ...fields,
})
const blocks = (turns: Turn[], requests?: AgentRequest[]) =>
  toMessages(history(...turns), requests)
    .filter((message) => message.role === 'assistant')
    .flatMap((message) => (typeof message.content === 'string' ? [] : message.content))
    .map((part) => ('args' in part ? part.args : part))
const push: AgentRequest = {
  id: 'per_1',
  kind: { type: 'permission', tool: 'shell', arguments: { resources: ['git push'] } },
}

it('shows a stopped turn as stopped, not failed', () => {
  const items = [run('sleep 120', 'Tool execution interrupted'), reported('Step interrupted')]
  expect(blocks([turn('cancelled', items)])).toMatchObject([
    { type: 'run', title: 'sleep 120', state: 'stopped' },
    { type: 'stopped' },
  ])
})

it('shows every command a stop interrupted as stopped, and one that failed before it as failed', () => {
  const commands = [
    run('cat a', 'No such file'),
    run('sleep 1', 'Tool execution interrupted'),
    run('sleep 2', 'Tool execution interrupted'),
  ]
  expect(blocks([turn('cancelled', [...commands, reported('Step interrupted')])])).toMatchObject([
    { title: 'cat a', state: 'failed' },
    { title: 'sleep 1', state: 'stopped' },
    { title: 'sleep 2', state: 'stopped' },
    { type: 'stopped' },
  ])
})

it('counts only the last Codex command as stopped, because Codex gives no reason', () => {
  const commands = [run('cat a', 'Codex call failed'), run('sleep 1', 'Codex call failed')]
  expect(blocks([turn('cancelled', commands)])).toMatchObject([
    { title: 'cat a', state: 'failed' },
    { title: 'sleep 1', state: 'stopped' },
    { type: 'stopped' },
  ])
})

it('keeps an OpenCode command that failed by itself as failed when the turn is stopped after it', () => {
  // OpenCode gives no error for an exit code, only the output.
  const exited = tool('shell', { input: { command: 'make' }, output: 'Exited with code 2' }, { status: 'failed' })
  expect(blocks([turn('cancelled', [exited])])).toMatchObject([{ title: 'make', state: 'failed' }, { type: 'stopped' }])
  const joined = [
    { id: 'msg_1', status: 'cancelled', items: [said('Go', { id: 'msg_1' }), exited] },
    { id: 'msg_2', status: 'cancelled', items: [said('Also', { id: 'msg_2' })] },
  ]
  expect(blocks(joined).filter((part) => 'type' in part && part.type === 'stopped')).toHaveLength(1)
  // Codex cuts the last command off and says no more than that it failed.
  const cut = tool('shell', { input: { command: 'make' } }, { status: 'failed' })
  expect(blocks([turn('cancelled', [cut])])).toMatchObject([{ title: 'make', state: 'stopped' }, { type: 'stopped' }])
})

it('says once that a run ended when a message had joined it', () => {
  const joined = (status: string, error?: string): Turn[] => [
    { id: 'msg_1', status, error, items: [said('Go', { id: 'msg_1' }), run('make', 'No rule')] },
    { id: 'msg_2', status, error, items: [said('Also', { id: 'msg_2' }), wrote('On it')] },
  ]
  const ends = (turns: Turn[]) =>
    blocks(turns).filter((part) => ['stopped', 'error'].includes((part as Turn & { type: string }).type))
  expect(ends(joined('cancelled'))).toEqual([{ type: 'stopped' }])
  expect(ends(joined('failed', 'No credit'))).toEqual([{ type: 'error', text: 'No credit' }])
  // Two runs that were stopped one after the other.
  const [first, second] = joined('cancelled')
  first.items.push(reported('Step interrupted'))
  expect(ends([first, second])).toHaveLength(2)
  const [one, other] = joined('failed', 'No credit')
  expect(ends([one, { ...other, error: 'No model' }])).toHaveLength(2)
  // Codex keeps a message in the turn it joined, so these are two runs too.
  expect(ends([turn('cancelled', []), turn('cancelled', [], { id: 'turn_2' })])).toHaveLength(2)
})

it('shows a denied command as denied and keeps later errors', () => {
  const denied = run('rm a', 'The user declined this tool call')
  expect(blocks([turn('completed', [denied, reported('Step interrupted')])])).toEqual([
    { type: 'run', title: 'rm a', detail: '', state: 'denied' },
  ])
  const failed = [run('rm b', 'No such file'), reported('Step interrupted')]
  expect(blocks([turn('failed', failed, { error: 'Step interrupted' })])).toMatchObject([
    { type: 'run', state: 'failed', detail: 'No such file' },
    { type: 'error', text: 'Step interrupted' },
  ])
})

it('says what a waiting command waits for', () => {
  const turns = [turn('running', [running('git push')])]
  expect(blocks(turns)).toMatchObject([{ type: 'run', state: 'running' }])
  expect(blocks(turns, [push])).toMatchObject([
    { type: 'run', state: 'waiting' },
    { type: 'approval', request: 'per_1', tool: 'shell', detail: 'git push' },
  ])
})

it('shows all that an approval is for', () => {
  const detail = (args: unknown) =>
    blocks([turn('running', [])], [{ ...push, kind: { ...push.kind, arguments: args } }]).map(
      (part) => (part as { detail: string }).detail,
    )
  expect(detail({ resources: ['git push', 'rm a'] })).toEqual(['git push\nrm a'])
  // Told apart from the two above.
  expect(detail({ resources: ['git push\nrm a', 'ls'] })[0]).toContain('"git push\\nrm a"')
  expect(detail({ resources: ['git *'], command: 'git push --force' })[0]).toContain('git push --force')
  expect(detail({ resources: [] })[0]).toContain('resources')
})

it('shows a request below all else, even without a saved history', () => {
  const approval = { type: 'tool-call', toolName: 'approval' }
  expect(toMessages(history(), [push])).toMatchObject([{ role: 'assistant', content: [approval] }])
  // The request can belong to an older turn than the last message.
  const joined = history(turn('running', [running('git push')]), {
    id: 'msg_2',
    status: 'running',
    items: [said('Also')],
  })
  expect(toMessages(joined, [push]).at(-1)).toMatchObject({ role: 'assistant', content: [approval] })
})

it('asks a question once, then keeps the answer', () => {
  const input = { questions: [{ question: 'Which format?' }] }
  const schema = [
    { key: 'q0', type: 'string', description: 'Which format?', custom: true, options: [{ value: 'CSV' }] },
  ]
  const request = { id: 'frm_1', kind: { type: 'question', text: 'Which format?', schema } }
  expect(blocks([turn('running', [tool('question', { input }, { status: 'in_progress' })])], [request])).toEqual([
    {
      type: 'question',
      request: 'frm_1',
      text: 'Which format?',
      fields: [
        { key: 'q0', text: 'Which format?', several: false, custom: true, options: [{ value: 'CSV', label: 'CSV' }] },
      ],
    },
  ])
  const output = 'User has answered your questions: "Which format?"="CSV". You can now continue with the answers.'
  expect(blocks([turn('completed', [tool('question', { input, output })])])).toEqual([
    { type: 'answered', question: 'Which format?', answer: 'CSV' },
  ])
  // Asking the same again hides only the call that waits.
  const again = [
    turn('completed', [tool('question', { input, output })]),
    { ...turn('running', [tool('question', { input }, { status: 'in_progress' })]), id: 'msg_again' },
  ]
  expect(blocks(again, [request])).toMatchObject([{ type: 'answered', answer: 'CSV' }, { type: 'question' }])
})

it('puts the oldest turn first and splits a turn where someone added to it', () => {
  const first = turn('completed', [wrote('one'), said('Also'), wrote('two')], { id: 'a' })
  const second = { id: 'b', status: 'completed', items: [said('Next')] }
  const read = toMessages(history(first, second)).map(({ role, content }) => [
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

it('keeps the ID of every message when earlier items of the same turn arrive', () => {
  const whole = history(turn('completed', [wrote('one'), said('Also'), wrote('two')]))
  const half = { ...whole, items: whole.items.slice(0, 2) }
  const ids = toMessages(whole).map(({ id }) => id)
  expect(new Set(ids).size).toBe(4)
  expect(toMessages(half).map(({ id }) => id)).toEqual(ids.slice(2))
})

it('shows only the newest checklist of a turn, in its latest place', () => {
  const plan = (status: 'pending' | 'completed') => item('plan', { plan: [{ content: 'Test', status }] })
  expect(blocks([turn('completed', [plan('pending'), wrote('Go'), plan('completed')])])).toEqual([
    { type: 'text', text: 'Go' },
    { type: 'plan', steps: [{ content: 'Test', status: 'completed' }] },
  ])
})

it('shows reasoning, patches and a shortened conversation', () => {
  const change = { kind: 'modify' as const, path: 'a.ts', old_path: null, patch: '@@ -1 +1 @@\n-a\n+b\n' }
  const items = [
    item('reasoning', { text: 'Look first' }),
    item('reasoning', { text: ' ' }),
    tool('edit', { changes: [change] }),
    tool('edit', { changes: [change] }, { status: 'failed', error: { message: 'File changed' } }),
    item('compaction'),
  ]
  expect(blocks([turn('completed', items)])).toMatchObject([
    { type: 'reasoning', text: 'Look first' },
    { type: 'patch', kind: 'modify', path: 'a.ts', patch: change.patch },
    { type: 'run', title: 'a.ts', detail: 'File changed', state: 'failed' },
    { type: 'run', title: 'Shortened earlier messages', state: 'done' },
  ])
})

it('says that BoxLite shortened an item', () => {
  const note = 'BoxLite shortened this'
  const items = [
    { ...wrote('A long story'), truncated: true },
    tool('shell', { input: { command: 'cat log' }, output: 'line' }, { truncated: true }),
    tool('edit', { changes: [{ kind: 'modify', path: 'a.ts', old_path: null, patch: null }] }, { truncated: true }),
  ]
  const shown = blocks([turn('completed', items)]).map((part) => JSON.stringify(part))
  expect(shown).toHaveLength(3)
  for (const part of shown) expect(part).toContain(note)
})

it('gives the reason when a turn fails before the agent writes anything', () => {
  expect(blocks([turn('failed', [], { error: 'Model not found' })])).toEqual([
    { type: 'error', text: 'Model not found' },
  ])
})

it('says that a turn failed after the agent had written something', () => {
  const failed = { type: 'error', text: 'The agent could not finish.' }
  expect(blocks([turn('failed', [wrote('Looking')])])).toMatchObject([{ text: 'Looking' }, failed])
})

it('lists queued messages in the order they run, and tells which this page sent on', () => {
  const queued = (id: string, text: string): AgentTurn => ({ id, status: 'queued', text, error: null })
  const { items, turns } = history(turn('running', []))
  expect(toQueue({ items, turns: [queued('m2', 'Later'), queued('m1', 'Now'), ...turns] }, new Set(['m1']))).toEqual([
    { id: 'm1', text: 'Now', steering: true, editable: true },
    { id: 'm2', text: 'Later', steering: false, editable: true },
  ])
})

it.each([
  ['20 KB', 'x'.repeat(20 * 1024), true],
  ['a byte more', 'x'.repeat(20 * 1024) + 'x', false],
  ['20 KB of two-byte characters', 'é'.repeat(20 * 1024), false],
  ['no text', null, false],
])('offers to edit a queued message only when the agent lists all of it: %s', (_, text, editable) => {
  expect(toQueue({ items: [], turns: [{ id: 'm1', status: 'queued', text, error: null }] })).toMatchObject([
    { editable },
  ])
})

it('knows when a sent message reached the records, even when it repeats an earlier one', () => {
  const read = (...ids: string[]) =>
    toMessages(history(...ids.map((id) => ({ id, status: 'completed', items: [said('Go on', { id })] }))))
  const sent = { text: 'Go on', as: 'message' as const, before: saidIds(read('turn_1'), []) }
  expect(hasArrived(sent, read('turn_1'), [])).toBe(false)
  expect(hasArrived(sent, read('turn_1', 'turn_2'), [])).toBe(true)
  expect(hasArrived(sent, read('turn_1'), [{ id: 'turn_2', text: 'Go on' }])).toBe(true)
})

it('keeps an unsaved reply above the note that its turn was stopped', () => {
  const [, reply] = withLive(toMessages(history(turn('cancelled', []))), [{ id: 'm', text: 'Half a rep' }])
  expect(reply?.content).toMatchObject([{ type: 'text', text: 'Half a rep' }, { toolName: 'stopped' }])
})

it('draws live text that repeats what the person wrote', () => {
  const asked = history({ id: 'turn_1', status: 'running', items: [said('Say exactly Hello')] })
  expect(withLive(toMessages(asked), [{ id: 'm', text: 'Hello' }]).at(-1)).toMatchObject({
    role: 'assistant',
    content: [{ type: 'text', text: 'Hello' }],
  })
})

it('draws a reply once when the same run goes on to a queued message', () => {
  const messages = toMessages(
    history(turn('completed', [wrote('About a heron')]), turn('running', [], { id: 'turn_2' })),
  )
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
  const working = toMessages(history(turn('running', [wrote('Looking')])))
  expect(withLive(working, live).at(-1)?.content).toHaveLength(2)
  const saved = toMessages(history(turn('completed', [wrote('Fixed and done')])))
  expect(withLive(saved, live)).toBe(saved)
})
