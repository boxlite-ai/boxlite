// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { after, before, test } from 'node:test'
import { chromium, type Browser } from 'playwright-core'
import targets from '../targets.json' with { type: 'json' }
import { verifyHostedLogin } from './hosted-login.js'
import { pageTemplate } from '../page-template.js'
import { FileBrandingSource } from '../universal-login.js'

const read = (path: string) => readFileSync(join(import.meta.dirname, '../../../..', path), 'utf8')
let browser: Browser
before(async () => {
  browser = await chromium.launch({
    executablePath: chromium.executablePath(),
    args: ['--host-resolver-rules=MAP * ~NOTFOUND'],
  })
})
after(() => browser.close())

const dev = {
  STAGE: 'dev',
  AUTH0_BRANDING_TEST_EMAIL: 'fixture@example.test',
  AUTH0_BRANDING_TEST_PASSWORD: 'fake-password',
}

async function exercise(env: NodeJS.ProcessEnv, fault = '', error?: string) {
  const stage = env.STAGE === 'prod' ? 'prod' : 'dev'
  const { stackOrigin, publicOidcIssuer, apiOrigin } = targets[stage]
  const issuer = new URL(publicOidcIssuer).origin
  const login = '/u/login/identifier'
  const password = '/u/login/password'
  const signup = '/u/signup/identifier'
  const page = await browser.newPage({ serviceWorkers: 'block' })
  page.setDefaultTimeout(1800)
  const posts: string[] = []
  const pauses: number[] = []
  let sessions = 0
  const session = `<script>
    history.replaceState({}, '', '/dashboard/images')
    sessionStorage.setItem('signed-in', 'yes')
    fetch('${apiOrigin}/users/me').then(() => document.querySelector('header').hidden=false)
  </script><header aria-label="Application navigation" hidden>Console</header>`
  const { theme } = await new FileBrandingSource().load(stage)
  const prompt = (path: string) => {
    const title =
      path === signup ? 'Create your BoxLite account' : path === login ? 'Sign in to BoxLite' : 'Enter your password'
    const button = path === password ? 'Sign in' : 'Continue with email'
    const override = fault === 'form' && path === password ? 'formaction="https://other.test/"' : ''
    const head = `<style>
      @font-face{font-family:Scout;src:url(${stackOrigin}/auth0/manrope-8c2def02.woff2)}
      body{font-family:Scout;background:#081725}main{background:#112739}
      ${fault === 'overflow' ? 'form{min-width:400px}' : ''}
      button{background:${fault === 'color' ? 'white' : '#98E2FC'};color:#062033;border-radius:8px}
    </style>`
    const logo = stage === 'dev' ? `<img src="${stackOrigin}/auth0/scout-774b20cf.png" height="48">` : ''
    const widget = `<main>${logo}
    <h1>${title}</h1><form method="post" action="${path}">
      <button name="action" value="default" aria-hidden="true" tabindex="-1" style="opacity:0">${button}</button>
      <input name="${path === password ? 'password' : 'username'}" type="${path === password ? 'password' : 'text'}">
      <button name="action" value="default" ${override}>${button}</button></form>
    <a href="${signup}">Create an account</a><a href="${login}">Sign in</a></main>`
    if (stage === 'prod' && fault !== 'missing page') {
      const template = pageTemplate(theme).replace('{%- auth0:head -%}', head).replace('{%- auth0:widget -%}', widget)
      if (fault === 'stale' || (fault === 'propagating' && !pauses.length))
        return template.replace(/BoxLite [a-f0-9]{64}/, 'BoxLite ' + '0'.repeat(64))
      return template
    }
    return '<!doctype html>' + head + widget
  }
  try {
    await page.route('**/*', async (route) => {
      const request = route.request()
      const { origin, pathname } = new URL(request.url())
      const html = (body: string) => route.fulfill({ contentType: 'text/html', body })
      const redirect = (url: string) => html(`<script>location.replace('${url}')</script>`)
      if (request.method() === 'POST') {
        posts.push(origin + pathname)
        const fields = new URLSearchParams(request.postData() ?? '')
        if (pathname === login && fields.get('username') === dev.AUTH0_BRANDING_TEST_EMAIL)
          return redirect((fault === 'issuer' ? 'https://other.test' : issuer) + password)
        if (pathname === password && fields.get('password') === dev.AUTH0_BRANDING_TEST_PASSWORD)
          return redirect(`${stackOrigin}/?state=${fault === 'callback' ? 'other' : 'expected'}&code=fixture-code`)
      }
      if (origin === stackOrigin && pathname === '/dashboard/images')
        return html(`<button onclick="location.href='${issuer}/authorize?state=expected&redirect_uri=${stackOrigin}'">Continue to BoxLite</button>
          <script>if(sessionStorage.getItem('signed-in')) document.body.innerHTML='<header aria-label="Application navigation">Console</header>'</script>
          <script>if(sessionStorage.getItem('signed-in'))fetch('${apiOrigin}/users/me')</script>`)
      if (origin === issuer && pathname === '/authorize') return redirect(issuer + login)
      if ([login, password, signup].includes(pathname)) return html(prompt(pathname))
      if (origin === stackOrigin && pathname === '/') return html(session)
      if (origin === apiOrigin && pathname === '/users/me') {
        sessions++
        return route.fulfill({
          headers: { 'access-control-allow-origin': stackOrigin },
          json: {
            id: fault === 'reload' && sessions > 1 ? 'changed' : 'fixture',
            email: fault === 'identity' ? 'wrong@example.test' : dev.AUTH0_BRANDING_TEST_EMAIL,
          },
        })
      }
      if (origin === stackOrigin && ['/auth0/scout-774b20cf.png', '/auth0/manrope-8c2def02.woff2'].includes(pathname))
        return route.fulfill({
          headers: { 'access-control-allow-origin': issuer },
          body: readFileSync(join(import.meta.dirname, '../../../dashboard/public', pathname)),
          contentType: pathname.endsWith('.png') ? 'image/png' : 'font/woff2',
        })
      return route.abort()
    })
    const result = verifyHostedLogin(page, env, read, async (ms: number) => {
      pauses.push(ms)
    })
    if (error) await assert.rejects(result, { message: 'Hosted login failed at ' + error })
    else await result
    if (fault === 'propagating') assert.equal(pauses.length, 1)
    return { posts, sessions }
  } finally {
    await page.close()
  }
}

