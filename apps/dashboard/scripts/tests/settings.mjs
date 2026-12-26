/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'

export async function checkSettings(browser, base) {
  const page = await browser.newPage({ reducedMotion: 'reduce' })
  page.setDefaultTimeout(10000)
  try {
    for (const width of [320, 1280]) {
      await page.setViewportSize({ width, height: 800 })
      await page.goto(new URL('/dashboard/settings?tab=member', base).href)
      const email = page.getByText('jordan@example.test', { exact: true })
      await email.waitFor()
      await page.evaluate(() => document.fonts.ready)
      const fits = await email.evaluate((element) => {
        for (let node = element; node; node = node.parentElement) {
          if (node.clientWidth && node.scrollWidth > node.clientWidth + 1) return false
        }
        return true
      })
      assert.ok(fits, `Member email and details should fit at ${width}px`)
      await page.getByRole('tab', { name: 'General' }).click()
      await page.getByRole('heading', { name: 'Referrals' }).waitFor()
      await page.getByRole('button', { name: /Open profile menu/ }).click()
      await page.getByRole('menuitem', { name: 'Privacy' }).click()
      await page.getByRole('heading', { name: 'Privacy', exact: true }).waitFor()
      assert.equal(await page.getByRole('switch').count(), 4)
      assert.equal(new URL(page.url()).pathname, '/dashboard/user/privacy')
    }
  } finally {
    await page.close()
  }
}
