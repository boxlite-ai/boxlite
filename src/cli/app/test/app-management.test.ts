import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { after, before, test } from 'node:test'
import { readFile, stat } from 'node:fs/promises'
import { join } from 'node:path'
import { PassThrough } from 'node:stream'
import { run } from '../src/cli.js'
import {
  API,
  BASE_TOML,
  cleanup,
  cli,
  JSON_HEADERS,
  KEY,
  linkJson,
  mockApi,
  project,
  SSE_HEADERS,
  sse,
  tempDir,
} from './helpers.js'

let root: string
let dir: string
before(async () => {
  root = await tempDir()
  dir = await project(root, { '.boxlite/link.json': linkJson(1, 'staging') })
})
after(async () => cleanup(root))

test('secrets list reads the flat array served for the selected App', async () => {
  const { agent, pool } = mockApi()
  const name = { name: 'app/mail', updated_at: '2026-01-01' }
  pool.intercept({ method: 'GET', path: '/apps/crm/secrets' }).reply(200, [name])
  const result = await cli(['secrets', 'list'], { cwd: dir, dispatcher: agent })
  assert.equal(result.code, 0, result.stderr)
  assert.match(result.stdout, /app\/mail\s+this App/)
})

test('secret removal explains how to restore the named value through stdin in the selected App', async () => {
  const result = await cli(['--app', 'crm', 'secrets', 'rm', 'app/mail', '--json'], {
    cwd: dir,
    prefix: ['--context', 'my team'],
  })
  assert.equal(result.code, 10)
  assert.equal(
    JSON.parse(result.stderr).error.undo,
    'store it again with `printf %s "$VALUE" | boxlite --context \'my team\' app --app crm secrets set mail`',
  )
})

test('SMTP set and removal acknowledge a successful write with a console auth view', async () => {
  const { agent, pool } = mockApi()
  for (const method of ['PUT', 'DELETE']) {
    const set = method === 'PUT'
    const emailSender = {
      configured: set,
      host: set ? 'mail.example.com' : null,
      port: set ? 587 : null,
      from: set ? 'app@example.com' : null,
      username: null,
      passwordSet: false,
    }
    const view = { status: { emailSender }, users: [], events: [] }
    pool.intercept({ method, path: /^\/apps\/crm\/auth\/email(\?|$)/ }).reply(200, view, { headers: JSON_HEADERS })
  }
  const opts = { cwd: dir, dispatcher: agent }
  const set = await cli(['auth', 'email', 'set', '--host', 'mail.example.com', '--from', 'app@example.com'], opts)
  const rm = await cli(['auth', 'email', 'rm', '--yes'], opts)
  assert.equal(set.code, 0, set.stderr)
  assert.match(set.stdout, /mail\.example\.com:587/)
  assert.equal(rm.code, 0, rm.stderr)
  assert.match(rm.stdout, /removed|cleared/)
})

test('an already routed platform domain does not trigger instructions to configure DNS', async () => {
  const { agent, pool } = mockApi()
  const host = 'shop.apps.example.com'
  const view = { host, env: 'staging', status: 'active', records: [], verified_at: null }
  const path = '/apps/crm/envs/staging/domains'
  pool.intercept({ method: 'POST', path }).reply(201, view)
  pool.intercept({ method: 'POST', path: `${path}/${host}/verify` }).reply(200, view)
  for (const action of ['add', 'verify']) {
    const r = await cli(['domains', action, host], { cwd: dir, dispatcher: agent })
    assert.equal(r.code, 0, r.stderr)
    assert.match(r.stdout, /staging/)
    assert.doesNotMatch(r.stdout, /DNS|CNAME/)
  }
})

