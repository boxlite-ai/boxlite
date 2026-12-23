// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { mock } from 'node:test'
import { setTimeout as wait } from 'node:timers/promises'
import { chromium } from 'playwright-core'
import targets from '../targets.json' with { type: 'json' }
import { runHostedLogin } from './hosted-login.ts'
import { FileBrandingSource } from '../universal-login.ts'

// Isolate OS signals from the test runner. Use real Chromium with offline responses.
const controller = new AbortController()
let interrupted
process.once('SIGINT', () => {
  interrupted = performance.now()
  controller.abort()
})
const launch = chromium.launch.bind(chromium)
mock.method(chromium, 'launch', async (options) => {
  const browser = await launch({
    ...options,
    ...(process.env.AUTH0_FIXTURE_CHROME ? {} : { channel: undefined, executablePath: chromium.executablePath() }),
    args: ['--host-resolver-rules=MAP * ~NOTFOUND'],
  })
  const newPage = browser.newPage.bind(browser)
  mock.method(browser, 'newPage', async (settings) => {
    const page = await newPage(settings)
    await page.route('**/*', (route) => {
      const url = new URL(route.request().url())
      const redirect = (url) =>
        route.fulfill({ contentType: 'text/html', body: `<script>location.replace(${JSON.stringify(url)})</script>` })
      if (url.pathname === '/dashboard/images')
        return redirect(targets.prod.publicOidcIssuer + 'authorize?state=a&redirect_uri=' + url.origin)
      if (url.pathname === '/authorize') return redirect(url.origin + '/u/login/identifier')
      return route.fulfill({ contentType: 'text/html', body: '<main>Stale template</main>' })
    })
    const evaluate = page.evaluate.bind(page)
    mock.method(page, 'evaluate', async (...args) => {
      const result = await evaluate(...args)
      setTimeout(() => process.kill(process.pid, 'SIGINT'), 50)
      return result
    })
    return page
  })
  return browser
})

const { theme } = await new FileBrandingSource().load('prod')
await assert.rejects(runHostedLogin({ STAGE: 'prod' }, theme, controller.signal), /hosted sign-in/)
assert.ok(controller.signal.aborted)
assert.ok(performance.now() - interrupted < 5000, 'verification waited out the template retry')
// A browser-owned signal handler can still exit while the caller is recovering.
await wait(1200)
console.log('recovery completed')
