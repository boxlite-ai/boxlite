import assert from 'node:assert/strict'
import { after, before, test } from 'node:test'
import { takePlatformConnection } from '../src/context.js'
import { API, cleanup, cli, JSON_HEADERS, mockApi, project, tempDir } from './helpers.js'

let root: string
before(async () => {
  root = await tempDir()
})
after(async () => cleanup(root))

const platform = { base: API, organization: 'secondary', token: 'short-lived-platform-token', oidc: true }
const authorization = `Bearer ${platform.token}`

test('the unified entry consumes the native connection before starting project subprocesses', () => {
  const env = { BOXLITE_APP_PLATFORM_CONNECTION: JSON.stringify(platform), PATH: '/usr/bin' }
  assert.deepEqual(takePlatformConnection(env), platform)
  assert.deepEqual(env, { PATH: '/usr/bin' })
})

test('whoami resolves secondary OIDC membership and omits the API-key suffix', async () => {
  const { agent, pool } = mockApi()
  pool
    .intercept({ path: '/v1/me', headers: { authorization } })
    .reply(200, { sub: 'user-7', path_prefix: 'primary' }, { headers: JSON_HEADERS })
  pool
    .intercept({ path: '/organizations/secondary', headers: { authorization } })
    .reply(200, { id: 'secondary' }, { headers: JSON_HEADERS })
  const result = await cli(['whoami', '--json'], {
    mode: 'unified',
    cwd: await project(root, {}),
    env: {},
    dispatcher: agent,
    platform,
  })
  assert.equal(result.code, 0, result.stderr)
  const me = JSON.parse(result.stdout)
  assert.deepEqual([me.organization_id, me.actor, me.key], ['secondary', 'user-7', null])
  agent.assertNoPendingInterceptors()
})

test('platform credentials stay bound to the linked server and organization', async () => {
  const { agent } = mockApi()
  for (const api_url of ['http://elsewhere.test/api/v1/secondary', API + '/api/v1/primary']) {
    const cwd = await project(root, { '.boxlite/link.json': JSON.stringify({ app: 'crm', env: 'main', api_url }) })
    const result = await cli(['status', '--json'], { mode: 'unified', env: {}, cwd, dispatcher: agent, platform })
    assert.notEqual(result.code, 0)
    assert.equal(JSON.parse(result.stderr).error.code, 'invalid_link')
  }
})

test('OIDC curl uses an environment cookie for the App request and preserves its response redirect', async () => {
  const cwd = await project(root, {
    '.boxlite/link.json': JSON.stringify({ app: 'crm', env: 'main', api_url: API + '/api/v1/secondary' }),
  })
  const { agent, pool } = mockApi()
  const site = 'https://crm.test'
  const env = '/v1/secondary/apps/crm/envs/main'
  pool.intercept({ path: env, headers: { authorization } }).reply(200, { url: site }, { headers: JSON_HEADERS })
  pool
    .intercept({ path: env + '/auth/test-sessions', method: 'POST', headers: { authorization } })
    .reply(
      201,
      { cookie: 'bxl_s=test-user', role: 'owner', user: { email: 'qa@example.com' } },
      { headers: JSON_HEADERS },
    )
  pool
    .intercept({ path: env + '/open-ticket', method: 'POST', headers: { authorization } })
    .reply(201, { url: site + '/.boxlite/open?t=example' }, { headers: JSON_HEADERS })
  const origin = agent.get(site)
  origin
    .intercept({ path: '/.boxlite/open?t=example', headers: (headers) => !('authorization' in headers) })
    .reply(302, '', {
      headers: { 'set-cookie': '__Host-bxl_access=ticket-session; Path=/; Secure; HttpOnly', location: '/' },
    })
  origin
    .intercept({
      path: '/submit',
      method: 'POST',
      body: 'hello',
      headers: (headers) =>
        !('authorization' in headers) && headers.cookie === 'bxl_s=test-user; __Host-bxl_access=ticket-session',
    })
    .reply(307, '', { headers: { location: '/next' } })
  const result = await cli(['curl', '/submit', '-d', 'hello', '--as', 'qa@example.com', '--role', 'owner', '--json'], {
    mode: 'unified',
    env: {},
    cwd,
    platform,
    dispatcher: agent,
  })
  assert.equal(result.code, 0, result.stderr)
  const response = JSON.parse(result.stdout)
  assert.deepEqual([response.status, response.redirect], [307, '/next'])
  agent.assertNoPendingInterceptors()
})

test('doctor reports an expired platform session alongside local project checks', async () => {
  const result = await cli(['doctor', '--json'], {
    cwd: await project(root, {}),
    mode: 'unified',
    env: {},
    platform: { error: 'session expired' },
  })
  assert.equal(result.code, 0, result.stderr)
  const report = JSON.parse(result.stdout)
  assert.equal(report.ok, false)
  assert.ok(report.problems.some((p: { title: string }) => p.title.includes('session expired')))
  assert.ok(report.checks.some((c: { id: string }) => c.id === 'manifest'))
})