test('lifecycle commands target only the selected App, including in the recycle bin', async () => {
  const { pool, agent } = mockApi()
  const opts = { cwd: dir, dispatcher: agent }
  pool
    .intercept({ method: 'POST', path: '/apps', body: JSON.stringify({ name: 'crm' }) })
    .reply(201, { app: { name: 'crm' } })
  pool.intercept({ method: 'DELETE', path: '/apps/crm' }).reply(204)
  pool.intercept({ method: 'POST', path: '/apps/deleted/crm/restore' }).reply(200, { name: 'crm' })
  pool.intercept({ method: 'DELETE', path: '/apps/deleted/crm' }).reply(204)
  for (const flags of [[], ['--permanent']]) {
    const refused = await cli(['delete', ...flags, '--json'], opts)
    assert.equal(refused.code, 10, refused.stderr)
  }
  for (const action of [['create'], ['delete', '--yes'], ['restore'], ['delete', '--permanent', '--yes']]) {
    const r = await cli([...action, '--json'], opts)
    assert.equal(r.code, 0, r.stderr)
  }
  agent.assertNoPendingInterceptors()
  for (const args of [['deleted'], ['organization'], ['permissions'], ['users']]) {
    assert.equal(JSON.parse((await cli([...args, '--json'], opts)).stderr).error.code, 'usage')
  }
})

test('reads address the selected App and environment and forward their REST parameters', async () => {
  const { agent, pool } = mockApi()
  const api = '/apps/crm'
  const env = api + '/envs/staging'
  const cases: [string[], string, unknown][] = [
    [['view'], api + '/view?env=staging', { metrics: { requests: [2] } }],
    [['activity', '--limit', '4'], api + '/activity?limit=4', [{ actor: 'key' }]],
    [['handoff'], api + '/handoff?env=staging', { prompt: 'work on staging' }],
    [['env', 'list'], api + '/envs', [{ name: 'staging' }]],
    [['env', 'list', '--dashboard'], api + '/environments', [{ name: 'staging', lastDeploy: { by: 'release' } }]],
    [['env', 'show'], env, { name: 'staging' }],
    [['probe', '/health'], env + '/probe?path=%2Fhealth', { status: 200 }],
    [['export', '--spec-version', '7'], env + '/spec?version=7', { version: 7 }],
    [['logs', '--box', '--limit', '2'], env + '/logs?box=1&limit=2', { lines: [], cursor: 3 }],
    [['logs', '--dashboard', '--deployment', '4'], api + '/logs?env=staging&deployment=4', [{ source: 'web' }]],
    [['deployment', '4', '--details'], api + '/deployments/4?env=staging', { changeSet: [] }],
    [['db', 'view'], api + '/database?env=staging', { restoreWindowHours: 6 }],
    [
      ['db', 'rows', 'orders', '--search', 'cart', '--offset', '2'],
      api + '/database/rows/orders?env=staging&offset=2&search=cart',
      { total: 3, types: ['text'] },
    ],
    [['db', 'migrations', '--online'], env + '/db/migrations', []],
    [['db', 'applied'], env + '/db/applied', []],
    [['recall', 'owner', '--limit', '1'], api + '/notes?q=owner&limit=1', []],
  ]
  for (const [args, path, response] of cases) {
    pool.intercept({ method: 'GET', path }).reply(200, response as object)
    const r = await cli([...args, '--json'], { cwd: dir, dispatcher: agent })
    assert.equal(r.code, 0, [args.join(' '), r.stderr].join('\n'))
    assert.deepEqual(JSON.parse(r.stdout), response, args.join(' '))
  }
  agent.assertNoPendingInterceptors()
})

test('online config actions edit only the selected environment, without a local manifest', async () => {
  const { pool, agent } = mockApi()
  const cases: [string[], object, string?][] = [
    [['vars', 'set', 'MODE=debug', '--online'], { type: 'setVariable', name: 'MODE', value: 'debug' }],
    [['vars', 'set', 'X=x', 'Y=y', '--online'], { type: 'importVariables', values: { X: 'x', Y: 'y' } }],
    [['vars', 'unset', 'MODE', '--online'], { type: 'removeVariable', name: 'MODE' }],
    [['secrets', 'ref', 'MAIL', 'app/mail', '--online'], { type: 'referenceSecret', name: 'MAIL', from: 'app/mail' }],
    [['secrets', 'add', 'MAIL'], { type: 'addSecret', name: 'MAIL', value: 'mail-credential' }, 'mail-credential\n'],
    [['secrets', 'unref', 'MAIL'], { type: 'removeSecret', name: 'MAIL' }],
  ]
  for (const [args, body, stdin] of cases) {
    pool
      .intercept({ method: 'POST', path: '/apps/crm/actions?env=staging', body: JSON.stringify(body) })
      .reply(200, { environment: 'staging' })
    const r = await cli([...args, '--json'], { cwd: dir, dispatcher: agent, stdin })
    assert.equal(r.code, 0, r.stderr)
    assert.doesNotMatch(r.stdout + r.stderr, /mail-credential/)
  }
  assert.equal((await cli(['vars', 'copy', 'main', '--json'], { cwd: dir, dispatcher: agent })).code, 10)
  pool
    .intercept({ method: 'POST', path: '/apps/crm/variables/copy?env=staging', body: JSON.stringify({ from: 'main' }) })
    .reply(200, {})
  assert.equal((await cli(['vars', 'copy', 'main', '--yes'], { cwd: dir, dispatcher: agent })).code, 0)
  assert.equal(await stat(join(dir, 'boxlite.toml')).catch(() => null), null)
  agent.assertNoPendingInterceptors()
})

