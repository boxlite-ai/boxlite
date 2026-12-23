// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import test from 'node:test'

import { checkAssets, syncBranding } from '../sync-branding.js'
import { formStyles } from '../form-styles.js'
import { pageTemplate } from '../page-template.js'
import { FileBrandingSource, prepareTheme, type JsonObject } from '../universal-login.js'
import targets from '../targets.json' with { type: 'json' }

const root = join(import.meta.dirname, '../../../..')
const read = (path: string) => readFileSync(join(root, path), 'utf8')
const themePath = '/api/v2/branding/themes/default'
const pagePath = '/api/v2/branding/templates/universal-login'
const verifyPath = '/api/v2/forms/ap_verify'
const linkPath = '/api/v2/forms/ap_link'

function tenant(stage: 'dev' | 'prod' = 'dev') {
  const target = targets[stage]
  const env = {
    STAGE: stage,
    GITHUB_RUN_ID: '187',
    GITHUB_RUN_ATTEMPT: '1',
    GITHUB_SHA: 'a'.repeat(40),
    GITHUB_REF: 'refs/heads/main',
    VERIFIED_DEV_SHA: 'a'.repeat(40),
    AUTH0_BRANDING_TEST_EMAIL: stage === 'dev' ? 'test@example.test' : '',
    AUTH0_BRANDING_TEST_PASSWORD: stage === 'dev' ? 'example-only' : '',
    AUTH0_BRANDING_CLIENT_ID: 'test-client',
    AUTH0_BRANDING_CLIENT_SECRET: 'test-secret',
    AUTH0_VERIFICATION_FORM_ID: 'ap_verify',
    AUTH0_LINK_FORM_ID: 'ap_link',
  }
  const raw = JSON.parse(read('apps/infra/auth0/branding/theme.json'))
  const previous = prepareTheme(
    raw,
    { ...target, stage },
    read('apps/dashboard/src/index.css') + '\n.dark { --primary: #7DD3FC; }',
  )
  previous.widget = { ...(previous.widget as JsonObject), logo_height: 53 }
  const resources: Record<string, JsonObject> = {
    [themePath]: { ...previous, themeId: 'thm_1', extra: true },
    [verifyPath]: { id: 'ap_verify', name: 'BoxLite email verification', nodes: [{ id: 'verify' }] },
    [linkPath]: { id: 'ap_link', name: 'BoxLite account link' },
  }
  if (stage === 'prod') resources[pagePath] = { body: pageTemplate(previous), extra: true }
  const documents = new Map<string, string>()
  const markers = new Map<string, string>()
  const archive = {
    read(key: string) {
      return documents.get(key) ?? markers.get(key)
    },
    async create(key: string, data: string) {
      if (faults.archive && key.endsWith('verified.json')) throw new Error('could not save verification')
      const target = key.endsWith('before.json') || key.endsWith('verified.json') ? documents : markers
      if (target.has(key)) throw new Error('immutable archive')
      target.set(key, data)
    },
  }
  const writes: { path: string; patch: JsonObject }[] = []
  const controller = new AbortController()
  const faults = { archive: false, badAsset: false, wrongIssuer: false, drift: false, ignore: '', fail: '', lost: '' }
  const http: typeof fetch = async (input, init) => {
    const url = new URL(String(input))
    assert.equal(init?.redirect, 'error')
    assert.ok(init.signal)
    const authorization = new Headers(init.headers).get('Authorization')
    if (url.origin === target.apiOrigin) {
      assert.equal(authorization, null)
      return Response.json({
        dashboardUrl: target.stackOrigin,
        oidc: { issuer: faults.wrongIssuer ? '' : target.publicOidcIssuer },
      })
    }
    if (url.origin === target.stackOrigin) {
      assert.equal(authorization, null)
      const bytes = readFileSync(join(root, 'apps/dashboard/public', url.pathname))
      return new Response(faults.badAsset ? 'wrong' : bytes, {
        headers: {
          'content-type': url.pathname.endsWith('.png') ? 'image/png' : 'font/woff2',
          'access-control-allow-origin': '*',
        },
      })
    }
    assert.equal(url.hostname, target.auth0TenantDomain)
    if (url.pathname === '/oauth/token') {
      assert.equal(JSON.parse(String(init.body)).audience, `${url.origin}/api/v2/`)
      return Response.json({ access_token: 'access' })
    }
    assert.equal(authorization, 'Bearer access')
    if (url.pathname === pagePath) {
      assert.equal(stage, 'prod')
      assert.ok(init.method === 'GET' || init.method === 'PUT')
    }
    if (init.method === 'PATCH' || init.method === 'PUT') {
      const patch = JSON.parse(String(init.body))
      writes.push({ path: url.pathname, patch })
      const key = url.pathname === '/api/v2/branding/themes/thm_1' ? themePath : url.pathname
      if (key === faults.fail) return new Response('untrusted body', { status: 403 })
      if (key !== faults.ignore) {
        if (key === pagePath) {
          assert.equal(init.method, 'PUT')
          assert.deepEqual(Object.keys(patch), ['template'])
          resources[key] = { body: patch.template }
        } else if (init.method === 'PUT') resources[key] = patch
        else Object.assign(resources[key], patch)
      }
      if (key === faults.lost) {
        faults.lost = ''
        throw new Error('connection lost')
      }
      return new Response(null, { status: 204 })
    }
    if (!resources[url.pathname]) return new Response(null, { status: 404 })
    const response = Response.json(resources[url.pathname])
    if (faults.drift && url.pathname === themePath)
      resources[themePath].widget = { ...(resources[themePath].widget as JsonObject), logo_height: 21 }
    return response
  }
  return {
    env,
    resources,
    writes,
    faults,
    documents,
    markers,
    restore: () =>
      syncBranding(env, http, { archive, restore: true, verify: async () => assert.fail('unexpected browser') }),
    controller,
    http,
    preview: () => syncBranding(env, http),
    run: (
      verify: (env: NodeJS.ProcessEnv, theme: JsonObject, signal?: AbortSignal) => Promise<void> = async () => {},
    ) => syncBranding(env, http, { archive, verify, signal: controller.signal }),
  }
}

