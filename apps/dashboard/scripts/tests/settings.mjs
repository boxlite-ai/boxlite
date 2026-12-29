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
      const overflow = await email.evaluate((element) => {
        const root = document.documentElement
        if (root.scrollWidth > innerWidth) return 'document'
        // The desktop navigation clips its viewport-wide header outside the Members page.
        for (let node = element; node; node = node.parentElement) {
          const { left, right } = node.getBoundingClientRect()
          if (node.matches('tr') && node.scrollHeight > node.clientHeight + 1) return 'row height'
          if (left < -1 || right > root.clientWidth + 1 || node.scrollWidth > node.clientWidth + 1) {
            return `${node.tagName} (${node.scrollWidth}px inside ${node.clientWidth}px)`
          }
          if (node.matches('main')) return null
        }
        return 'missing main'
      })
      assert.equal(overflow, null, `Member email and details should fit at ${width}px: ${overflow}`)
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
