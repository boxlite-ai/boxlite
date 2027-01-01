/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'
import { checkBoxSelection } from './box-open.mjs'

async function checkPhoneInput(page, terminal, input) {
  await page.setViewportSize({ width: 375, height: 740 })
  const field = terminal.locator('.xterm-helper-textarea')
  const original = await field.elementHandle()
  // The phone can reopen the keyboard on every focus, including during Restore.
  const keyboard = await field.evaluateHandle((el) => {
    const controller = new AbortController()
    el.addEventListener(
      'focus',
      () => {
        Object.defineProperties(visualViewport, {
          height: { configurable: true, value: 340 },
          offsetTop: { configurable: true, value: 20 },
        })
        visualViewport.dispatchEvent(new Event('resize'))
      },
      { signal: controller.signal },
    )
    el.addEventListener(
      'blur',
      () => {
        delete visualViewport.height
        delete visualViewport.offsetTop
        visualViewport.dispatchEvent(new Event('resize'))
      },
      { signal: controller.signal },
    )
    return controller
  })
  await terminal.locator('.xterm-screen').tap()
  await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))))
  const frame = await terminal.boundingBox()
  assert.ok(frame.y >= 20 && frame.y + frame.height <= 360, 'Phone keyboard covers the prompt or controls')
  const grid = terminal.locator('.xterm-screen')
  const bounds = await grid.boundingBox()
  const firstLine = async () => Number.parseInt(await grid.locator('.xterm-rows > div').first().innerText(), 10)
  const latest = await firstLine()
  await swipe(page, grid, bounds.y + bounds.height - 8)
  const earlier = await firstLine()
  assert.ok(latest - earlier >= 2, 'Swiping down on the text must reveal multiple earlier rows')
  await swipe(page, grid, bounds.y + bounds.height / 4)
  const newer = await firstLine()
  assert.ok(newer > earlier && newer < latest, 'A shorter upward swipe must move partway back')
  assert.deepEqual(await grid.boundingBox(), bounds, 'Keep the terminal in place while scrolling')
  assert.ok(await field.evaluate((el) => el === document.activeElement), 'Dragging must keep the keyboard open')
  await terminal.getByRole('button', { name: 'Scroll to bottom' }).tap()
  await terminal.getByText('Waiting…', { exact: true }).waitFor()
  assert.equal(await firstLine(), latest)
  // Pinch zoom temporarily fits more rows. Restore normal zoom before dismissing the keyboard.
  for (const scale of [1.6, 1]) {
    await page.evaluate((scale) => {
      if (scale === 1) delete visualViewport.scale
      else Object.defineProperty(visualViewport, 'scale', { configurable: true, value: scale })
      visualViewport.dispatchEvent(new Event('resize'))
    }, scale)
    await page.waitForFunction(
      (zoomed) => document.querySelector('.xterm-screen').clientHeight > 340 === zoomed,
      scale !== 1,
    )
  }
  await terminal.getByRole('button', { name: 'Hide keyboard' }).tap()
  assert.ok(await field.evaluate((el) => el !== document.activeElement), 'Dismiss the keyboard on tap')
  await page.waitForFunction(() => document.querySelector('.xterm-screen').clientHeight > 340)
  const restored = await grid.boundingBox()
  const start = await firstLine()
  const rowHeight = restored.height / (await grid.locator('.xterm-rows > div').count())
  await swipe(page, grid, restored.y + restored.height / 2 + 3.5 * rowHeight)
  assert.equal(start - (await firstLine()), 3, 'The first drag after zoom must start from the visible rows')
  assert.ok(await field.evaluate((el) => el !== document.activeElement), 'Scrolling must keep the keyboard closed')
  await terminal.getByRole('button', { name: 'Show keyboard' }).tap()
  await terminal.getByRole('button', { name: 'Scroll to bottom' }).tap()
  assert.ok(await field.evaluate((el) => el === document.activeElement && !el.readOnly))
  // Clear moves the prompt to the first row. Withhold the shell echo while the browser reveals the input.
  await terminal.getByRole('button', { name: 'Clear terminal' }).tap()
  await page.keyboard.insertText('echo caféx')
  await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))))
  const cursor = await terminal.locator('.xterm-cursor').boundingBox()
  assert.ok(
    cursor.y >= frame.y && cursor.y + cursor.height <= frame.y + frame.height,
    'Clear hid the prompt before echo',
  )
  await page.keyboard.press('Backspace')
  await page.keyboard.press('Enter')
  await terminal.getByText('café', { exact: true }).waitFor()
  assert.equal(input.join(''), 'echo caféx\x7f\r', 'Send the text, Backspace and Enter exactly once')
  // Browser editing commands can mutate the textarea without issuing a keydown.
  await page.keyboard.insertText('x')
  await field.evaluate(() => {
    document.execCommand('delete')
    document.execCommand('insertLineBreak')
  })
  await terminal.getByText('café', { exact: true }).nth(1).waitFor()
  assert.equal(input.join(''), 'echo caféx\x7f\rx\x7f\r', 'Forward editing-only Backspace and Return once')
  await terminal.getByRole('button', { name: 'Restore terminal' }).tap()
  assert.ok(await original.evaluate((el) => el.isConnected && el !== document.activeElement))

  await terminal.getByRole('button', { name: 'Maximize terminal' }).tap()
  await terminal.getByRole('button', { name: 'Hide keyboard' }).tap()
  await terminal.getByRole('button', { name: 'Restore terminal' }).tap()
  await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))))
  assert.equal(await terminal.getAttribute('data-maximized'), null, 'Touch Restore reopened the keyboard')
  assert.ok(await original.evaluate((el) => el.isConnected && el !== document.activeElement))
  await keyboard.evaluate((controller) => controller.abort())

  await field.focus()
  for (const label of ['Maximize terminal', 'Restore terminal']) {
    await page.keyboard.press('Control+Shift+F6')
    assert.ok(await terminal.getByRole('button', { name: label }).evaluate((el) => el === document.activeElement))
    await page.keyboard.press('Enter')
    assert.ok(await field.evaluate((el) => el === document.activeElement), 'Return hardware keyboard focus to xterm')
  }
}

