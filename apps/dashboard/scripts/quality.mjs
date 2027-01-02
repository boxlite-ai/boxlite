/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'
import { mkdir, readFile, rm, writeFile } from 'node:fs/promises'
import { createRequire } from 'node:module'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { chromium } from 'playwright-core'
import { preview } from 'vite'
import { auditDevice, fleetUrl } from './lighthouse.mjs'
import { checkBillingPlans } from './tests/billing-plans.mjs'
import { checkConsoleLayout } from './tests/console-layout.mjs'
import { checkBoxOpening, checkBoxOverview, checkBoxSelection, checkInlineTerminal } from './tests/box-open.mjs'
import { checkInspectorFocus } from './tests/box-focus.mjs'
import { checkPanelRetry } from './tests/box-retry.mjs'
import { checkSettings } from './tests/settings.mjs'
import { checkTerminal } from './tests/terminal.mjs'

const require = createRequire(import.meta.url)
const root = fileURLToPath(new URL('../../dist/dashboard-quality/', import.meta.url))
const output = fileURLToPath(new URL('../../../target/dashboard-quality/', import.meta.url))
const executablePath = chromium.executablePath()

// Runs in the isolated build on every navigation, including Lighthouse storage resets.
function prepareFleet() {
  localStorage.setItem('boxlite:welcome:mock-user-00000000:mock-org-00000000', JSON.stringify({ completedAt: 1 }))
  const observer = new MutationObserver(() => {
    const worker = document.querySelector('.boxes-table .box-name[title="worker-4"]')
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

async function checkAccessibility(page, name) {
  // Run the audit in the browser without inserting scripts into the static error page.
  await page.evaluate(await readFile(require.resolve('axe-core/axe.min.js'), 'utf8'))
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
}

// Wait for fixture content so empty navigation frames cannot pass an accessibility check.
const mobileRoutes = [
  ['checkpoints', 'python-base'],
  ['images', 'docker.io/library/python'],
  ['images/registries', 'ghcr.io'],
  ['images/python', 'Versions'],
  ['quickstart', 'pip install'],
  ['apps', 'demo-shop'],
  ['settings?tab=member', 'jordan@'],
  ['user/invitations', 'jordan@'],
  ['audit', 'Succeeded', 320],
  ['boxes/mock-box-running', 'BOXLITE_SECRET_OPENAI', 320],
  ['boxes/mock-box-running/metrics', '30s samples', 320],
  ['boxes/mock-box-running/audit', 'Succeeded', 320],
  ['apps/demo-shop', 'Deploy the storefront', 320],
  ['apps/demo-shop?tab=deployments', 'Live', 320],
  ['apps/demo-shop?tab=auth', 'BoxLite-managed', 320],
  ['apps/demo-shop?tab=database', 'No tables yet', 320],
  ['apps/demo-shop?tab=domains', 'Bound platform domains', 320],
  ['billing?tab=usage', 'Concurrent boxes', 320],
  ['billing?tab=wallet', 'Paid', 320],
]

// Seek the browser's transition so a busy CI worker cannot skip the intermediate frame.
async function checkSidebarMotion(page) {
  await page.setViewportSize({ width: 1336, height: 830 })
  await page.emulateMedia({ reducedMotion: 'no-preference' })
  const toggle = page.getByRole('button', { name: 'Hide sidebar' })
  await toggle.focus()
  const frames = await toggle.evaluate(async (button) => {
    const workspace = button.closest('.workspace')
    const links = workspace.querySelector('nav')
    const heading = workspace.querySelector('h1')
    const image = workspace.querySelector('.boxes-table th:nth-child(3)')
    const frame = () => {
      const title = heading.getBoundingClientRect()
      const control = button.getBoundingClientRect()
      return {
        left: title.left,
        top: title.top,
        image: image.getBoundingClientRect().width,
        button: [control.left, control.top],
        inert: links.inert,
      }
    }
    const open = frame()
    button.click()
    await Promise.resolve()
    const [transition] = workspace.getAnimations()
    if (transition) {
      transition.pause()
      transition.currentTime = 95
    }
    const middle = frame()
    transition?.finish()
    const closed = frame()
    button.click()
    await Promise.resolve()
    for (const animation of workspace.getAnimations()) animation.finish()
    return { open, middle, closed, restored: frame(), duration: transition?.effect.getTiming().duration }
  })
  const { open, middle, closed, restored } = frames
  assert.ok(closed.left < middle.left && middle.left < open.left, 'Boxes must move with the sidebar instead of jumping')
  assert.ok(open.top < middle.top && middle.top < closed.top, 'The top bar must move with the sidebar')
  assert.ok(open.image < middle.image && middle.image < closed.image, 'The Image column must open progressively')
  assert.equal(frames.duration, 190)
  assert.deepEqual(middle.button, open.button)
  assert.deepEqual(closed.button, open.button)
  assert.equal(middle.inert, true, 'Closing links must leave the tab order immediately')
  assert.deepEqual(restored, open)
  assert.ok(await toggle.evaluate((button) => document.activeElement === button))
  await page.emulateMedia({ reducedMotion: 'reduce' })
  await toggle.click()
  assert.equal(await page.locator('.workspace').evaluate((el) => el.getAnimations().length), 0)
  await page.getByRole('button', { name: 'Show sidebar' }).click()
}

// Even a failed frame download must leave the callback URL clean.
async function checkCallbackBootstrap(browser) {
  const page = await browser.newPage()
  try {
    const callback = new URL('/settings/ci/callback?code=example&state=invalid', fleetUrl)
    const frame = '**/assets/entry-*.js'
    await page.route(frame, (route) => route.abort())
    const [request] = await Promise.all([page.waitForRequest(frame), page.goto(callback.href)])
    assert.equal(await request.headerValue('referer'), null)
    assert.equal(page.url(), callback.origin + callback.pathname)
  } finally {
    await page.close()
  }
}

async function checkAccountEntry(browser) {
  const page = await browser.newPage({ viewport: { width: 320, height: 568 }, reducedMotion: 'reduce' })
  try {
    await page.goto(new URL('/auth-error.html?error_description=UNTRUSTED', fleetUrl).href)
    await page.getByRole('heading', { name: 'Sign-in didn’t finish' }).waitFor()
    assert.equal(await page.locator('script, link[rel="modulepreload"]').count(), 0)
    assert.doesNotMatch(await page.locator('body').innerText(), /UNTRUSTED/)
    await page.keyboard.press('Tab')
    assert.ok(
      await page.getByRole('link', { name: 'Return to BoxLite' }).evaluate((link) => link.matches(':focus-visible')),
    )
    await checkAccessibility(page, 'auth-error')

    await page.goto(new URL('/logout', fleetUrl).href)
    await page.getByRole('heading', { name: 'Sign in to BoxLite' }).waitFor()
    assert.match(await page.getByRole('main').innerText(), /Account switching requires the real sign-in service/)
    await checkAccessibility(page, 'sign-in-error')
    await page.getByRole('button', { name: 'Use another account' }).click()
    await page.getByRole('alert').waitFor()
    await checkAccessibility(page, 'account-switch-error')
  } finally {
    await page.close()
  }
}

async function checkOrganizationPreview(browser) {
  const page = await browser.newPage({ viewport: { width: 320, height: 568 }, reducedMotion: 'reduce' })
  try {
    for (const width of [320, 375, 1024]) {
      await page.setViewportSize({ width, height: 568 })
      await page.goto(new URL('/dashboard/boxes?organizations=multiple', fleetUrl).href)
      await page.getByRole('heading', { name: 'Choose an organization' }).waitFor()
      await page.evaluate(() => document.fonts.ready)
      const layout = await page.evaluate(() => {
        const marker = document.querySelector('[aria-label="Preview environment"]')
        const email = [...document.querySelectorAll('header span')].find(
          (node) => node.textContent === 'jordan@example.test',
        )
        if (!marker || !email) return null
        const markerRect = marker.getBoundingClientRect()
        const emailRect = email.getBoundingClientRect()
        const overlap =
          markerRect.left < emailRect.right &&
          markerRect.right > emailRect.left &&
          markerRect.top < emailRect.bottom &&
          markerRect.bottom > emailRect.top
        return {
          overlap,
          marker: { left: markerRect.left, top: markerRect.top, right: markerRect.right, bottom: markerRect.bottom },
          email: {
            left: emailRect.left,
            top: emailRect.top,
            right: emailRect.right,
            bottom: emailRect.bottom,
            clipped: email.scrollWidth > email.clientWidth,
          },
        }
      })
      assert.ok(layout, `${width}px organization chooser is missing the email or Preview marker`)
      assert.ok(!layout.overlap, `${width}px Preview marker overlaps the account email: ${JSON.stringify(layout)}`)
      assert.ok(
        layout.marker.left >= 0 && layout.marker.right <= width && layout.marker.top >= 0,
        `${width}px Preview marker is outside the viewport: ${JSON.stringify(layout.marker)}`,
      )
      assert.ok(
        layout.email.left >= 0 && layout.email.right <= width && !layout.email.clipped,
        `${width}px account email is clipped: ${JSON.stringify(layout.email)}`,
      )
    }
  } finally {
    await page.close()
  }
}

async function checkSidebar(browser) {
  const page = await browser.newPage({ viewport: { width: 1024, height: 360 }, reducedMotion: 'reduce' })
  page.setDefaultTimeout(10000)
  try {
    await page.goto(fleetUrl)
    await page.locator('.boxes-table tbody tr').first().waitFor()
    const navigation = page.getByRole('navigation', { name: 'Primary' })
    const checkAccountLinks = async () => {
      const billing = navigation.getByRole('group', { name: 'Organization' }).getByRole('link', { name: /^Billing,/ })
      await billing.getByText('$187.50 left', { exact: true }).waitFor()
      const developers = navigation.getByRole('group', { name: 'Developers' })
      assert.ok(await developers.getByRole('link', { name: 'API Keys' }).isVisible())
      for (const path of ['keys', 'billing']) {
        assert.equal(await page.locator(`a[href="/dashboard/${path}"]`).count(), 1, `Duplicate ${path} link`)
      }
      const bounds = await billing.boundingBox()
      assert.ok(bounds && bounds.height <= 44, 'The fleet balance should fit on the Billing row')
    }
    const show = page.getByRole('button', { name: 'Show sidebar' })
    const hide = page.getByRole('button', { name: 'Hide sidebar' })
    const checkIdentity = async () => {
      const home = await page.getByRole('link', { name: 'BoxLite home' }).boundingBox()
      const organization = await page.getByText('Mock Org', { exact: true }).boundingBox()
      assert.ok(home && organization && home.y + home.height <= organization.y, 'Home overlaps the organization row')
    }
    assert.ok(await navigation.isVisible(), 'Short desktop windows must keep the sidebar')
    await checkAccountLinks()
    const failures = []
    const current = navigation.locator('a[aria-current="page"]')
    const selection = await current.evaluate((el) => getComputedStyle(el).backgroundColor)
    const last = navigation.getByRole('link').last()
    await last.scrollIntoViewIfNeeded()
    await hide.click()
    await checkIdentity()
    await show.click()
    const visible = await last.evaluate((link) => {
      const bounds = link.closest('nav').getBoundingClientRect()
      const row = link.getBoundingClientRect()
      return row.top >= bounds.top && row.bottom <= bounds.bottom
    })
    if (!visible) failures.push('Reopening the sidebar lost the last link')
    await page.getByRole('button', { name: /Open profile menu/ }).scrollIntoViewIfNeeded()
    assert.ok(await hide.evaluate((button) => button.getBoundingClientRect().top >= 0), 'Sidebar button scrolled away')
    await hide.click()
    await page.reload()
    await show.click()
    await navigation.waitFor()
    const drawer = page.getByRole('dialog', { name: 'Navigation' })
    for (const width of [1023, 375]) {
      await page.setViewportSize({ width, height: 360 })
      await checkIdentity()
      await show.click()
      await checkAccountLinks()
      await page.keyboard.press('Tab')
      const first = navigation.getByRole('link').first()
      await first.focus()
      const focusFits = await first.evaluate((link) => {
        const style = getComputedStyle(link)
        const edge = link.getBoundingClientRect().top - parseFloat(style.outlineWidth) - parseFloat(style.outlineOffset)
        return (
          link.matches(':focus-visible') &&
          style.outlineStyle !== 'none' &&
          edge >= link.closest('nav').getBoundingClientRect().top
        )
      })
      if (!focusFits) failures.push(`Clipped drawer focus at ${width}px`)
      const other = navigation.getByRole('link', { name: 'Checkpoints' })
      await other.hover()
      const hover = await other.evaluate((el) => {
        for (const animation of el.getAnimations()) animation.finish()
        return getComputedStyle(el).backgroundColor
      })
      const selected = await current.evaluate((el) => getComputedStyle(el).backgroundColor)
      if (selected !== selection || selected === hover) failures.push(`Inconsistent drawer selection at ${width}px`)
      const close = await drawer.getByRole('button', { name: 'Close', exact: true }).boundingBox()
      if (close.width < 44 || close.height < 44) failures.push(`Small drawer close button at ${width}px`)
      await drawer.getByRole('link', { name: /^Billing,/ }).scrollIntoViewIfNeeded()
      await checkAccessibility(page, 'sidebar-' + width)
      await page.keyboard.press('Escape')
      await drawer.waitFor({ state: 'hidden' })
      await page.waitForFunction(() => document.activeElement?.getAttribute('aria-label') === 'Show sidebar')
    }
    assert.deepEqual(failures, [])
    await show.click()
    await drawer.waitFor()
    await page.setViewportSize({ width: 1024, height: 360 })
    await drawer.waitFor({ state: 'hidden' })
    await hide.click()
    await show.click()
    await navigation.waitFor()
    await checkSidebarMotion(page)
  } finally {
    await page.close()
  }
}

async function checkMobileRoutes(browser) {
  const page = await browser.newPage({ reducedMotion: 'reduce' })
  await page.addInitScript(() => localStorage.setItem('boxlite-theme', 'light'))
  const failures = []
  page.setDefaultTimeout(15000)
  try {
    for (const [route, content, width = 375] of mobileRoutes) {
      await page.setViewportSize({ width, height: 900 })
      const url = new URL(route, fleetUrl)
      url.searchParams.set('preview', 'fleet')
      await page.goto(url.href)
      await page.getByText(content).first().waitFor()
      await page.evaluate(() => document.fonts.ready)
      if (await page.evaluate(() => document.documentElement.scrollWidth > innerWidth))
        failures.push(route + ' overflow')
      await checkAccessibility(page, route.replace(/[^a-z-]/g, '-')).catch((error) => failures.push(error.message))
      if (route === 'boxes/mock-box-running') await checkBoxOverview(page)
      if (route === 'boxes/mock-box-running/metrics') {
        await page.setViewportSize({ width: 640, height: 320 })
        const plot = page.locator('[data-chart]').last()
        await plot.locator('.recharts-area-curve').first().waitFor()
        await plot.evaluate((node) => node.scrollIntoView({ block: 'center' }))
        const visible = await plot.evaluate((node) => {
          const rect = node.getBoundingClientRect()
          return node.contains(document.elementFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2))
        })
        if (!visible) failures.push('Box metrics chart unreachable on a short screen')
        const units = page.getByRole('radio', { name: '%', exact: true })
        assert.equal(await units.count(), 2)
        for (const control of await units.all()) {
          const bounds = await control.boundingBox()
          if (!bounds || bounds.width < 24 || bounds.height < 24) failures.push('Undersized Box unit control')
        }
      }
      if (route === 'apps/demo-shop?tab=database') {
        const bounds = await page.getByRole('heading', { name: 'No tables yet' }).boundingBox()
        if (!bounds || bounds.x < 0 || bounds.x + bounds.width > width)
          failures.push('Database empty state outside the viewport')
      }
      if (route === 'apps/demo-shop?tab=auth') {
        const tab = page.getByRole('tab', { name: 'Auth', exact: true })
        const visible = await tab.evaluate((el) => {
          const bounds = el.getBoundingClientRect()
          const list = el.closest('[role="tablist"]').getBoundingClientRect()
          return bounds.left >= list.left && bounds.right <= list.right
        })
        if (!visible) failures.push('App sign-in tab outside the visible tab list')
        await page
          .getByRole('button', { name: /GitHub/ })
          .first()
          .click()
        await page.getByRole('switch').first().waitFor()
        await checkAccessibility(page, 'app-sign-in').catch((error) => failures.push(error.message))
      }
      if (route === 'billing?tab=wallet') {
        await page.getByRole('tab', { name: /Credit activity/ }).click()
        await page.locator('[data-transaction-amount]').first().waitFor()
        await checkAccessibility(page, 'credit-activity').catch((error) => failures.push(error.message))
      }
    }
    await page.getByRole('button', { name: /Open profile menu/ }).click()
    await page.getByRole('menu').waitFor()
    await checkAccessibility(page, 'profile').catch((error) => failures.push(error.message))
    assert.deepEqual(failures, [], 'Mobile layout and accessibility')
  } finally {
    await page.close()
  }
}

async function checkView(browser, width, theme) {
  const name = theme + '-' + width
  const page = await browser.newPage({ viewport: { width, height: 900 }, reducedMotion: 'reduce' })
  page.setDefaultTimeout(15000)
  await page.addInitScript((theme) => localStorage.setItem('boxlite-theme', theme), theme)
  try {
    const scripts = []
    page.on('request', (request) => {
      if (request.resourceType() === 'script') scripts.push(request.url())
    })
    // The public frame must occupy the same position before the main bundle arrives.
    let resume
    const ready = new Promise((resolve) => {
      resume = resolve
    })
    let holdingMain = false
    await page.route('**/assets/main-*.js', async (route) => {
      holdingMain = true
      await ready
      await route.continue()
    })
    let frame
    let searchFrame
    try {
      await page.goto(fleetUrl, { waitUntil: 'domcontentloaded' })
      const title = page.locator('.box-toolbar span.resource-title')
      await title.waitFor()
      await page.evaluate(() => document.fonts.ready)
      assert.ok(holdingMain, name + ' must exercise a stalled application download')
      frame = await title.boundingBox()
      if (width < 665) {
        searchFrame = await page.locator('.box-entry-labels .resource-filter').boundingBox()
        assert.ok(searchFrame, name + ' missing public search label')
      }
    } finally {
      resume()
    }
    const cards = page.locator('.box-card:visible')
    const search = page.getByLabel('Search by name or ID')
    const table = page.getByRole('table', { name: 'Boxes' })
    const panel = page.getByRole('complementary', { name: 'Box details' })
    await table.getByRole('link', { name: 'web-api', exact: true }).waitFor()
    await page.evaluate(() => document.fonts.ready)
    const frameScripts = scripts.filter((url) => new URL(url).pathname.startsWith('/assets/entry-'))
    assert.equal(frameScripts.length, 1, name + ' must fetch the public frame once')
    const preloaded = await page.evaluate(
      ({ source, url }) => {
        const initial = new DOMParser().parseFromString(source, 'text/html')
        return [...initial.querySelectorAll('link[rel="modulepreload"]')].some((link) => link.href === url)
      },
      { source: html, url: frameScripts[0] },
    )
    assert.deepEqual(
      { preloaded, withinBudget: scripts.length <= 25 },
      { preloaded: true, withinBudget: true },
      name + ' needs an HTML frame preload and at most 25 startup scripts, received ' + scripts.length,
    )
    assert.ok(await page.locator('html.' + theme).count())
    if (searchFrame) {
      assert.deepEqual(
        await page.locator('.box-tools .resource-filter').boundingBox(),
        searchFrame,
        name + ' search moved after admission',
      )
    }
    assert.deepEqual(
      await page.getByRole('heading', { name: 'Boxes', exact: true }).boundingBox(),
      frame,
      name + ' title moved after admission',
    )
    const fits = () =>
      page.evaluate(() => {
        const { scrollWidth, scrollHeight } = document.documentElement
        return scrollWidth <= innerWidth && scrollHeight <= innerHeight
      })
    assert.ok(await fits(), name + ' list overflow')
    if (width < 665) {
      assert.equal(await panel.count(), 0)
      await table.getByRole('link', { name: 'web-api', exact: true }).click()
    }
    await checkBoxSelection(page)
    await checkAccessibility(page, name + '-details')
    await page.screenshot({ path: join(output, name + '-details.png') })
    const fullPage = panel.getByRole('link', { name: 'Open full page' })
    assert.ok(await fullPage.isVisible())
    assert.equal(await fullPage.getAttribute('href'), '/dashboard/boxes/mock-box-running')
    const terminal = await checkInlineTerminal(page)
    await panel.getByRole('button', { name: 'Next Box' }).click()
    await panel.getByRole('heading', { name: 'batch-worker' }).waitFor()
    assert.equal(await fullPage.getAttribute('href'), '/dashboard/boxes/mock-box-stopped')
    await panel.getByRole('button', { name: 'Previous Box' }).click()
    await panel.getByRole('heading', { name: 'web-api' }).waitFor()
    await panel.getByRole('button', { name: 'Close details' }).click()
    await table.waitFor()
    await checkAccessibility(page, name + '-list')
    await page.getByRole('button', { name: 'Filter by status' }).click()
    await page.getByRole('button', { name: 'Stopped', exact: true }).click()
    await page.keyboard.press('Escape')
    await table.getByText('Running', { exact: true }).first().waitFor({ state: 'hidden' })
    assert.ok(await table.getByText('Stopped', { exact: true }).count())
    await page.getByRole('button', { name: 'Remove Stopped filter' }).click()
    await page.getByRole('button', { name: 'Card view' }).click()
    await cards.getByRole('button', { name: 'web-api', exact: true }).waitFor()
    assert.ok(await fits(), name + ' card overflow')
    await checkAccessibility(page, name)
    await page.screenshot({ path: join(output, name + '.png') })
    await search.fill('work')
    await cards.getByRole('button', { name: 'worker-4', exact: true }).waitFor()
    await cards.getByRole('button', { name: 'web-api', exact: true }).waitFor({ state: 'hidden' })
    assert.equal(await cards.count(), 4)
    await page.getByRole('button', { name: 'List view' }).click()
    await table.waitFor()
    assert.equal(await table.locator('tbody tr').count(), 4)
    assert.equal(await panel.count(), 0)
    assert.ok(await fits(), name + ' filtered results overflow')
    await table.getByRole('link', { name: 'worker-1', exact: true }).click()
    await page.waitForURL((url) => url.searchParams.get('box') === 'mock-fleet-1')
    await page.reload()
    await panel.getByRole('heading', { name: 'worker-1' }).waitFor()
    assert.equal(await terminal.count(), 0, name + ' reload must restore the selection without a shell')
    assert.equal(await search.inputValue(), 'work')
    assert.equal(await page.locator('.boxes-table tbody tr').count(), 4)
    await panel.getByRole('button', { name: 'Next Box' }).click()
    await panel.getByRole('heading', { name: 'worker-2' }).waitFor()
    await page.waitForURL((url) => url.searchParams.get('box') === 'mock-fleet-2')
    await panel.getByRole('button', { name: 'Terminal', exact: true }).click()
    await terminal.waitFor()
    await page.goBack()
    await panel.getByRole('heading', { name: 'worker-1' }).waitFor()
    assert.equal(await terminal.count(), 0)
    await panel.getByRole('button', { name: 'Close details' }).click()
    await table.waitFor()
    await search.fill('absent-box')
    await page.getByRole('heading', { name: 'No matching Boxes' }).waitFor()
    await page.getByRole('button', { name: 'Clear filter' }).click()
    await page.getByText('web-api', { exact: true }).filter({ visible: true }).first().waitFor()
    if (theme === 'light') await checkPanelRetry(page, width)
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
    await checkCallbackBootstrap(browser)
    await checkAccountEntry(browser)
    await checkOrganizationPreview(browser)
    await checkTerminal(browser, fleetUrl, checkAccessibility)
    await checkSidebar(browser)
    await checkBoxOpening(browser, fleetUrl)
    await checkBillingPlans(browser, fleetUrl)
    await checkConsoleLayout(browser, fleetUrl)
    await checkMobileRoutes(browser)
    await checkSettings(browser, fleetUrl)
    await checkInspectorFocus(browser, fleetUrl)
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
