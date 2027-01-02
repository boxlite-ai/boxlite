/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'
import { checkDetails } from './console-details.mjs'
import { checkMobileViewport } from './mobile-viewport.mjs'

// A document can fit while a row's commands are still an entire screen away.
const lists = [
  ['checkpoints', 'tbody tr'],
  ['images', '.resource-list-row'],
  ['images/registries', '.resource-list-row'],
  ['images/img-python', '[aria-label="Image versions"] .resource-list-row'],
  ['volumes', '.resource-list-row'],
  ['ci', 'tbody tr'],
  ['ci/connects', 'tbody tr'],
  ['audit', 'tbody tr'],
  ['boxes/mock-box-running/audit', 'tbody tr'],
  ['billing?tab=wallet', '[aria-label="Billing history"] .resource-list-row'],
  ['apps/demo-shop?tab=deployments', 'button[aria-label^="Deployment #"]'],
  ['apps/demo-shop?tab=logs', 'button:has-text("Storefront ready")'],
  ['apps/demo-shop?tab=variables', '.resource-list-row'],
]

const pageTabs = {
  images: ['Image views', ['Images', 'Private registries']],
  'images/registries': ['Image views', ['Images', 'Private registries']],
  ci: ['CI views', ['Runners', 'GitHub connections']],
  'ci/connects': ['CI views', ['Runners', 'GitHub connections']],
}

export async function checkConsoleLayout(browser, fleetUrl) {
  await checkMobileViewport(browser, fleetUrl)
  const page = await browser.newPage({ viewport: { width: 320, height: 740 }, reducedMotion: 'reduce' })
  page.setDefaultTimeout(12000)
  const failures = []
  try {
    for (const [route, selector] of lists) {
      const url = new URL(route, fleetUrl)
      url.searchParams.set('preview', 'fleet')
      await page.goto(url.href)
      const row = page
        .locator(selector)
        .filter({ hasNot: page.locator('[colspan]') })
        .first()
      await row.waitFor()
      await page.evaluate(() => document.fonts.ready)
      if (route === 'checkpoints') {
        const initial = page.url()
        await page.keyboard.press('Tab')
        if (await page.evaluate(() => document.activeElement.textContent !== 'Skip to content')) {
          failures.push('The first Tab cannot skip dashboard navigation')
        } else {
          await page.keyboard.press('Enter')
          assert.equal(await page.evaluate(() => document.activeElement.id), 'workspace-content')
          assert.equal(page.url(), initial)
        }
      }
      for (const width of [320, 768, 1024]) {
        await page.setViewportSize({ width, height: 740 })
        const clipped = await row.evaluate((element) => {
          const bounds = element.getBoundingClientRect()
          const controls = element.matches('button')
            ? document.querySelectorAll(
                '[role="tabpanel"] input, [role="tabpanel"] button[aria-pressed], button[aria-label^="Actions for #"]',
              )
            : [element, ...element.querySelectorAll('a,button')]
          return Array.from(controls).some((control) => {
            const rect = control.getBoundingClientRect()
            return (
              rect.left < 0 ||
              rect.right > document.documentElement.clientWidth + 1 ||
              (element.contains(control) && rect.bottom > bounds.bottom + 1)
            )
          })
        })
        if (clipped) failures.push(`${route} clips the record or an action at ${width}px`)
      }
      if (pageTabs[route]) {
        const [label, names] = pageTabs[route]
        const tabs = page.getByRole('navigation', { name: label })
        for (const width of [320, 1280]) {
          await page.setViewportSize({ width, height: 740 })
          for (const name of names) {
            if (!(await tabs.getByRole('link', { name, exact: true }).isVisible()))
              failures.push(`${route} hides the ${name} tab link at ${width}px`)
          }
          if (await page.evaluate(() => document.documentElement.scrollWidth > document.documentElement.clientWidth))
            failures.push(`${route} overflows at ${width}px`)
        }
      }
      await page.setViewportSize({ width: 320, height: 740 })
      if (route === 'images/img-python') {
        const clipped = await page.getByRole('heading', { level: 1 }).evaluate((el) => el.scrollWidth > el.clientWidth)
        if (clipped) failures.push('Image title truncated')
      }
      if (route === 'billing?tab=wallet') {
        await page.getByRole('tab', { name: /Credit activity/ }).click()
        const amount = page.locator('[data-transaction-amount]').first()
        if (await amount.evaluate((el) => el.getBoundingClientRect().right > document.documentElement.clientWidth + 1))
          failures.push('Credit activity hides the amount')
      }
      if (route === 'apps/demo-shop?tab=variables') {
        await row.getByRole('button', { name: 'Edit' }).click()
        const save = page.getByRole('button', { name: 'Save and deploy' })
        if (await save.evaluate((el) => el.getBoundingClientRect().right > document.documentElement.clientWidth + 1))
          failures.push('Variable editor hides the save action')
        await page.getByRole('button', { name: 'Cancel', exact: true }).click()
      }
      if (route === 'boxes/mock-box-running/audit') {
        const details = row.getByRole('button', { name: /View details/ })
        await details.press('Enter')
        await page.getByRole('dialog').waitFor()
        await page.keyboard.press('Escape')
        await page.getByRole('dialog').waitFor({ state: 'hidden' })
        await page.waitForFunction((button) => document.activeElement === button, await details.elementHandle())
        await page.getByRole('button', { name: 'Select date range' }).click()
        const apply = page.getByRole('button', { name: 'Apply time range' })
        await apply.scrollIntoViewIfNeeded()
        const bounds = await apply.boundingBox()
        assert.ok(bounds && bounds.x >= 0 && bounds.x + bounds.width <= 320, 'Audit date picker clips Apply')
        await page.keyboard.press('Escape')
        const active = page.getByRole('navigation', { name: 'Box pages' }).locator('a[aria-current="page"]')
        const visible = await active.evaluate((link) => {
          const nav = link.closest('nav')
          return link.getBoundingClientRect().right <= nav.getBoundingClientRect().left + nav.clientWidth + 1
        })
        if (!visible) failures.push('Current Box page is offscreen')
      }
      if (route === 'images/registries') {
        const update = row.getByRole('button', { name: /^Update/ })
        await update.focus()
        await page.setViewportSize({ width: 1280, height: 740 })
        await page.setViewportSize({ width: 320, height: 740 })
        assert.ok(await update.evaluate((el) => el === document.activeElement), 'Lost focused registry action')
      }
    }
    for (const [route, control] of [
      ['agents', page.getByRole('link', { name: /Fix the retry helper/ })],
      ['agents/mock-box-agent-1/ses_mockretry', page.locator('summary').filter({ hasText: /^src\/retry\.ts/ })],
    ]) {
      await page.goto(new URL(route + '?preview=fleet', fleetUrl).href)
      await control.waitFor()
      await page.keyboard.press('Tab')
      await control.scrollIntoViewIfNeeded()
      const unfocused = await control.screenshot()
      await control.focus()
      if (unfocused.equals(await control.screenshot())) failures.push(route + ' clips the keyboard focus indicator')
    }
    await checkDetails(page, fleetUrl, failures)
    assert.deepEqual(failures, [])
  } finally {
    await page.close()
  }
}
