/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'
import { readdir } from 'node:fs/promises'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { chromium } from 'playwright-core'
import { preview } from 'vite'

const bundle = fileURLToPath(new URL('../../../dist/dashboard-production/', import.meta.url))
const issuer = 'https://identity.example.test'
const clientId = 'dashboard-ci'

test('the production dashboard excludes the mock service worker', async () => {
  const files = await readdir(bundle)
  assert.ok(!files.includes('mockServiceWorker.js'), 'Production build contains mockServiceWorker.js')
})

test('the production error page returns to the Console and starts sign-in', async (t) => {
  const server = await preview({
    configFile: false,
    build: { outDir: bundle },
    preview: { host: '127.0.0.1', port: 0 },
  })
  t.after(() => server.close())
  const { origin } = new URL(server.resolvedUrls.local[0])
  const browser = await chromium.launch({ executablePath: chromium.executablePath() })
  t.after(() => browser.close())
  const page = await browser.newPage({ serviceWorkers: 'block' })
  page.setDefaultTimeout(10_000)

  await page.route('**/*', (route) => {
    const url = new URL(route.request().url())
    // Before the API substitutes its address, the compiled placeholder resolves relative to the Console.
    if (url.href === origin + '/%BOXLITE_BASE_API_URL%/config') {
      return route.fulfill({ json: { oidc: { issuer, clientId, audience: 'dashboard' } } })
    }
    if (url.origin === origin) return route.continue()
    if (url.href === issuer + '/.well-known/openid-configuration') {
      return route.fulfill({
        headers: { 'Access-Control-Allow-Origin': origin },
        json: { issuer, authorization_endpoint: issuer + '/authorize' },
      })
    }
    if (url.origin === issuer && url.pathname === '/authorize') return route.fulfill({ body: 'Sign in' })
    return route.abort()
  })

  await page.goto(origin + '/auth-error.html')
  await page.getByRole('heading', { name: 'Sign-in didn’t finish' }).waitFor()
  const back = page.getByRole('link', { name: 'Return to BoxLite' })
  assert.equal(await back.getAttribute('href'), '/')
  await back.click()
  await page.waitForURL((url) => url.origin === issuer && url.pathname === '/authorize')
  const { searchParams } = new URL(page.url())
  assert.equal(searchParams.get('client_id'), clientId)
  assert.equal(searchParams.get('redirect_uri'), origin)
})

test('recovers when a startup script fails before the dashboard mounts', async (t) => {
  const server = await preview({
    configFile: false,
    build: { outDir: bundle },
    preview: { host: '127.0.0.1', port: 0 },
  })
  t.after(() => server.close())
  const browser = await chromium.launch({ executablePath: chromium.executablePath() })
  t.after(() => browser.close())
  const { origin } = new URL(server.resolvedUrls.local[0])
  for (const chunk of ['bootstrap', 'entry', 'main']) {
    await t.test(chunk, async () => {
      const page = await browser.newPage({ serviceWorkers: 'block' })
      try {
        let blocked = false
        await page.route('**/*', (route) => {
          const url = new URL(route.request().url())
          if (url.origin !== origin) return route.abort()
          if (url.pathname.endsWith('/config')) return route.fulfill({ json: null })
          if (url.pathname.startsWith('/assets/' + chunk + '-') && url.pathname.endsWith('.js')) {
            blocked = true
            return route.abort()
          }
          return route.continue()
        })
        await page.goto(origin)
        const reload = page.getByRole('button', { name: 'Reload page' })
        await reload.waitFor({ timeout: 3000 })
        assert.ok(blocked)
        await Promise.all([page.waitForEvent('domcontentloaded'), reload.click()])
      } finally {
        await page.close()
      }
    })
  }
})