test('capture, binary downloads and event replay preserve REST data', async () => {
  const { pool, agent } = mockApi()
  const opts = { cwd: dir, dispatcher: agent }
  pool.intercept({ method: 'POST', path: '/apps/crm/preview?env=staging' }).reply(202, { capturing: true })
  assert.equal((await cli(['preview', '--refresh'], opts)).code, 0)
  const bytes = Buffer.from([0xff, 0xd8, 0x00, 0x83, 0xff, 0xd9])
  pool.intercept({ method: 'GET', path: '/apps/crm/preview?env=staging' }).reply(200, bytes)
  const output = new PassThrough()
  const chunks: Buffer[] = []
  output.on('data', (chunk: Buffer) => chunks.push(chunk))
  const status = await run(['preview', '-o', '-'], {
    cwd: dir,
    env: { BOXLITE_API_KEY: KEY, BOXLITE_API_URL: API },
    dispatcher: agent,
    io: { stdout: output, stderr: new PassThrough(), stdin: new PassThrough(), isTTY: false },
  })
  assert.equal(status, 0)
  assert.deepEqual(Buffer.concat(chunks), bytes)
  for (const [args, path] of [
    [['preview', '-o', 'shot.jpg'], '/apps/crm/preview?env=staging'],
    [['deployment', '3', '--source', 'src.tar.gz'], '/apps/crm/envs/staging/deployments/3/source'],
  ] as const) {
    pool.intercept({ method: 'GET', path }).reply(200, bytes)
    const r = await cli([...args, '--json'], opts)
    assert.equal(r.code, 0, r.stderr)
    assert.deepEqual(await readFile(join(dir, JSON.parse(r.stdout).file)), bytes)
  }
  pool
    .intercept({
      method: 'GET',
      path: '/apps/crm/envs/staging/deployments/3/events',
      headers: { 'last-event-id': '8' },
    })
    .reply(200, sse([{ id: '9', event: 'done', data: { status: 'live' } }]), { headers: SSE_HEADERS })
  const events = await cli(['deployment', '3', '--after', '8', '--json'], opts)
  assert.equal(events.code, 0, events.stderr)
  assert.deepEqual(JSON.parse(events.stdout), { event: 'done', id: '9', data: { status: 'live' } })
})

test('prepared plan and deployment use only the selected environment, without uploading local files', async () => {
  const { pool, agent } = mockApi()
  const manifest = { app: 'crm', environment: 'staging' }
  const body = { kind: 'deploy', manifest, snapshot_id: 'existing', base_version: 7 }
  const env = '/apps/crm/envs/staging'
  const opts = { cwd: dir, dispatcher: agent }
  pool
    .intercept({ method: 'POST', path: env + '/plan', body: JSON.stringify({ manifest }) })
    .reply(200, { stale: false })
  const plan = await cli(['plan', '--request', '-', '--json'], { ...opts, stdin: JSON.stringify({ manifest }) })
  assert.equal(plan.code, 0, plan.stderr)
  pool
    .intercept({
      method: 'POST',
      path: env + '/deployments',
      body: JSON.stringify(body),
      headers: { 'idempotency-key': 'attempt-1' },
    })
    .reply(202, { number: 12 })
  const submit = await cli(['submit', '-', '--idempotency-key', 'attempt-1', '--json'], {
    ...opts,
    stdin: JSON.stringify(body),
  })
  assert.equal(submit.code, 0, submit.stderr)
  assert.equal(JSON.parse(submit.stdout).number, 12)
  const invalid = await cli(['submit', '-', '--json'], {
    ...opts,
    stdin: '{"kind":"rollback","with_database":true,"manifest":{}}',
  })
  assert.equal(JSON.parse(invalid.stderr).error.code, 'usage')
  const apply = { kind: 'apply', manifest, base_version: 7 }
  const refused = await cli(['submit', '-'], { ...opts, stdin: JSON.stringify(apply) })
  assert.equal(refused.code, 10, refused.stderr)
  pool.intercept({ method: 'POST', path: env + '/deployments', body: JSON.stringify(apply) }).reply(202, { number: 13 })
  assert.equal((await cli(['submit', '-', '--yes'], { ...opts, stdin: JSON.stringify(apply) })).code, 0)
  agent.assertNoPendingInterceptors()
})

