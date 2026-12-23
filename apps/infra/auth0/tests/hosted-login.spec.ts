// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { after, before, test } from 'node:test'
import { chromium, type Browser } from 'playwright-core'
import loginPrompt from '../branding/prompts/en/login-id.json' with { type: 'json' }
import passwordPrompt from '../branding/prompts/en/login-password.json' with { type: 'json' }
import signupPrompt from '../branding/prompts/en/signup-id.json' with { type: 'json' }
import targets from '../targets.json' with { type: 'json' }
import { verifyDevPreview, verifyHostedLogin } from './hosted-login.js'
import { pageTemplate } from '../page-template.js'
import { FileBrandingSource, type JsonObject } from '../universal-login.js'

let browser: Browser
before(async () => {
  browser = await chromium.launch({
    ...(process.env.AUTH0_FIXTURE_CHROME ? { channel: 'chrome' } : { executablePath: chromium.executablePath() }),
    args: ['--host-resolver-rules=MAP * ~NOTFOUND'],
  })
})
after(() => browser.close())

test('SIGINT interrupts a stale template wait without exiting the recovery process', () => {
  const child = spawnSync(process.execPath, ['--import', 'tsx', 'interrupt-login.mjs'], {
    cwd: import.meta.dirname,
    encoding: 'utf8',
    timeout: 15000,
    killSignal: 'SIGKILL',
  })
  assert.equal(child.status, 0, child.error?.message ?? child.stderr)
  assert.match(child.stdout, /recovery completed/)
})

const dev = {
  STAGE: 'dev',
  AUTH0_BRANDING_TEST_EMAIL: 'fixture@example.test',
  AUTH0_BRANDING_TEST_PASSWORD: 'fake-password',
}