async function swipe(page, from, endY) {
  const client = await page.context().newCDPSession(page)
  try {
    const bounds = await from.boundingBox()
    const x = bounds.x + bounds.width / 2
    const startY = bounds.y + bounds.height / 2
    // Headless Chromium on Linux can synthesize a tap for a scroll gesture. Send the drag explicitly.
    const steps = 20
    for (let i = 0; i <= steps; i++) {
      const y = startY + ((endY - startY) * i) / steps
      await client.send('Input.dispatchTouchEvent', { type: i ? 'touchMove' : 'touchStart', touchPoints: [{ x, y }] })
    }
    // Stop at the edge without flinging past the inspector.
    await client.send('Input.dispatchTouchEvent', { type: 'touchCancel', touchPoints: [] })
    await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))))
  } finally {
    await client.detach()
  }
}

// A click would scroll the target into view even when the inspector traps touch gestures.
async function checkLandscapeSwipe(page, panel, terminal) {
  const workspace = await page.locator('.box-workspace').boundingBox()
  const selected = page.locator('.boxes-table tr.is-selected')
  const height = page.viewportSize().height
  await swipe(page, panel.locator('.box-id'), height - 1)
  const selection = await selected.boundingBox()
  const navigation = await panel.getByRole('button', { name: 'Close details' }).boundingBox()
  assert.ok(selection.y >= workspace.y, 'Swiping down from the inspector must reveal the selected Box')
  assert.ok(
    navigation.y >= workspace.y && navigation.y + navigation.height <= height,
    'Swiping down must reveal the inspector navigation',
  )
  await swipe(page, panel.locator('.box-panel-summary'), 0)
  const shell = await terminal.boundingBox()
  assert.ok(shell.y + shell.height <= height + 1, 'Swiping up must bring the terminal back into view')
}