const login = '/api/v2/prompts/login-id/custom-text/en'

test('production requires an existing owned page before any branding changes', async () => {
  const { run, preview, resources, documents, writes } = tenant('prod')
  resources[pagePath].body = String(resources[pagePath].body).replace('BoxLite', 'edited')
  await assert.rejects(preview(), /unmanaged Auth0 page/)
  await assert.rejects(run(), /unmanaged Auth0 page/)
  delete resources[pagePath]
  await assert.rejects(preview(), /HTTP 404/)
  await assert.rejects(run(), /HTTP 404/)
  assert.deepEqual(writes, [])
  assert.equal(documents.size, 0)
})

test('the theme, Forms, English prompts and production page follow one trusted checkout', async () => {
  for (const stage of ['dev', 'prod'] as const) {
    const { env, run, preview, writes, resources, documents } = tenant(stage)
    resources[login] = {
      'login-id': { title: 'Earlier', invitationTitle: 'Join this team' },
      another: { greeting: 'Hello' },
    }
    await preview()
    assert.equal(writes.length, 0)
    assert.equal(documents.size, 0)
    await run()
    const { theme, prompts } = await new FileBrandingSource().load(stage)
    assert.deepEqual(
      writes.slice(0, 3).map((w) => w.path),
      ['/api/v2/branding/themes/thm_1', verifyPath, linkPath],
    )
    assert.deepEqual(writes[0].patch, theme)
    const css = String((resources[linkPath].style as JsonObject).css)
    assert.ok(css.includes(String((theme.fonts as JsonObject).font_url)))
    assert.ok(css.includes(String((theme.colors as JsonObject).primary_button)) && !css.includes('var(--bl-'))
    for (const { patch } of writes.slice(1, 3)) assert.deepEqual(patch, { style: { css } })
    assert.deepEqual(
      writes
        .slice(3, 3 + prompts.length)
        .map((w) => w.path)
        .sort(),
      prompts.map((p) => '/api/v2/prompts/' + p.prompt + '/custom-text/en').sort(),
    )
    assert.deepEqual(resources[login], {
      'login-id': {
        ...JSON.parse(read('apps/infra/auth0/branding/prompts/en/login-id.json'))['login-id'],
        invitationTitle: 'Join this team',
      },
      another: { greeting: 'Hello' },
    })
    const snapshot = documents.get('auth0-branding/' + stage + '/187-1/before.json')
    assert.ok(snapshot)
    assert.deepEqual(JSON.parse(snapshot).resources[0].after, theme)
    const verified = documents.get('auth0-branding/' + stage + '/187-1/verified.json')
    assert.ok(verified)
    assert.equal(JSON.parse(verified).revision.sha, env.GITHUB_SHA)
    if (stage === 'prod') {
      const patch = { template: pageTemplate(theme) }
      assert.deepEqual(writes.at(-1), { path: pagePath, patch })
      assert.deepEqual(JSON.parse(verified).resources.at(-1), {
        path: pagePath,
        value: patch,
      })
    }
    for (const value of documents.values()) assert.doesNotMatch(value, /test-secret|nodes|test-client|Bearer/)
    await assert.rejects(run(), /immutable archive/)
    env.GITHUB_RUN_ATTEMPT = '2'
    await run()
    assert.equal(writes.length, 3 + prompts.length + Number(stage === 'prod'))
    assert.equal(documents.size, 4)
  }
})