async function exercise(env: NodeJS.ProcessEnv | 'preview', fault = '', error?: string) {
  const stage = env !== 'preview' && env.STAGE === 'prod' ? 'prod' : 'dev'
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
  const colors = theme.colors as JsonObject
  const widget = theme.widget as JsonObject
  const font = (theme.fonts as JsonObject).font_url
  const background = (theme.page_background as JsonObject).background_color
  const radius = (theme.borders as JsonObject).button_border_radius
  const signIn = loginPrompt['login-id']
  const signUp = signupPrompt['signup-id']
  const text = (value: string) => value.replaceAll('&', '&amp;').replaceAll('<', '&lt;')
  const prompt = (path: string) => {
    const copy = path === signup ? signUp : path === login ? signIn : passwordPrompt['login-password']
    const title = text(copy.title) + (fault === 'copy' ? ' (stale)' : '')
    const button = fault === 'translated' ? 'Weiter' : text(copy.buttonText)
    const override = fault === 'form' && path === password ? 'formaction="https://other.test/"' : ''
    const head = `<style>
      @font-face{font-family:Scout;src:url(${font})}
      body{font-family:Scout;background:${background}}main{background:${colors.widget_background}}
      ${fault === 'overflow' ? 'form{min-width:400px}' : ''}
      ${fault === 'signup overflow' && path === signup ? '#bl-prompt form{min-width:400px}' : ''}
      ${fault === 'invisible' ? '@media(max-width:320px){#bl-prompt input{opacity:0}}' : ''}
      button{background:${fault === 'color' ? 'transparent' : colors.primary_button};color:${colors.primary_button_label};border-radius:${radius}px}
    </style>`
    const logo = stage === 'dev' ? `<img src="${widget.logo_url}" height="${widget.logo_height}">` : ''
    const markup = `<main><section>${logo}
    <h1>${fault === 'translated' ? 'Konto' : title}</h1><form method="post" action="${path}">
      <button name="action" value="default" aria-hidden="true" tabindex="-1" style="opacity:0">${button}</button>
      <input name="${path === password ? 'password' : path === signup ? 'email' : 'username'}" type="${path === password ? 'password' : 'text'}">
      ${path === login ? '<input type="password" hidden>' : ''}
      <button name="action" value="default" ${override}>${button}</button></form>
    <a href="${fault === 'foreign signup' ? 'https://other.test' : ''}${signup}">${fault === 'translated' ? 'Registrieren' : text(signIn.signupActionLinkText)}</a>
    <a href="${login}">${text(signUp.loginActionLinkText)}</a></section></main>`
    if (stage === 'prod' && fault !== 'missing page') {
      const template = pageTemplate(theme)
        .replace('{%- auth0:head -%}', () => head)
        .replace('{%- auth0:widget -%}', () => markup)
      if (fault === 'stale' || (fault === 'propagating' && !pauses.length))
        return template.replace(/BoxLite [a-f0-9]{64}/, 'BoxLite ' + '0'.repeat(64))
      return template
    }
    return '<!doctype html>' + head + markup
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
        return html(`<header aria-label="Application navigation" hidden>Console</header>
          <script>
          if (sessionStorage.getItem('signed-in')) {
            document.querySelector('header').hidden = false
            fetch('${apiOrigin}/users/me')
          } else {
            const authorize = '${issuer}/authorize?state=expected&redirect_uri=${stackOrigin}'
            if (${fault === 'interstitial'}) {
              const button = document.createElement('button')
              button.textContent = 'Continue to BoxLite'
              button.onclick = () => location.replace(authorize)
              document.body.append(button)
            } else location.replace(authorize)
          }
          </script>`)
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
      if (origin === stackOrigin && [widget.logo_url, font].includes(request.url()))
        return route.fulfill({
          headers: { 'access-control-allow-origin': issuer },
          body: readFileSync(join(import.meta.dirname, '../../../dashboard/public', pathname)),
          contentType: pathname.endsWith('.png') ? 'image/png' : 'font/woff2',
        })
      return route.abort()
    })
    const result =
      env === 'preview'
        ? verifyDevPreview(page)
        : verifyHostedLogin(page, env, theme, async (ms: number) => {
            pauses.push(ms)
          })
    if (error)
      await assert.rejects(result, {
        message: (env === 'preview' ? 'Dev preview' : 'Hosted login') + ' failed at ' + error,
      })
    else await result
    if (fault === 'propagating') assert.equal(pauses.length, 1)
    return { posts, sessions }
  } finally {
    await page.close()
  }
}

test('a fresh Console visit requires a direct redirect without an intermediate sign-in button', async () => {
  assert.deepEqual((await exercise(dev, 'interstitial', 'hosted sign-in')).posts, [])
})

test('dev rejects a prompt that overflows on phones before entering credentials', async () => {
  assert.deepEqual((await exercise(dev, 'overflow', 'hosted sign-in')).posts, [])
})

test('the anonymous preview wraps both live dev forms without depending on their copy or submitting them', async () => {
  assert.deepEqual(await exercise('preview', 'translated'), { posts: [], sessions: 0 })
  assert.deepEqual(await exercise('preview', 'overflow', 'sign-in'), { posts: [], sessions: 0 })
  assert.deepEqual(await exercise('preview', 'invisible', 'sign-in'), { posts: [], sessions: 0 })
  assert.deepEqual(await exercise('preview', 'signup overflow', 'signup'), { posts: [], sessions: 0 })
  assert.deepEqual(await exercise('preview', 'foreign signup', 'signup'), { posts: [], sessions: 0 })
  assert.deepEqual(await exercise('preview', 'interstitial', 'sign-in'), { posts: [], sessions: 0 })
})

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
test('missing dev credentials, unexpected colors and stale copy fail before submission', async () => {
  assert.deepEqual((await exercise({ STAGE: 'dev' }, '', 'configuration')).posts, [])
  assert.deepEqual((await exercise(dev, 'color', 'hosted sign-in')).posts, [])
  assert.deepEqual((await exercise(dev, 'copy', 'hosted sign-in')).posts, [])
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
