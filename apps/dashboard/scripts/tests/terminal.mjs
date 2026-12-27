/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'
import { checkBoxSelection } from './box-open.mjs'

export async function checkTerminal(browser, fleetUrl) {
  const page = await browser.newPage({ viewport: { width: 320, height: 740 }, hasTouch: true, reducedMotion: 'reduce' })
  const reason = 'Insufficient balance. Top up your organization to continue.'
  const failures = []
  const terminal = page.getByRole('region', { name: 'Box terminal' })
  async function checkLayout(view) {
    await terminal.getByText(reason, { exact: true }).waitFor()
    const screen = terminal.locator('.xterm-screen')
    await screen.waitFor()
    await page.evaluate(async () => {
      await document.fonts.ready
      // ResizeObserver queues the terminal fit for the following frame.
      await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)))
    })
    const frame = await terminal.boundingBox()
    const grid = await screen.boundingBox()
    if (grid.y + grid.height > frame.y + frame.height || grid.x + grid.width > frame.x + frame.width)
      failures.push(view + ' clips the shell grid')
    const status = terminal.getByRole('status')
    if (await status.evaluate((el) => el.scrollWidth > el.clientWidth)) failures.push(view + ' clips the message')
    if ((await status.textContent()) !== reason) failures.push(view + ' announces unrelated controls')
    for (const button of await terminal.locator('button').all()) {
      const rect = await button.boundingBox()
      if (rect.width < 44 || rect.height < 44 || rect.x < frame.x || rect.x + rect.width > frame.x + frame.width)
        failures.push(
          view +
            ' has an undersized or clipped ' +
            ((await button.getAttribute('aria-label')) ?? (await button.innerText())),
        )
    }
  }
  try {
    await page
      .context()
      .route('**/boxes/mock-box-running/exec', (route) =>
        route.fulfill({ status: 403, json: { code: 'insufficient_balance', message: reason } }),
      )
    await page.goto(fleetUrl)
    await page.getByRole('link', { name: 'web-api', exact: true }).click()
    const panel = page.getByRole('complementary', { name: 'Box details' })
    await page.setViewportSize({ width: 320, height: 350 })
    await checkBoxSelection(page)
    await page.setViewportSize({ width: 320, height: 740 })
    await panel.getByRole('button', { name: 'Terminal', exact: true }).tap()
    await checkLayout('Inspector')
    const screen = await terminal.locator('.xterm-screen').elementHandle()
    await page.setViewportSize({ width: 1280, height: 900 })
    await checkLayout('Side panel')
    assert.ok(await screen.evaluate((node) => node.isConnected), 'Resizing must keep the original shell mounted')
    await page.setViewportSize({ width: 320, height: 740 })
    await terminal.getByRole('button', { name: 'Maximize terminal' }).tap()
    await checkLayout('Maximized')
    await page.setViewportSize({ width: 740, height: 320 })
    await checkLayout('Landscape')
    await page.goto(new URL('boxes/mock-box-running/terminal', fleetUrl).href)
    await page.setViewportSize({ width: 1280, height: 900 })
    await checkLayout('Box page')
    assert.deepEqual(failures, [], 'Terminal layout')
  } finally {
    await page.close()
  }
}