test('unsupported dashboard colors and oversized Form CSS fail before deployment', async () => {
  const { theme, target } = await new FileBrandingSource().load('dev')
  const raw = JSON.parse(read('apps/infra/auth0/branding/theme.json'))
  for (const css of ['', '.dark { --card: blue; }', '.dark { --card: 120 110% 30%; }']) {
    assert.throws(() => prepareTheme(raw, target, css), /Console/)
  }
  assert.throws(() => formStyles(theme, 'a'.repeat(5000)), /invalid Auth0 Form CSS/)
  assert.throws(() => formStyles(theme, 'var(--bl-unknown)'), /invalid Form color/)
})

test('preflight failures make no changes', async () => {
  for (const change of [
    (t: ReturnType<typeof tenant>) => (t.faults.badAsset = true),
    (t: ReturnType<typeof tenant>) => (t.faults.wrongIssuer = true),
    (t: ReturnType<typeof tenant>) => (t.faults.drift = true),
    (t: ReturnType<typeof tenant>) => (t.env.AUTH0_LINK_FORM_ID = '../users'),
    (t: ReturnType<typeof tenant>) => (t.env.AUTH0_BRANDING_CLIENT_SECRET = ''),
    (t: ReturnType<typeof tenant>) => (t.resources[themePath].displayName = 'Other'),
    (t: ReturnType<typeof tenant>) => (t.resources[verifyPath].id = 'other'),
    (t: ReturnType<typeof tenant>) => (t.resources[linkPath].style = { css: '/* custom */' }),
  ]) {
    const t = tenant()
    change(t)
    await assert.rejects(t.run(), /digest mismatch|issuer|state changed|resource ID|credentials|unexpected|unmanaged/)
    assert.deepEqual(t.writes, [])
  }
})

for (const stage of ['dev', 'prod'] as const) {
  test(`${stage} recovers from partial writes, rejected writes and lost responses`, async () => {
    for (const failure of ['ignore', 'fail', 'lost'] as const) {
      const { run, resources, documents, faults } = tenant(stage)
      const original = structuredClone(resources[themePath])
      const page = resources[pagePath]?.body
      faults[failure] = stage === 'prod' ? pagePath : login
      await assert.rejects(run(), /readback mismatch|HTTP 403|connection lost/)
      assert.deepEqual(resources[themePath], original)
      assert.deepEqual(resources[linkPath].style, { css: '' })
      assert.deepEqual(resources[verifyPath].nodes, [{ id: 'verify' }])
      assert.deepEqual(resources[login] ?? {}, {})
      assert.equal(resources[pagePath]?.body, page)
      assert.equal(documents.size, 1)
    }
  })

  test(`${stage} restores the exact old revision after a failed hosted check and retries safely`, async () => {
    const { run, resources, writes, documents } = tenant(stage)
    const original = structuredClone(resources[themePath])
    const page = resources[pagePath]?.body
    await assert.rejects(
      run(async () => {
        throw new Error('hosted failure')
      }),
      /hosted failure/,
    )
    assert.deepEqual(resources[themePath], original)
    assert.deepEqual(resources[login], {})
    assert.equal(resources[pagePath]?.body, page)
    const count = writes.length
    await assert.rejects(run(), /immutable archive/)
    assert.equal(writes.length, count)
    assert.equal(documents.size, 1)
  })
}

test('ownership requires the digest to match the exact CSS', async () => {
  const { run, resources, env, writes } = tenant()
  await run()
  const count = writes.length
  env.GITHUB_RUN_ATTEMPT = '2'
  const style = resources[linkPath].style as JsonObject
  style.css = String(style.css) + '/* edit */'
  await assert.rejects(run(), /unmanaged CSS/)
  assert.equal(writes.length, count)
})