export async function checkTerminal(browser, fleetUrl, checkAccessibility) {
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
    const controls = await terminal.getByRole('group', { name: 'Terminal controls' }).boundingBox()
    if (grid.y + grid.height > controls.y) failures.push(view + ' has controls above or over the output')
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
      .route('**/boxes/*/exec', (route) =>
        route.fulfill({ status: 403, json: { code: 'insufficient_balance', message: reason } }),
      )
    await page.goto(fleetUrl)
    await page.getByRole('link', { name: 'web-api', exact: true }).click()
    const panel = page.getByRole('complementary', { name: 'Box details' })
    await page.setViewportSize({ width: 320, height: 350 })
    await checkBoxSelection(page)
    await page.setViewportSize({ width: 375, height: 732 })
    await page.getByRole('link', { name: 'worker-3', exact: true }).tap()
    await panel.getByRole('button', { name: 'Terminal', exact: true }).tap()
    await checkLayout('Inspector')
    const row = await page.locator('.boxes-table tr.is-selected').boundingBox()
    const list = await page.locator('.box-scroll:has(.boxes-table)').boundingBox()
    const header = await page.locator('.boxes-table th').first().boundingBox()
    if (!list || !row || row.y < header.y + header.height || row.y + row.height > list.y + list.height + 1)
      failures.push('Opening the terminal clips the selected Box row')
    const screen = await terminal.locator('.xterm-screen').elementHandle()
    await page.setViewportSize({ width: 1280, height: 900 })
    await checkLayout('Desktop inspector')
    assert.ok(await screen.evaluate((node) => node.isConnected), 'Resizing must keep the original shell mounted')
    await page.setViewportSize({ width: 320, height: 740 })
    await checkLayout('Narrow inspector')
    await terminal.getByRole('button', { name: 'Maximize terminal' }).tap()
    await checkLayout('Maximized')
    await page.setViewportSize({ width: 740, height: 320 })
    await checkLayout('Landscape')
    await terminal.getByRole('button', { name: 'Restore terminal' }).tap()
    await checkLayout('Restored after rotation')
    const restored = await terminal.boundingBox()
    if (restored.y + restored.height > page.viewportSize().height + 1)
      failures.push('Restoring after rotation leaves the terminal below the viewport')
    await checkLandscapeSwipe(page, panel, terminal)
    await page.goto(new URL('boxes/mock-box-running/terminal', fleetUrl).href)
    await page.setViewportSize({ width: 1280, height: 900 })
    await checkLayout('Box page')

    const input = []
    await page.routeWebSocket(/\/executions\/shell\/attach/, (socket) => {
      // The first resize signals that xterm is ready for colored stdout.
      let sent = false
      socket.onMessage((message) => {
        if (Buffer.isBuffer(message)) {
          input.push(message.toString())
          if (message.toString() === '\r') socket.send(Buffer.from('\x01café\r\n'))
          return
        }
        if (sent) return
        sent = true
        const history = Array.from({ length: 64 }, (_, i) => `${i + 1}  Processing terminal output\r\n`).join('')
        socket.send(Buffer.from('\x01' + history + '\x1b[30;42m RUN \x1b[0m\r\n\x1b[2mWaiting…\x1b[0m\r\n'))
      })
    })
    await page.setViewportSize({ width: 320, height: 740 })
    await page.goto(new URL('agents/mock-box-running/codex_mockretry', fleetUrl).href)
    const command = 'npx vitest run src/retry.test.ts'
    const summary = page.locator('summary').filter({ hasText: command })
    const title = summary.getByText(command, { exact: true })
    await title.waitFor()
    await page.evaluate(() => document.fonts.ready)
    const collapsed = await title.boundingBox()
    await summary.press('Enter')
    await page.getByLabel('Output of ' + command).waitFor()
    if ((await title.boundingBox()).height <= collapsed.height) failures.push('Long command did not expand on mobile')
    assert.ok(await title.evaluate((el) => el.scrollWidth <= el.clientWidth), 'Expanded command fits on mobile')
    const showTerminal = page.getByRole('button', { name: 'Terminal', exact: true })
    await showTerminal.tap()
    await checkLayout('Agent on mobile')
    await page.setViewportSize({ width: 1280, height: 900 })
    await checkLayout('Agent')

    await page
      .context()
      .route('**/boxes/mock-box-running/exec', (route) => route.fulfill({ json: { execution_id: 'shell' } }))
    await page.context().route('**/attach-tickets', (route) => route.fulfill({ json: { ticket: 'mock' } }))
    await terminal.getByRole('button', { name: 'Reconnect' }).click()
    await terminal.getByText('RUN', { exact: true }).waitFor()
    await terminal.getByText('Waiting…', { exact: true }).waitFor()
    await checkPhoneInput(page, terminal, input)
    await page.setViewportSize({ width: 1280, height: 900 })
    await checkAccessibility(page, 'agent-terminal')
    const frame = await terminal.boundingBox()
    assert.equal(frame.width, (await page.getByRole('main').boundingBox()).width)
    const grid = terminal.locator('.xterm-screen')
    const original = await grid.elementHandle()
    const bounds = await grid.boundingBox()
    const controls = await terminal.getByRole('group', { name: 'Terminal controls' }).boundingBox()
    assert.ok(bounds.y + bounds.height <= controls.y, 'Keep the controls below the last row')
    const ink = () => terminal.locator('.xterm-rows').evaluate((rows) => getComputedStyle(rows).color)
    const darkInk = await ink()
    await page.getByRole('button', { name: /Open profile menu/ }).click()
    await page.getByRole('menuitemradio', { name: 'Use light theme' }).click()
    await page.keyboard.press('Escape')
    await page.locator('html.light').waitFor()
    await page.getByRole('menu').waitFor({ state: 'hidden' })
    await page.getByRole('main').evaluate((main) =>
      Promise.allSettled(
        main
          .getAnimations({ subtree: true })
          .filter((a) => a instanceof CSSTransition)
          .map((a) => a.finished),
      ),
    )
    assert.notEqual(await ink(), darkInk, 'Terminal foreground follows the theme')
    await checkAccessibility(page, 'agent-terminal-light')
    await page.getByRole('button', { name: 'Chat', exact: true }).tap()
    await terminal.waitFor({ state: 'hidden' })
    await showTerminal.tap()
    assert.ok(
      await grid.evaluate((node, previous) => node === previous, original),
      'Switch views without replacing xterm',
    )
    await terminal.getByRole('button', { name: 'Maximize terminal' }).tap()
    assert.deepEqual(await terminal.boundingBox(), { x: 0, y: 0, ...page.viewportSize() })
    await terminal.getByRole('button', { name: 'Restore terminal' }).tap()
    assert.deepEqual(await terminal.boundingBox(), frame)
    assert.deepEqual(failures, [], 'Terminal layout')
  } finally {
    await page.close()
  }
}