test('OAuth provider commands submit the App client settings and show only the named method', async () => {
  const { pool, agent } = mockApi()
  const path = '/apps/crm/auth/methods/github?env=staging'
  const shared = { provider: 'github', keys: 'shared', clientId: null }
  const own = { provider: 'github', keys: 'own', clientId: 'my-client' }
  const view = (method: typeof shared | typeof own) => ({
    status: { methods: [method, { provider: 'google', keys: 'shared' }] },
    users: [{ email: 'visitor@example.test' }],
  })
  pool.intercept({ method: 'GET', path: '/apps/crm/auth?env=staging' }).reply(200, view(shared))
  pool
    .intercept({
      method: 'PUT',
      path,
      body: JSON.stringify({ keys: 'own', clientId: own.clientId, clientSecret: 'my-secret' }),
    })
    .reply(200, view(own))
  pool.intercept({ method: 'PUT', path, body: '{"keys":"shared"}' }).reply(200, view(shared))
  for (const [args, expected] of [
    [[], shared],
    [['--client-id', 'my-client', '--secret-stdin'], own],
    [['--shared'], shared],
  ] as const) {
    const r = await cli(['auth', 'provider', 'github', ...args, '--json'], {
      cwd: dir,
      dispatcher: agent,
      stdin: 'my-secret\n',
    })
    assert.equal(r.code, 0, r.stderr)
    assert.deepEqual(JSON.parse(r.stdout), expected)
    assert.doesNotMatch(r.stdout + r.stderr, /my-secret|visitor@example/)
  }
  agent.assertNoPendingInterceptors()
})

test('upload sessions stream source bytes and their completed snapshot can be deployed without a second upload', async () => {
  const { pool, agent } = mockApi()
  const src = 'export default 42'
  const sha = createHash('sha256').update(src).digest('hex')
  const file = { path: 'server.js', size: Buffer.byteLength(src), mode: 0o644, sha256: sha }
  const uploads = '/apps/crm/uploads'
  const opts = { cwd: dir, dispatcher: agent }
  pool
    .intercept({ method: 'POST', path: uploads, body: JSON.stringify({ manifest: [file] }) })
    .reply(200, { upload_id: 'session', missing: [sha] })
  const start = await cli(['upload', 'start', '--manifest', '-', '--json'], {
    ...opts,
    stdin: JSON.stringify([file]),
  })
  assert.equal(start.code, 0, start.stderr)
  const { upload_id, missing } = JSON.parse(start.stdout)
  const blob = `${uploads}/${upload_id}/files/${sha}`
  pool.intercept({ method: 'PUT', path: blob }).reply(200, async (request) => {
    const bytes = Buffer.from(await new Response(request.body as BodyInit).arrayBuffer())
    return { sha256: createHash('sha256').update(bytes).digest('hex'), bytes: bytes.length, deduped: false }
  })
  const put = await cli(['upload', 'put', upload_id, missing[0], '-', '--json'], { ...opts, stdin: src })
  assert.equal(put.code, 0, put.stderr)
  assert.deepEqual(JSON.parse(put.stdout), { sha256: sha, bytes: file.size, deduped: false })
  pool
    .intercept({ method: 'POST', path: `${uploads}/${upload_id}/complete` })
    .reply(200, { snapshot_id: 'snapshot', files: 1, bytes: file.size })
  const complete = await cli(['upload', 'complete', upload_id, '--json'], opts)
  assert.equal(complete.code, 0, complete.stderr)
  const { snapshot_id } = JSON.parse(complete.stdout)
  const cwd = await project(root, {
    'boxlite.toml': BASE_TOML,
    '.boxlite/link.json': linkJson(1, 'staging'),
    'package-lock.json': '{}',
  })
  pool
    .intercept({
      method: 'POST',
      path: '/apps/crm/envs/staging/deployments',
      headers: { 'idempotency-key': 'build-5' },
      body: (raw: string) => {
        const request = JSON.parse(raw)
        return request.kind === 'deploy' && request.snapshot_id === 'snapshot' && request.base_version === 7
      },
    })
    .reply(202, { number: 5, status: 'queued' })
  const deploy = await cli(
    ['deploy', '--snapshot', snapshot_id, '--base-version', '7', '--idempotency-key', 'build-5', '--detach', '--json'],
    { cwd, dispatcher: agent },
  )
  assert.equal(deploy.code, 0, deploy.stderr)
  assert.equal(JSON.parse(deploy.stdout).number, 5)
  pool.intercept({ method: 'PUT', path: blob }).reply(429, { error: { code: 'rate_limited', message: 'busy' } })
  const limited = await cli(['upload', 'put', upload_id, sha, '-', '--json'], { ...opts, stdin: src })
  assert.equal(JSON.parse(limited.stderr).error.code, 'rate_limited')
  agent.assertNoPendingInterceptors()
})