test('a replaced default theme cannot prevent independent prompt and Form recovery', async () => {
  const { resources, run, writes } = tenant()
  await assert.rejects(
    run(async () => {
      resources[themePath].themeId = 'replacement'
      throw new Error('hosted failure')
    }),
    /recovery for .*themes\/default/,
  )
  assert.deepEqual(resources[login], {})
  assert.deepEqual(resources[verifyPath].style, { css: '' })
  assert.equal(resources[themePath].themeId, 'replacement')
  assert.equal(writes.filter((w) => w.path.includes('themes')).length, 1)
})

test('recovery preserves external template edits and restores other resources', async () => {
  const { run, resources, documents } = tenant('prod')
  await assert.rejects(
    run(async () => {
      resources[pagePath].body = '<html>external change</html>'
    }),
    /recovery for .*templates\/universal-login/,
  )
  assert.equal(resources[pagePath].body, '<html>external change</html>')
  assert.deepEqual(resources[linkPath].style, { css: '' })
  assert.equal(documents.size, 1)
})

test('drift during verification blocks success and does not block independent recovery', async () => {
  const { run, resources, documents } = tenant()
  await assert.rejects(
    run(async () => {
      resources[login] = { 'login-id': { title: 'An external change' } }
    }),
    /recovery for .*login-id/,
  )
  assert.deepEqual(resources[login], { 'login-id': { title: 'An external change' } })
  assert.deepEqual(resources[linkPath].style, { css: '' })
  assert.equal(documents.size, 1)
})

test('cancelling after a write restores only attempted resources in reverse order', async () => {
  const { run, controller, writes, resources, documents } = tenant()
  const original = structuredClone(resources[themePath])
  await assert.rejects(
    run(async (_env, _theme, signal) => {
      assert.equal(signal, controller.signal)
      controller.abort()
    }),
    { name: 'AbortError' },
  )
  const paths = writes.map((w) => w.path)
  assert.deepEqual(paths.slice(paths.length / 2), paths.slice(0, paths.length / 2).reverse())
  assert.deepEqual(resources[themePath], original)
  assert.equal(documents.size, 1)
})

test('a failed verification record rolls back without reading prior snapshots', async () => {
  const { run, resources, documents, faults } = tenant()
  faults.archive = true
  const original = structuredClone(resources[themePath])
  await assert.rejects(run(), /could not save verification/)
  assert.deepEqual(resources[themePath], original)
  assert.equal(documents.size, 1)
})

test('even an unchanged tenant needs a verified login and stable readback', async () => {
  const { run, env, writes, resources, documents } = tenant()
  await run()
  const count = writes.length
  env.GITHUB_RUN_ATTEMPT = '2'
  await assert.rejects(
    run(async () => {
      resources[login] = { 'login-id': { title: 'A later change' } }
    }),
    /state changed during hosted verification/,
  )
  assert.equal(writes.length, count)
  assert.equal(documents.size, 3)
})

test('invalid workflow identity, missing dev proof and unsafe credentials stop before writes', async () => {
  for (const override of [
    { GITHUB_REF: 'refs/heads/feature' },
    { GITHUB_SHA: 'HEAD' },
    { GITHUB_RUN_ATTEMPT: '0' },
    { GITHUB_RUN_ID: '../other' },
    { VERIFIED_DEV_SHA: '' },
    { VERIFIED_DEV_SHA: 'b'.repeat(40) },
    { AUTH0_BRANDING_TEST_EMAIL: 'dev@example.test' },
    { AUTH0_BRANDING_TEST_PASSWORD: 'unexpected' },
    { DEBUG: '*' },
  ]) {
    const { run, env, documents, writes } = tenant('prod')
    Object.assign(env, override)
    await assert.rejects(run(), /identity|dev verification|credentials|debug logging/)
    assert.deepEqual(writes, [])
    assert.equal(documents.size, 0)
  }
  const dev = tenant()
  dev.env.AUTH0_BRANDING_TEST_EMAIL = ''
  await assert.rejects(dev.run(), /credentials/)
  assert.deepEqual(dev.writes, [])
})

test('public asset checks need no client and reject missing assets or unsupported stages', async () => {
  const { http, faults } = tenant()
  await checkAssets('dev', http)
  faults.badAsset = true
  await assert.rejects(checkAssets('dev', http), /digest mismatch/)
  await assert.rejects(checkAssets('stage', http), /invalid branding stage/)
})

