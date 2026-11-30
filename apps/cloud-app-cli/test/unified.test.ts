import assert from 'node:assert/strict'
import { PassThrough } from 'node:stream'
import { test } from 'node:test'
import type { Command } from 'commander'
import { buildProgram } from '../src/cli.js'
import type { CliMode } from '../src/invocation.js'
import { cleanup, cli, linkJson, mockApi, project, tempDir } from './helpers.js'

function tree(mode: CliMode): Command {
  const io = { stdin: new PassThrough(), stdout: new PassThrough(), stderr: new PassThrough(), isTTY: false }
  return buildProgram({ mode, cwd: '.', env: {}, io })
}

function compareCommand(old: Command, current: Command, path: string): void {
  assert.deepEqual(current.aliases(), old.aliases(), path)
  assert.deepEqual(
    current.options.map((o) => o.flags),
    old.options.map((o) => o.flags),
    path,
  )
  const operands = (c: Command) => c.registeredArguments.map((a) => [a.name(), a.required, a.variadic])
  assert.deepEqual(operands(current), operands(old), path)
  for (const sub of old.commands) {
    const child = current.commands.find((c) => c.name() === sub.name())
    assert.ok(child, `${path} ${sub.name()}`)
    compareCommand(sub, child, `${path} ${sub.name()}`)
  }
}

test('unified command tree exposes standalone project and App commands, including hidden leaves and aliases', () => {
  const legacy = tree('standalone')
  const unified = tree('unified')
  assert.deepEqual(
    unified.options.map((o) => o.flags),
    legacy.options.map((o) => o.flags),
  )
  const group = legacy.commands.find((c) => c.name() === 'app')!
  for (const command of [...legacy.commands.filter((c) => c !== group), ...group.commands]) {
    const found = unified.commands.find((c) => c.name() === command.name())
    assert.ok(found, command.name())
    compareCommand(command, found, found.name())
  }
  assert.ok(!unified.commands.some((c) => c.name() === 'app'))
})

test('unified help, offline reference and usage errors show runnable commands', async () => {
  const cwd = await tempDir()
  try {
    const opts = { mode: 'unified' as const, cwd, env: {} }
    for (const args of [
      ['--help'],
      ['db', 'query', '--help'],
      ['docs', 'reference', 'logs'],
      ['docs', 'reference', 'app', 'logs'],
    ]) {
      const result = await cli(args, opts)
      assert.equal(result.code, 0, result.stderr)
      assert.match(result.stdout, /boxlite app/)
      assert.doesNotMatch(result.stdout, /boxlite-app|boxlite app app\b/)
    }
    const error = await cli(['db', 'rows', '--json'], opts)
    assert.equal(error.code, 1)
    assert.equal(error.stdout, '')
    assert.equal(JSON.parse(error.stderr).error.next, 'see `boxlite app db rows --help`')
  } finally {
    await cleanup(cwd)
  }
})

test('organization listings need no App and preserve the complete response', async () => {
  const cwd = await tempDir()
  const { agent, pool } = mockApi()
  try {
    for (const deleted of [false, true]) {
      const row = deleted ? { name: 'orders', purgeAfter: 'later' } : { name: 'orders', status: 'live', url: null }
      pool.intercept({ method: 'GET', path: deleted ? '/apps/deleted' : '/apps' }).reply(200, [row])
      const result = await cli([deleted ? 'ls' : 'list', ...(deleted ? ['--deleted'] : []), '--json'], {
        mode: 'unified',
        cwd,
        dispatcher: agent,
      })
      assert.equal(result.code, 0, result.stderr)
      assert.deepEqual(JSON.parse(result.stdout), [row])
    }
    agent.assertNoPendingInterceptors()
  } finally {
    await agent.close()
    await cleanup(cwd)
  }
})

test('lifecycle positionals select the App and destructive retries retain the unified invocation', async () => {
  const cwd = await tempDir()
  const { agent, pool } = mockApi()
  const opts = { mode: 'unified' as const, cwd, dispatcher: agent }
  try {
    pool
      .intercept({ method: 'POST', path: '/apps', body: JSON.stringify({ name: 'orders' }) })
      .reply(201, { app: 'orders' })
    pool.intercept({ method: 'DELETE', path: '/apps/orders' }).reply(204)
    pool.intercept({ method: 'POST', path: '/apps/deleted/orders/restore' }).reply(200, { name: 'orders' })
    pool.intercept({ method: 'DELETE', path: '/apps/deleted/orders' }).reply(204)
    const refused = await cli(['delete', 'orders', '--json'], { ...opts, prefix: ['--context', 'team staging'] })
    assert.equal(refused.code, 10)
    assert.equal(
      JSON.parse(refused.stderr).error.command,
      "boxlite --context 'team staging' app delete orders --json --yes",
    )
    for (const args of [['create'], ['delete', '--yes'], ['restore'], ['delete', '--permanent', '--yes']]) {
      const result = await cli([...args, 'orders', '--json'], opts)
      assert.equal(result.code, 0, result.stderr)
    }
    const conflict = await cli(['--app', 'shop', 'delete', 'orders', '--yes', '--json'], opts)
    assert.equal(JSON.parse(conflict.stderr).error.code, 'usage')
    const linked = await project(cwd, { '.boxlite/link.json': linkJson() })
    const wrong = await cli(['delete', 'orders', '--yes', '--json'], { ...opts, cwd: linked })
    assert.equal(JSON.parse(wrong.stderr).error.code, 'invalid_link')
    agent.assertNoPendingInterceptors()
  } finally {
    await agent.close()
    await cleanup(cwd)
  }
})

test('unified output preserves user text that resembles a command in JSON and human mode', async () => {
  const cwd = await tempDir()
  const { agent, pool } = mockApi()
  const note = { id: 1, text: 'use boxlite-app app logs', created_at: '2026-11-01T00:00:00Z' }
  try {
    pool.intercept({ method: 'GET', path: '/apps/orders/notes' }).reply(200, [note]).times(2)
    const opts = { mode: 'unified' as const, cwd, dispatcher: agent }
    const args = ['--app', 'orders', 'recall']
    const human = await cli(args, opts)
    assert.equal(human.code, 0, human.stderr)
    assert.ok(human.stdout.includes(note.text))
    assert.deepEqual(JSON.parse((await cli([...args, '--json'], opts)).stdout), [note])
  } finally {
    await agent.close()
    await cleanup(cwd)
  }
})
