// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { expect, it } from 'vitest'
import { describeTool, headline } from './agent-items'
import type { AgentItem, AgentTool, FileChange } from './agents'

const patch = '@@ -1 +1 @@\n-a\n+b\n'
const describe = (tool: Partial<AgentTool>, item: Partial<AgentItem> = {}) =>
  describeTool({
    status: 'completed',
    error: null,
    ...item,
    tool: { name: 'shell', title: null, input: null, output: null, changes: [], ...tool },
  } as AgentItem)
const failed = (message: string) => ({ status: 'failed' as const, error: { message } })

it.each([
  [`/bin/bash -lc 'ls -la'`, 'ls -la'],
  ['/bin/bash -lc pwd', 'pwd'],
  [`/usr/bin/zsh -lc "echo \\"\\$HOME\\" 'a b'"`, `echo "$HOME" 'a b'`],
  [`/bin/sh -c 'echo '"'"'hi'"'"''`, `echo 'hi'`],
  ['/bin/bash -lc ls && rm x', '/bin/bash -lc ls && rm x'],
  ['bash -x build.sh', 'bash -x build.sh'],
])('shows the command Codex wrote, not the shell around it: %s', (command, title) => {
  expect(describe({ title: command, input: { command, cwd: '/workspace' } })).toMatchObject({ title, input: undefined })
})

it('keeps the full command when the label shows only its start', () => {
  const command = 'cat <<EOF\nhi\nEOF'
  expect(describe({ input: { command } })).toMatchObject({ title: 'cat <<EOF …', input: command })
  expect(headline('x'.repeat(300))).toHaveLength(202)
})

it('labels OpenCode code with the code, and other tools with their name', () => {
  expect(describe({ name: 'execute', input: { code: 'print(1)' } }).title).toBe('print(1)')
  expect(describe({ name: 'read', title: 'src/a.ts', input: { path: 'src/a.ts' } }).title).toBe('read src/a.ts')
  expect(describe({ name: 'web_search', title: 'backoff' })).toMatchObject({
    title: 'Web search: backoff',
    input: undefined,
  })
  expect(describe({ name: 'custom', input: { q: 1 }, output: 'ok' })).toMatchObject({
    title: 'custom',
    input: '{\n  "q": 1\n}',
    output: 'ok',
  })
  expect(describe({ name: 'custom', input: { command: 7, questions: 'text' } }).title).toBe('custom')
})

it('draws the same change of OpenCode and Codex alike', () => {
  const change = (text: string): FileChange => ({ kind: 'modify', path: 'a.ts', old_path: null, patch: text })
  const [openCode, codex] = [`--- a.ts\n+++ a.ts\n${patch}`, patch].map((text) => describe({ changes: [change(text)] }))
  expect(openCode).toEqual(codex)
  expect(codex).toMatchObject({ title: 'a.ts', changes: [{ kind: 'modify', path: 'a.ts', patch }] })
})

it('turns whole Codex files into signed lines and keeps both paths of a move', () => {
  const change = (kind: FileChange['kind'], path: string, patch: string | null, old_path: string | null = null) => ({
    kind,
    path,
    old_path,
    patch,
  })
  const created = '@@ -0,0 +1 @@\n+one\n'
  const changes = [
    change('add', 'new.ts', 'one\r\n\r\ntwo\n'),
    change('delete', 'old.ts', '-- gone'),
    change('add', 'empty.ts', ''),
    change('add', 'open-code.ts', `--- open-code.ts\n+++ open-code.ts\n${created}`),
    change('move', 'b.ts', `${patch}\n\nMoved to: b.ts`, 'a.ts'),
    change('modify', 'long.ts', null),
  ]
  const drawn = describe({ changes })
  expect(drawn.title).toBe('6 files')
  expect(drawn.changes).toEqual([
    { kind: 'add', path: 'new.ts', patch: '@@ -0,0 +1,3 @@\n+one\r\n+\r\n+two' },
    { kind: 'delete', path: 'old.ts', patch: '@@ -1,1 +0,0 @@\n--- gone' },
    { kind: 'add', path: 'empty.ts', patch: '' },
    { kind: 'add', path: 'open-code.ts', patch: created },
    { kind: 'move', path: 'b.ts', oldPath: 'a.ts', patch },
    { kind: 'modify', path: 'long.ts', patch: '' },
  ])
})

it('shows the text OpenCode writes to a file, unless the write failed', () => {
  const write = { name: 'write', title: 'a.py', input: { path: 'a.py', content: 'one\ntwo\n' } }
  expect(describe(write)).toMatchObject({
    title: 'a.py',
    changes: [{ kind: 'add', path: 'a.py', patch: '@@ -0,0 +1,2 @@\n+one\n+two' }],
  })
  expect(describe(write, failed('No space left'))).toMatchObject({
    title: 'write a.py',
    changes: [],
    error: 'No space left',
  })
})

it('tells a refusal and a stop from a failure', () => {
  for (const message of ['The user declined this tool call', 'Codex declined this call'])
    expect(describe({}, failed(message))).toMatchObject({ denied: true, interrupted: false })
  for (const message of ['Tool execution interrupted', 'Codex call interrupted'])
    expect(describe({}, failed(message))).toMatchObject({ denied: false, interrupted: true })
  expect(describe({}, failed('No such file'))).toMatchObject({
    denied: false,
    interrupted: false,
    error: 'No such file',
  })
  // The output says more than this.
  expect(describe({ output: '1 failed' }, failed('Codex call failed')).error).toBeUndefined()
  expect(describe({}, failed('Codex call failed')).error).toBe('Codex call failed')
})

it('reads the answers of the person out of what OpenCode saved', () => {
  const ask = (output: string | null, ...questions: string[]) =>
    describe({ name: 'question', input: { questions: questions.map((question) => ({ question })) }, output })
  const saved = (pairs: string) =>
    `User has answered your questions: ${pairs}. You can now continue with the user's answers in mind.`
  expect(ask(saved('"Which format?"="CSV"'), 'Which format?')).toMatchObject({ title: 'Which format?', answer: 'CSV' })
  expect(ask(saved('"A?"="x", "B?"="the "big" one, y"'), 'A?', 'B?').answer).toBe('x, the "big" one, y')
  expect(ask('In words we do not know', 'A?').answer).toBeUndefined()
  expect(ask(saved('"A?"="x"'), 'A?', 'B?').answer).toBeUndefined()
  expect(ask(null, 'A?').answer).toBeUndefined()
})
