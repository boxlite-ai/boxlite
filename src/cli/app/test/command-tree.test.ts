import assert from 'node:assert/strict'
import { PassThrough } from 'node:stream'
import { test } from 'node:test'
import type { Command } from 'commander'
import { buildProgram } from '../src/cli.js'
import { cleanup, cli, linkJson, mockApi, project, tempDir } from './helpers.js'

function commandTree(): Command {
  const io = { stdin: new PassThrough(), stdout: new PassThrough(), stderr: new PassThrough(), isTTY: false }
  return buildProgram({ cwd: '.', env: {}, io })
}

test('the App command tree exposes project, lifecycle and operational commands directly', () => {
  const root = commandTree()
  const children: Record<string, string> = {
    '': [
      'access ack activity apply auth build check clone context create curl db delete deploy deployment deployments',
      'dev docs doctor domains env export feedback forget handoff init list login logout logs open plan preview probe',
      'pull recall remember restart restore rollback schedule secrets services sleep sql status submit unack upload',
      'vars view volume whoami',
    ].join(' '),
    auth: 'email provider redirect-uris status test-session users',
    db: 'applied diff export import info migration migrations proxy reset restore rows schema snapshot snapshots sql view',
    'db migration': 'new',
    env: 'create delete dev-config list show',
    schedule: 'list run',
    secrets: 'add list ref rm set unref',
    upload: 'complete put start',
    vars: 'copy import list set unset',
    volume: 'cp ls rm',
  }
  for (const [path, names] of Object.entries(children)) {
    let group = root
    for (const name of path.split(' ').filter(Boolean)) {
      const child = group.commands.find((cmd) => cmd.name() === name)
      assert.ok(child, path)
      group = child
    }
    assert.deepEqual(group.commands.map((cmd) => cmd.name()).sort(), names.split(' '), path)
  }
  assert.doesNotMatch(root.helpInformation(), /^  build\b/m)
  assert.deepEqual(root.commands.find((cmd) => cmd.name() === 'list')?.aliases(), ['ls'])
  const db = root.commands.find((cmd) => cmd.name() === 'db')!
  assert.deepEqual(db.commands.find((cmd) => cmd.name() === 'sql')?.aliases(), ['query'])
})

test('App help, offline reference and usage errors show runnable commands', async () => {
  const cwd = await tempDir()
  try {
    const opts = { cwd, env: {} }
    for (const args of [
      ['--help'],
      ['db', 'query', '--help'],
      ['docs', 'reference', 'logs'],
      ['docs', 'reference', 'app', 'logs'],
    ]) {
      const result = await cli(args, opts)
      assert.equal(result.code, 0, result.stderr)
      assert.match(result.stdout, /boxlite app/)
      assert.doesNotMatch(result.stdout, /boxlite app app\b/)
    }
    const build = await cli(['build', '--json'], opts)
    assert.equal(JSON.parse(build.stderr).error.code, 'not_available')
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

test('lifecycle positionals select the App and destructive retries retain global target options', async () => {
  const cwd = await tempDir()
  const { agent, pool } = mockApi()
  const opts = { cwd, dispatcher: agent }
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

test('App output preserves user text that resembles a command in JSON and human mode', async () => {
  const cwd = await tempDir()
  const { agent, pool } = mockApi()
  const note = { id: 1, text: 'use demo-cli logs', created_at: '2026-11-01T00:00:00Z' }
  try {
    pool.intercept({ method: 'GET', path: '/apps/orders/notes' }).reply(200, [note]).times(2)
    const opts = { cwd, dispatcher: agent }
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
