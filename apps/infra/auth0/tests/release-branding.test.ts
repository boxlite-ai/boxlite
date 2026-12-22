// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import test from 'node:test'

import { formStyles, syncBranding } from '../release-branding.js'
import { FileBrandingSource, prepareTheme, type JsonObject } from '../universal-login.js'
import targets from '../targets.json' with { type: 'json' }

const root = join(import.meta.dirname, '../../../..')
const read = (path: string) => readFileSync(join(root, path), 'utf8')
const themePath = '/api/v2/branding/themes/default'
const verifyPath = '/api/v2/forms/ap_verify'
const linkPath = '/api/v2/forms/ap_link'

function tenant(stage: 'dev' | 'prod' = 'dev') {
  const target = targets[stage]
  const env = {
    STAGE: stage,
    AUTH0_BRANDING_CLIENT_ID: 'test-client',
    AUTH0_BRANDING_CLIENT_SECRET: 'test-secret',
    AUTH0_VERIFICATION_FORM_ID: 'ap_verify',
    AUTH0_LINK_FORM_ID: 'ap_link',
  }
  const resources: Record<string, JsonObject> = {
    [themePath]: { themeId: 'thm_1', displayName: 'boxlite-console' },
    [verifyPath]: { id: 'ap_verify', name: 'BoxLite email verification', nodes: [{ id: 'verify' }] },
    [linkPath]: { id: 'ap_link', name: 'BoxLite account link' },
  }
  const writes: { path: string; patch: JsonObject }[] = []
  const faults = { badAsset: false, wrongIssuer: false, drift: false, ignore: '', fail: '' }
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
    if (init.method === 'PATCH') {
      const patch = JSON.parse(String(init.body))
      writes.push({ path: url.pathname, patch })
      const key = url.pathname === '/api/v2/branding/themes/thm_1' ? themePath : url.pathname
      if (key === faults.fail) return new Response('untrusted body', { status: 403 })
      if (key !== faults.ignore) Object.assign(resources[key], patch)
      return new Response(null, { status: 204 })
    }
    const response = Response.json(resources[url.pathname])
    if (faults.drift && url.pathname === themePath) resources[themePath].colors = {}
    return response
  }
  return {
    env,
    resources,
    writes,
    faults,
    run: (apply = true, source = read) => syncBranding(env, source, http, apply),
  }
}

test('the deployed theme and both Form styles use the release palette and public assets', async () => {
  for (const stage of ['dev', 'prod'] as const) {
    const { run, writes, resources } = tenant(stage)
    await run(false)
    assert.equal(writes.length, 0)
    await run()
    const { theme } = await new FileBrandingSource().load(stage)
    assert.deepEqual(
      writes.map((w) => w.path),
      ['/api/v2/branding/themes/thm_1', verifyPath, linkPath],
    )
    assert.deepEqual(writes[0].patch, theme)
    const colors = theme.colors as JsonObject
    assert.equal(colors.widget_background, '#112739')
    assert.equal(colors.primary_button, '#98E2FC')
    assert.equal(colors.links_focused_components, '#89DAFA')
    assert.equal((theme.page_background as JsonObject).background_color, '#081725')
    const css = String((resources[linkPath].style as JsonObject).css)
    assert.ok(css.includes(targets[stage].stackOrigin + '/auth0/manrope-8c2def02.woff2'))
    assert.ok(css.includes(String(colors.primary_button)) && !css.includes('var(--bl-'))
    for (const { patch } of writes.slice(1)) assert.deepEqual(patch, { style: { css } })
    await run()
    assert.equal(writes.length, 3)
    await run(true, (path) => read(path).replace('195.6 94.34% 79.216%', '120 100% 50%'))
    assert.equal((writes[3].patch.colors as JsonObject).primary_button, '#00FF00')
    assert.match(String((writes[4].patch.style as JsonObject).css), /#00FF00/)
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

test('preflight failures across all three resources make no changes', async () => {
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

test('unverified writes stop the release, and replay skips already verified resources', async () => {
  for (const failure of ['ignore', 'fail'] as const) {
    const { run, faults, writes } = tenant()
    faults[failure] = verifyPath
    await assert.rejects(run(), failure === 'ignore' ? /readback mismatch/ : /HTTP 403/)
    assert.equal(writes.length, 2)
    faults[failure] = ''
    await run()
    assert.deepEqual(
      writes.slice(2).map((w) => w.path),
      [verifyPath, linkPath],
    )
  }
})
