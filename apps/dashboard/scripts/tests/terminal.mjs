/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'
import { checkBoxSelection } from './box-open.mjs'

async function waitForFit(page) {
  await page.evaluate(async () => {
    await document.fonts.ready
    // ResizeObserver queues the terminal fit for the following frame.
    await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)))
  })
}

async function checkSmartKeys(browser, url, hasTouch) {
  const page = await browser.newPage({ viewport: { width: hasTouch ? 320 : 1280, height: 740 }, hasTouch })
  const context = page.context()
  const terminal = page.getByRole('region', { name: 'Box terminal' })
  const toggle = terminal.getByRole('button', { name: 'Smart keys' })
  const keys = terminal.getByRole('group', { name: 'Smart keys' })
  const input = []
  const rows = []
  try {
    await context.route('**/boxes/mock-box-running/exec', (route) => route.fulfill({ json: { execution_id: 'test' } }))
    await context.route('**/box/mock-box-running/attach-tickets', (route) =>
      route.fulfill({ json: { ticket: 'test' } }),
    )
    await context.routeWebSocket('**/executions/test/attach*', (socket) => {
      socket.onMessage((frame) => {
        if (typeof frame === 'string') return rows.push(JSON.parse(frame).rows)
        input.push(frame)
        // Enable application cursor mode after the first five keys. Wait for xterm to render the marker.
        if (input.length === 5) socket.send(Buffer.from('\x01\x1b[?1hReady'))
      })
    })
    await page.goto(url)
    await terminal.getByText('Connected', { exact: true }).waitFor()
    assert.equal(await keys.isVisible(), false)
    if (!hasTouch) {
      assert.equal(await toggle.isVisible(), false)
      return
    }
    await waitForFit(page)
    const renderedRows = terminal.locator('.xterm-rows > div')
    const initialRows = await renderedRows.count()
    const lastRow = renderedRows.nth(initialRows - 1)
    assert.equal(await toggle.getAttribute('aria-expanded'), 'false')
    await toggle.tap()
    await keys.waitFor()
    assert.equal(await toggle.getAttribute('aria-expanded'), 'true')
    await lastRow.waitFor({ state: 'detached' })
    await waitForFit(page)
    assert.ok(rows.at(-1) > 0 && rows.at(-1) < initialRows, 'Expanded keys must leave space for the shell')
    async function tap(name) {
      const key = keys.getByRole('button', { name, exact: true })
      const rect = await key.boundingBox()
      assert.ok(rect.width >= 44 && rect.height >= 44 && rect.x >= 0 && rect.x + rect.width <= 320, name)
      await key.tap()
      assert.equal(await terminal.locator('textarea:focus').count(), 1, name + ' must keep the terminal focused')
    }
    for (const name of ['Esc', 'Tab', 'Ctrl+C', 'Up arrow', 'Down arrow']) await tap(name)
    await terminal.locator('.xterm-rows').filter({ hasText: 'Ready' }).waitFor()
    await tap('Up arrow')
    await tap('Down arrow')
    await toggle.tap()
    await keys.waitFor({ state: 'hidden' })
    assert.equal(await toggle.getAttribute('aria-expanded'), 'false')
    await lastRow.waitFor({ state: 'attached' })
    await waitForFit(page)
    assert.equal(rows.at(-1), initialRows)
    assert.deepEqual(
      input,
      ['\x1b', '\t', '\x03', '\x1b[A', '\x1b[B', '\x1bOA', '\x1bOB'].map((s) => Buffer.from(s)),
    )
    await terminal.getByRole('button', { name: 'Maximize terminal' }).tap()
    await toggle.tap()
    // A landscape keyboard can leave only a narrow strip for the maximized shell.
    await page.setViewportSize({ width: 740, height: 130 })
    await waitForFit(page)
    const grid = await terminal.locator('.xterm-screen').boundingBox()
    const row = await keys.boundingBox()
    assert.ok(grid.height > 0 && grid.y + grid.height <= row.y, 'Shell output overlaps smart keys')
    assert.ok(row.y + row.height <= 130, 'Smart keys extend below the visible viewport')
  } finally {
    await page.close()
  }
}

export async function checkTerminal(browser, fleetUrl) {
  const url = new URL('boxes/mock-box-running/terminal', fleetUrl).href
  const page = await browser.newPage({ viewport: { width: 320, height: 740 }, hasTouch: true, reducedMotion: 'reduce' })
  const reason = 'Insufficient balance. Top up your organization to continue.'
  const failures = []
  const terminal = page.getByRole('region', { name: 'Box terminal' })
  async function checkLayout(view) {
    await terminal.getByText(reason, { exact: true }).waitFor()
    const screen = terminal.locator('.xterm-screen')
    await screen.waitFor()
    await waitForFit(page)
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
    await page.goto(url)
    await page.setViewportSize({ width: 1280, height: 900 })
    await checkLayout('Box page')
    assert.deepEqual(failures, [], 'Terminal layout')
  } finally {
    await page.close()
  }
  await checkSmartKeys(browser, url, true)
  await checkSmartKeys(browser, url, false)
}
