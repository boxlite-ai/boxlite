import assert from 'node:assert/strict'
import { test } from 'node:test'
import { cleanup, cli, mockApi, tempDir } from './helpers.js'

test('status keeps an unpublished environment URL null when main has a preview', async (t) => {
  const cwd = await tempDir()
  const { agent, pool } = mockApi()
  t.after(() => cleanup(cwd))
  t.after(() => agent.close())
  const mainUrl = 'https://main.apps.example.test'
  pool.intercept({ method: 'GET', path: '/apps/shop' }).reply(200, {
    name: 'shop',
    url: mainUrl,
    envs: [
      { name: 'main', status: 'live', url: mainUrl },
      { name: 'staging', status: 'new', url: null },
    ],
  })
  const result = await cli(['--app', 'shop', 'status', '--env', 'staging', '--json'], {
    mode: 'unified',
    cwd,
    dispatcher: agent,
  })
  assert.equal(result.code, 0, result.stderr)
  const status = JSON.parse(result.stdout)
  assert.equal(status.env, 'staging')
  assert.equal(status.url, null)
  assert.equal(status.envs[0].url, mainUrl)
})

test('env delete lists a URL among the resources it destroys only after publication', async (t) => {
  const cwd = await tempDir()
  const { agent, pool } = mockApi()
  t.after(() => cleanup(cwd))
  t.after(() => agent.close())
  const path = '/apps/shop/envs/staging'
  for (const url of [null, 'https://staging.apps.example.test']) {
    pool.intercept({ method: 'GET', path }).reply(200, { name: 'staging', url })
    pool.intercept({ method: 'GET', path: `${path}/spec` }).reply(200, { volumes: [] })
    const result = await cli(['--app', 'shop', 'env', 'delete', 'staging', '--json'], {
      mode: 'unified',
      cwd,
      dispatcher: agent,
    })
    assert.equal(result.code, 10, result.stderr)
    const expected = ['the deployment history and logs of staging']
    if (url) expected.push(`the URL ${url}`)
    assert.deepEqual(JSON.parse(result.stderr).error.destroys, expected)
  }
})