test('environment sleep and development credentials are scoped to the selected environment', async () => {
  const { pool, agent } = mockApi()
  pool.intercept({ method: 'POST', path: '/apps/crm/sleep?env=staging' }).reply(200, { status: 'asleep' })
  const opts = { cwd: dir, dispatcher: agent }
  const sleep = await cli(['sleep', '--json'], opts)
  assert.equal(sleep.code, 0, sleep.stderr)
  assert.equal(JSON.parse(sleep.stdout).status, 'asleep')
  const payload = { env: { SERVICE_TOKEN: 'app-private-credential' }, database: { name: 'staging' } }
  const args = ['env', 'dev-config', '-o']
  const stdout = await cli([...args, '-', '--json'], opts)
  assert.equal(JSON.parse(stdout.stderr).error.code, 'usage')
  pool.intercept({ method: 'GET', path: '/apps/crm/envs/staging/dev-env' }).reply(200, payload)
  const result = await cli([...args, 'vars.json', '--json'], opts)
  assert.equal(result.code, 0, result.stderr)
  assert.doesNotMatch(result.stdout + result.stderr, /app-private-credential/)
  const saved = join(dir, JSON.parse(result.stdout).file)
  assert.equal((await stat(saved)).mode & 0o777, 0o600)
  assert.deepEqual(JSON.parse(await readFile(saved, 'utf8')), payload)
})

test('an App named deleted resolves to its own ID, and clone rejects a conflicting project link', async () => {
  const { pool, agent } = mockApi()
  const cwd = await project(root, {})
  pool.intercept({ method: 'GET', path: '/apps/deleted/view?env=main' }).reply(200, { appId: 'app_123' })
  pool.intercept({ method: 'GET', path: '/apps/app_123' }).reply(200, { name: 'deleted', envs: [] })
  const status = await cli(['--app', 'deleted', 'status', '--json'], { cwd, dispatcher: agent })
  assert.equal(status.code, 0, status.stderr)
  assert.equal(JSON.parse(status.stdout).name, 'deleted')
  const clone = await cli(['clone', 'another', '--json'], { cwd: dir, dispatcher: agent })
  assert.equal(JSON.parse(clone.stderr).error.code, 'invalid_link')
  pool
    .intercept({ method: 'DELETE', path: '/apps/crm' })
    .reply(404, { error: { code: 'not_found_app', message: 'App not found' } })
  const missing = await cli(['delete', '--yes', '--json'], { cwd: dir, dispatcher: agent })
  assert.equal(JSON.parse(missing.stderr).error.code, 'not_found_app')
  assert.equal(missing.stdout, '')
  agent.assertNoPendingInterceptors()
})
