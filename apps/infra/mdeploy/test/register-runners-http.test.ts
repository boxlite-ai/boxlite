// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import test, { type TestContext } from 'node:test'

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

test('GCP retries a registration 401 and accepts the subsequent 201', async t => {
  const denial = Response.json({ message: 'private-diagnostic' }, { status: 401 })
  const result = await run(t, [denial, new Response(null, { status: 201 })])
  assert.equal(result.error, '')
  assert.deepEqual(result.posts, [0, 5000])
})

test('persistent GCP 401s exhaust the five-minute deadline including request time', async t => {
  const result = await run(t, [new Response(null, { status: 401 })], 'gcp', 1000)
  assert.match(result.error, /401.*deadline/)
  assert.deepEqual(result.posts.slice(0, 4), [0, 6000, 17000, 38000])
  assert.ok(result.posts.at(-1)! >= 228000)
  assert.ok(result.posts.at(-1)! < 300000)
  assert.equal(result.now, 300000)
  assert.match(result.messages.join(' '), /runner-2 attempt 1 got 401/)
})

test('AWS rejects a registration 401 immediately', async t => {
  const result = await run(t, [new Response(null, { status: 401 })], 'aws')
  assert.deepEqual(result.posts, [0])
  assert.match(result.error, /401/)
})

test('an already registered runner succeeds on 409', async t => {
  const result = await run(t, [new Response(null, { status: 409 })])
  assert.deepEqual(result.posts, [0])
  assert.equal(result.error, '')
})

test('network, 429 and server errors retain their shared four-attempt budget', async t => {
  const result = await run(t, [new Error('private-network'), new Response(null, { status: 429 }), new Response(null, { status: 502 })])
  assert.deepEqual(result.posts, [0, 2000, 6000, 12000])
  assert.match(result.error, /502/)
})

test('a 403 ends registration even after a retryable GCP 401', async t => {
  const result = await run(t, [new Response(null, { status: 401 }), new Response(null, { status: 403 })])
  assert.deepEqual(result.posts, [0, 5000])
  assert.match(result.error, /403/)
})