test('a failed recovery preserves the original login failure and the conflicting resource', async () => {
  const t = tenant('prod')
  const failure = new Error('hosted check failed')
  await assert.rejects(
    t.run(async () => {
      t.resources[pagePath].body = 'other owner'
      throw failure
    }),
    (error: unknown) => {
      assert.ok(error instanceof AggregateError, 'restore replaced the original error')
      assert.equal(error.errors[0], failure)
      assert.match(error.errors[1].message, /templates\/universal-login/)
      return true
    },
  )
  assert.equal(t.resources[pagePath].body, 'other owner')
  assert.deepEqual(t.resources[verifyPath].style, { css: '' })
})

test('a dry run never exposes tenant identifiers and detects one changed prompt on the same commit', async (t) => {
  const fixture = tenant('prod')
  const messages: string[] = []
  t.mock.method(console, 'log', (value: string) => messages.push(value))
  await fixture.preview()
  assert.doesNotMatch(messages.join('\n'), /ap_verify|ap_link|thm_1|test-secret/)
  assert.equal(fixture.writes.length, 0)
  await fixture.run()
  messages.length = 0
  await fixture.preview()
  assert.equal(messages.filter((message) => message.startsWith('Would update')).length, 0)
  const item = fixture.resources[login]['login-id'] as JsonObject
  item.invitationTitle = 'Keep this invitation'
  item.title = 'Managed drift'
  await fixture.preview()
  assert.equal(messages.filter((message) => message.startsWith('Would update')).length, 1)
  assert.doesNotMatch(messages.join('\n'), /Managed drift|Keep this invitation/)
  fixture.env.GITHUB_RUN_ATTEMPT = '2'
  const count = fixture.writes.length
  await fixture.run()
  assert.deepEqual(
    fixture.writes.slice(count).map((write) => write.path),
    [login],
  )
  assert.equal((fixture.resources[login]['login-id'] as JsonObject).invitationTitle, 'Keep this invitation')
})

test('an obsolete plan cannot write a different live change after approval', async () => {
  const t = tenant('prod')
  Object.assign(t.env, { AUTH0_PLAN_DIGEST: '0'.repeat(64) })
  await assert.rejects(t.run(), /plan changed/)
  assert.deepEqual(t.writes, [])
})

test('recovery restores owned text while keeping new English overrides from the operator', async () => {
  const t = tenant('prod')
  t.resources[login] = { 'login-id': { title: 'Old title' } }
  await assert.rejects(
    t.run(async () => {
      const screen = t.resources[login]['login-id'] as JsonObject
      screen.invitationTitle = 'An operator update'
      throw new Error('verification rejected')
    }),
  )
  assert.deepEqual(t.resources[login], {
    'login-id': { title: 'Old title', invitationTitle: 'An operator update' },
  })
})

test('approval binds the exact targets and managed fields, excluding unrelated prompt text', async () => {
  const t = tenant('prod')
  const plan = await t.preview()
  assert.ok(plan)
  Object.assign(t.env, { AUTH0_PLAN_DIGEST: plan.digest })
  t.resources[themePath].themeId = 'thm_2'
  await assert.rejects(t.run(), /plan changed/)
  assert.deepEqual(t.writes, [])
  t.resources[themePath].themeId = 'thm_1'
  t.resources[login] = { 'login-id': { invitationTitle: 'Private operator override' } }
  assert.equal((await t.preview())?.digest, plan.digest)
  await t.run()
  assert.equal((t.resources[login]['login-id'] as JsonObject).invitationTitle, 'Private operator override')
  for (const value of t.documents.values()) assert.doesNotMatch(value, /Private operator override/)
})

test('cleanup rejects a snapshot from a different revision and never replays a verified run', async () => {
  const t = tenant('prod')
  await t.run()
  const count = t.writes.length
  await t.restore()
  const key = 'auth0-branding/prod/187-1/'
  t.documents.delete(key + 'verified.json')
  t.env.GITHUB_SHA = t.env.VERIFIED_DEV_SHA = 'b'.repeat(40)
  await assert.rejects(t.restore(), /Mismatched branding snapshot/)
  t.env.GITHUB_SHA = t.env.VERIFIED_DEV_SHA = 'a'.repeat(40)
  const snapshot = t.documents.get(key + 'before.json')
  assert.ok(snapshot)
  const doc = JSON.parse(snapshot)
  doc.resources[0].write = '/api/v2/users/not-a-theme'
  t.documents.set(key + 'before.json', JSON.stringify(doc))
  await assert.rejects(t.restore(), /Invalid recovery target/)
  assert.equal(t.writes.length, count)
})
