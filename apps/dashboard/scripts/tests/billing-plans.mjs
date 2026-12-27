/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'

export async function checkBillingPlans(browser, fleetUrl) {
  const page = await browser.newPage({ viewport: { width: 320, height: 710 }, reducedMotion: 'reduce' })
  page.setDefaultTimeout(10000)
  try {
    await page.goto(new URL('billing?preview=subscription-cards&tab=plans', fleetUrl).href)
    const region = page.getByRole('region', { name: 'Plan comparison' })
    await region.getByText('Current plan', { exact: true }).waitFor()
    await page.evaluate(() => document.fonts.ready)
    const checkColumn = async (name) => {
      const header = region.getByRole('columnheader').filter({ has: page.getByText(name, { exact: true }) })
      const plan = await header.boundingBox()
      const label = await region.getByRole('rowheader', { name: 'Usage funding' }).boundingBox()
      const viewport = await region.evaluate((node) => ({
        x: node.getBoundingClientRect().left,
        width: node.clientWidth,
      }))
      assert.ok(label && plan, `Missing comparison bounds for ${name}`)
      assert.ok(Math.abs(label.x - viewport.x) <= 1, 'Feature labels must stay pinned')
      assert.ok(plan.x >= label.x + label.width - 1, `${name} overlaps the feature labels`)
      assert.ok(plan.x + plan.width <= viewport.x + viewport.width + 1, `${name} extends past the comparison`)
    }
    await checkColumn('Starter')
    const previous = region.getByRole('button', { name: 'Previous plan' })
    await region.press('Tab')
    assert.ok(await previous.evaluate((button) => button === document.activeElement))
    await checkColumn('Starter')
    await region.getByRole('button', { name: 'Next plan' }).click()
    await checkColumn('Team')
    await page.keyboard.press('Shift+Tab')
    await checkColumn('Team')
    await previous.click()
    await checkColumn('Starter')
    await previous.click()
    await checkColumn('Pay as you go')
    assert.ok(await previous.isDisabled(), 'Previous plan must stop at the first column')
    await region.focus()
    await region.evaluate((node) => {
      node.scrollTop = node.scrollHeight
    })
    await page.keyboard.press('ArrowRight')
    await region.getByText('2 of 5', { exact: true }).waitFor()
    await page.waitForFunction(
      (header) => {
        const frame = header.closest('[role="region"]')
        return header.getBoundingClientRect().right <= frame.getBoundingClientRect().left + frame.clientWidth + 1
      },
      await region.getByRole('columnheader', { name: /Current plan/ }).elementHandle(),
    )
    await checkColumn('Starter')
    await page.setViewportSize({ width: 715, height: 710 })
    await page.goto(new URL('billing?preview=subscription-cards&tab=plans', fleetUrl).href)
    await region.getByText('1–2 of 5', { exact: true }).waitFor()
    await checkColumn('Pay as you go')
    await checkColumn('Starter')
  } finally {
    await page.close()
  }
}