test('dev signs in with the selected account and checks its identity again after reload', async () => {
  const issuer = targets.dev.publicOidcIssuer
  assert.deepEqual(await exercise(dev), {
    posts: [issuer + 'u/login/identifier', issuer + 'u/login/password'],
    sessions: 2,
  })
})
test('production checks both public prompts without credentials or submissions', async () => {
  assert.deepEqual(await exercise({ STAGE: 'prod' }), { posts: [], sessions: 0 })
  assert.deepEqual((await exercise({ STAGE: 'prod' }, 'missing page', 'hosted sign-in')).posts, [])
  assert.deepEqual((await exercise({ STAGE: 'prod' }, 'overflow', 'hosted sign-in')).posts, [])
  assert.deepEqual((await exercise({ STAGE: 'prod' }, 'stale', 'hosted sign-in')).posts, [])
  assert.deepEqual((await exercise({ STAGE: 'prod' }, 'propagating')).posts, [])
  assert.deepEqual(await exercise({ ...dev, STAGE: 'prod' }, '', 'configuration'), { posts: [], sessions: 0 })
})
test('missing dev credentials and unexpected hosted colors fail before submission', async () => {
  assert.deepEqual((await exercise({ STAGE: 'dev' }, '', 'configuration')).posts, [])
  assert.deepEqual((await exercise(dev, 'color', 'hosted sign-in')).posts, [])
})
for (const fault of ['issuer', 'form']) {
  test('never sends a password to a different ' + fault, async () => {
    const { posts } = await exercise(dev, fault, 'password submission and callback')
    assert.deepEqual(posts, [targets.dev.publicOidcIssuer + 'u/login/identifier'])
  })
}
for (const fault of ['callback', 'identity', 'reload']) {
  test('rejects a mismatched ' + fault + ' without disclosing browser details', async () => {
    await exercise(dev, fault, fault === 'reload' ? 'session restoration' : 'password submission and callback')
  })
}
