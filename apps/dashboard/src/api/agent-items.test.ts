// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { describe, expect, it } from 'vitest'
import { headline, toItems } from './agent-items'

const bodies = (...records: unknown[]) => toItems(records).map((item) => ({ ...item, id: undefined }))
const openCode = (...content: unknown[]) => ({ type: 'assistant', content })
const tool = (name: string, state: object) => ({ type: 'tool', id: 'call', name, state })
const patch = '@@ -1 +1 @@\n-a\n+b\n'

describe('toItems', () => {
  it('maps the same work in OpenCode and Codex to equal items', () => {
    const file = { file: 'a.ts', status: 'modified', patch: `--- a.ts\n+++ a.ts\n${patch}` }
    const fromOpenCode = bodies(
      { type: 'user', text: 'Fix it' },
      openCode(
        { type: 'reasoning', text: 'Look first' },
        tool('edit', { status: 'completed', input: { path: 'a.ts' }, metadata: { files: [file] } }),
        tool('shell', {
          status: 'completed',
          input: { command: 'make test' },
          content: [{ type: 'text', text: '1 failed' }],
          metadata: { exit: 1 },
        }),
        { type: 'text', text: 'Done' },
      ),
    )
    const fromCodex = bodies(
      { type: 'user', content: [{ type: 'text', text: 'Fix it' }] },
      { type: 'reasoning', summary: ['Look first'], content: [] },
      {
        type: 'fileChange',
        status: 'completed',
        changes: [{ path: 'a.ts', kind: { type: 'update', move_path: null }, diff: patch }],
      },
      { type: 'commandExecution', command: 'make test', status: 'failed', aggregatedOutput: '1 failed', exitCode: 1 },
      { type: 'assistant', text: 'Done' },
    )
    expect(fromOpenCode).toEqual(fromCodex)
    expect(fromCodex.map((item) => item.type)).toEqual([
      'user_message',
      'reasoning',
      'tool_call',
      'tool_call',
      'agent_message',
    ])
    expect(fromCodex[2]).toMatchObject({ tool: { kind: 'edit', changes: [{ kind: 'modify', path: 'a.ts', patch }] } })
  })

  it.each([
    [`/bin/bash -lc 'ls -la'`, 'ls -la'],
    ['/bin/bash -lc pwd', 'pwd'],
    [`/usr/bin/zsh -lc "echo \\"\\$HOME\\" 'a b'"`, `echo "$HOME" 'a b'`],
    [`/bin/sh -c 'echo '"'"'hi'"'"''`, `echo 'hi'`],
    ['/bin/bash -lc ls && rm x', '/bin/bash -lc ls && rm x'],
    ['bash -x build.sh', 'bash -x build.sh'],
  ])('shows the command Codex wrote, not the shell around it: %s', (command, title) => {
    expect(bodies({ type: 'commandExecution', command, status: 'completed' })).toMatchObject([{ tool: { title } }])
  })

  it('names a note OpenCode wrote to the model by its description', () => {
    expect(bodies({ type: 'synthetic', description: 'Continuing after restart', text: 'Carry on.' })).toEqual([
      { type: 'unknown', name: 'Continuing after restart', text: 'Carry on.' },
    ])
  })

  it('turns whole Codex files into signed lines and keeps both paths of a move', () => {
    const changes = [
      { path: 'new.ts', kind: { type: 'add' }, diff: 'one\r\n\r\ntwo\n' },
      { path: 'old.ts', kind: { type: 'delete' }, diff: '-- gone' },
      { path: 'empty.ts', kind: { type: 'add' }, diff: '' },
      { path: 'a.ts', kind: { type: 'update', move_path: 'b.ts' }, diff: `${patch}\n\nMoved to: b.ts` },
    ]
    const [item] = bodies({ type: 'fileChange', status: 'completed', changes })
    expect(item).toMatchObject({
      tool: {
        title: '4 files',
        changes: [
          { kind: 'add', patch: '@@ -0,0 +1,3 @@\n+one\r\n+\r\n+two' },
          { kind: 'delete', patch: '@@ -1,1 +0,0 @@\n--- gone' },
          { kind: 'add', patch: '' },
          { kind: 'move', path: 'b.ts', old_path: 'a.ts', patch },
        ],
      },
    })
  })

  it('shows the text OpenCode writes to a file, unless the write failed', () => {
    const write = (status: string) =>
      bodies(openCode(tool('write', { status, input: { path: 'a.py', content: 'one\ntwo\n' } })))[0]
    expect(write('completed')).toMatchObject({
      tool: { kind: 'edit', title: 'a.py', changes: [{ kind: 'add', patch: '@@ -0,0 +1,2 @@\n+one\n+two' }] },
    })
    expect(write('error')).toMatchObject({ status: 'failed', tool: { kind: 'other', title: 'write a.py' } })
  })

  it('shows only the newest OpenCode checklist, in its latest place', () => {
    const plan = (status: string) =>
      tool('todowrite', { status: 'completed', metadata: { todos: [{ content: 'Test', status }] } })
    expect(bodies(openCode(plan('pending'), { type: 'text', text: 'Go' }, plan('completed')))).toEqual([
      { type: 'agent_message', text: 'Go' },
      { type: 'plan', status: 'completed', plan: [{ content: 'Test', status: 'completed' }] },
    ])
  })

  it('reports errors and skips records with nothing to show', () => {
    expect(
      bodies(
        { type: 'assistant', content: [], error: { type: 'provider', message: 'Rate limited' } },
        { type: 'idle', outcome: 'succeeded' },
        { type: 'idle', outcome: 'failed', error: { type: 'provider', message: 'Gave up' } },
        { type: 'reasoning', summary: [], content: [] },
      ),
    ).toEqual([
      { type: 'error', error: 'Rate limited' },
      { type: 'error', error: 'Gave up' },
    ])
  })

  it.each([
    [null],
    ['text'],
    [{ type: 7 }],
    [{ type: 'constructor' }],
    [{ type: 'user' }],
    [{ type: 'assistant', content: 'text' }],
    [{ type: 'reasoning', summary: 'text' }],
    [{ type: 'commandExecution', command: ['ls'] }],
    [{ type: 'fileChange', changes: [{ path: 'a.ts', diff: 1 }] }],
    [{ type: 'imageView', path: 'a.png' }],
  ])('keeps an unreadable record as text: %j', (record) => {
    const [item, ...rest] = bodies(record)
    expect(rest).toEqual([])
    expect(item).toMatchObject({ type: 'unknown' })
    expect(JSON.parse('text' in item ? (item.text ?? '') : '')).toEqual(record)
  })

  it('keeps a tool call whose metadata has an unfamiliar shape', () => {
    const state = {
      status: 'completed',
      input: { q: 1 },
      content: [{ text: 'ok' }],
      metadata: { files: 3, todos: 'x' },
    }
    expect(bodies(openCode(tool('custom', state)))).toMatchObject([
      { type: 'tool_call', status: 'completed', tool: { kind: 'other', title: 'custom', output: 'ok' } },
    ])
  })
})

it('keeps the full command when the label shows only its start', () => {
  const [item] = bodies({ type: 'commandExecution', command: 'cat <<EOF\nhi\nEOF' })
  expect(item).toMatchObject({ tool: { title: 'cat <<EOF …', input: 'cat <<EOF\nhi\nEOF' } })
  expect(headline('x'.repeat(300))).toHaveLength(202)
})
