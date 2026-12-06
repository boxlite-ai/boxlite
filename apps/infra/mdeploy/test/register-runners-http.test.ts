// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import test, { type TestContext } from 'node:test'

const challenge = 'Bearer error="invalid_token" error_description="The access token could not be verified"'
const denied = () => new Response('private response', {
  status: 401,
  headers: { 'www-authenticate': challenge, 'content-type': 'text/html; charset=UTF-8' },
})

async function run(t: TestContext, replies: (Response | Error)[], cloud = 'gcp', latency = 0) {
  const env = { API_URL: 'https://example.invalid', ADMIN_API_KEY: 'private-admin', REGION_ID: 'us',
    RUNNERS: JSON.stringify([{ name: 'runner-2', apiKey: 'private-runner' }]), REGISTRATION_CLOUD: cloud }
  const previous = { ...process.env }
  Object.assign(process.env, env)
  t.after(() => {
    for (const key of Object.keys(env)) {
      if (previous[key] === undefined) delete process.env[key]
      else process.env[key] = previous[key]
    }
  })
  let now = 0
  const posts: number[] = []
  const messages: string[] = []
  t.mock.method(performance, 'now', () => now)
  t.mock.method(globalThis, 'setTimeout', (resolve: () => void, ms: number) => { now += ms; resolve() })
  for (const method of ['warn', 'log'] as const) t.mock.method(console, method, (s: string) => messages.push(s))
  t.mock.method(globalThis, 'fetch', async (url: string, options: RequestInit) => {
    if (url.endsWith('/api/health')) return new Response(null, { status: 200 })
    assert.equal(options.method, 'POST')
    posts.push(now)
    assert.ok(posts.length < 100, 'retry loop must terminate')
    now += latency
    const reply = replies[Math.min(posts.length - 1, replies.length - 1)]
    if (reply instanceof Error) throw reply
    return reply
  })
  const url = new URL('../src/register-runners.ts', import.meta.url)
  url.searchParams.set('case', t.name)
  const error = await import(url.href).then(() => '', (e: Error) => String(e))
  assert.doesNotMatch([...messages, error].join(' '), /private-|private response/)
  return { posts, now, error, messages }
}

test('GCP invocation challenge retries the registration until created', async t => {
  const result = await run(t, [denied(), new Response(null, { status: 201 })])
  assert.equal(result.error, '')
  assert.deepEqual(result.posts, [0, 5000])
})

test('persistent invocation denials exhaust the five-minute deadline including request time', async t => {
  const result = await run(t, [denied()], 'gcp', 1000)
  assert.match(result.error, /401.*deadline/)
  assert.deepEqual(result.posts.slice(0, 4), [0, 6000, 17000, 38000])
  assert.ok(result.posts.at(-1)! >= 228000)
  assert.ok(result.posts.at(-1)! < 300000)
  assert.equal(result.now, 300000)
  assert.match(result.messages.join(' '), /runner-2 attempt 1 got invocation 401/)
})

for (const [name, cloud, response] of [
  ['application 401', 'gcp', Response.json({}, { status: 401, headers: { 'www-authenticate': challenge } })],
  ['unknown 401', 'gcp', new Response(null, { status: 401 })],
  ['generic challenge', 'gcp', new Response(null, { status: 401,
    headers: { 'www-authenticate': 'Bearer error="invalid_token"', 'content-type': 'text/html' } })],
  ['unidentified HTML denial', 'gcp', new Response(null, { status: 401, headers: { 'content-type': 'text/html' } })],
  ['redirected challenge', 'gcp', Object.defineProperty(denied(), 'redirected', { value: true }) as Response],
  ['AWS denial', 'aws', denied()],
  ['forbidden', 'gcp', new Response(null, { status: 403, headers: denied().headers })],
  ['created', 'gcp', new Response(null, { status: 201 })],
  ['already registered', 'gcp', new Response(null, { status: 409 })],
] as const) {
  test(name, async t => {
    const result = await run(t, [response], cloud)
    assert.deepEqual(result.posts, [0])
    if ([201, 409].includes(response.status)) assert.equal(result.error, '')
    else assert.match(result.error, new RegExp(String(response.status)))
  })
}

test('network, 429 and server errors retain their shared four-attempt budget', async t => {
  const result = await run(t, [new Error('private-network'), new Response(null, { status: 429 }), new Response(null, { status: 502 })])
  assert.deepEqual(result.posts, [0, 2000, 6000, 12000])
  assert.match(result.error, /502/)
})

test('an application denial stops even after a recognized invocation denial', async t => {
  const result = await run(t, [denied(), Response.json({}, { status: 401 })])
  assert.deepEqual(result.posts, [0, 5000])
  assert.match(result.error, /failed \(401\)/)
})
