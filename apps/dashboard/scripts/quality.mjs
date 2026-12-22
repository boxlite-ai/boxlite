/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'
import { mkdir, readFile, rm, writeFile } from 'node:fs/promises'
import { createRequire } from 'node:module'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { chromium } from 'playwright-core'
import { preview } from 'vite'
import { auditDevice, fleetUrl } from './lighthouse.mjs'

const require = createRequire(import.meta.url)
const root = fileURLToPath(new URL('../../dist/dashboard-quality/', import.meta.url))
const output = fileURLToPath(new URL('../../../target/dashboard-quality/', import.meta.url))
const executablePath = chromium.executablePath()

// Runs in the isolated build on every navigation, including Lighthouse storage resets.
function prepareFleet() {
  localStorage.setItem('boxlite:welcome:mock-user-00000000:mock-org-00000000', JSON.stringify({ completedAt: 1 }))
  const observer = new MutationObserver(() => {
    const worker = document.querySelector('.box-card button[title="worker-4"]')
    if (
      worker?.getClientRects().length &&
      worker.textContent.trim() === 'worker-4' &&
      !document.querySelector('[role="dialog"]')
    ) {
      performance.mark('boxlite-fleet-ready')
      observer.disconnect()
    }
  })
  observer.observe(document.documentElement, { childList: true, subtree: true })
}

async function checkView(browser, width, theme) {
  const name = theme + '-' + width
  const page = await browser.newPage({ viewport: { width, height: 900 }, reducedMotion: 'reduce' })
  page.setDefaultTimeout(15000)
  await page.addInitScript((theme) => localStorage.setItem('boxlite-theme', theme), theme)
  try {
    await page.goto(fleetUrl)
    const cards = page.locator('.box-card:visible')
    const search = page.getByLabel('Search by name or ID')
    await cards.getByRole('button', { name: 'web-api', exact: true }).waitFor()
    await page.evaluate(() => document.fonts.ready)
    assert.ok(await page.locator('html.' + theme).count())
    const fits = () =>
      page.evaluate(() => {
        const { scrollWidth, scrollHeight } = document.documentElement
        return scrollWidth <= innerWidth && scrollHeight <= innerHeight
      })
    assert.ok(await fits(), name + ' card overflow')
    await page.addScriptTag({ path: require.resolve('axe-core/axe.min.js') })
    const violations = await page.evaluate(async () => {
      const runOnly = { type: 'tag', values: ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'] }
      return (await window.axe.run(document, { runOnly })).violations
    })
    await writeFile(join(output, name + '.json'), JSON.stringify(violations, null, 2))
    assert.deepEqual(
      violations.map((v) => v.id),
      [],
      name + ' accessibility',
    )
    await page.screenshot({ path: join(output, name + '.png') })
    await search.fill('work')
    await cards.getByRole('button', { name: 'worker-4', exact: true }).waitFor()
    await cards.getByRole('button', { name: 'web-api', exact: true }).waitFor({ state: 'hidden' })
    assert.equal(await cards.count(), 4)
    if (width >= 768) {
      await page.getByRole('button', { name: 'List view' }).click()
      const table = page.getByRole('table', { name: 'Boxes' })
      await table.waitFor()
      assert.equal(await table.locator('tbody tr').count(), 4)
    }
    assert.ok(await fits(), name + ' filtered results overflow')
    await search.fill('absent-box')
    await page.getByRole('heading', { name: 'No matching Boxes' }).waitFor()
    await page.getByRole('button', { name: 'Clear filter' }).click()
    await page.getByText('web-api', { exact: true }).filter({ visible: true }).first().waitFor()
  } catch (error) {
    await page.screenshot({ path: join(output, name + '-failure.png') })
    throw error
  } finally {
    await page.close()
  }
}

await rm(output, { recursive: true, force: true })
await mkdir(output, { recursive: true })
const index = join(root, 'index.html')
const html = await readFile(index, 'utf8')
await writeFile(index, html.replace('</head>', '<script>(' + prepareFleet + ')()</script></head>'))
const server = await preview({
  configFile: false,
  root: fileURLToPath(new URL('../', import.meta.url)),
  build: { outDir: root },
  preview: { host: '127.0.0.1', port: 4173, strictPort: true },
})
try {
  const browser = await chromium.launch({ executablePath })
  try {
    for (const width of [1280, 375]) {
      for (const theme of ['light', 'dark']) await checkView(browser, width, theme)
    }
  } finally {
    await browser.close()
  }
  for (const device of ['desktop', 'mobile']) await auditDevice(output, device, executablePath)
} finally {
  await server.close()
}
