/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'

// MSW serves the fleet before Playwright routes see it. Pause only the matching
// request's reply port so the real handler, response body and polling timer run.
function interceptReplies() {
  const holds = new Map()
  window.holdBoxReply = (path) => {
    const pending = {}
    holds.set(path, pending)
    return pending
  }
  navigator.serviceWorker.addEventListener('message', ({ data, ports }) => {
    if (data?.type !== 'REQUEST') return
    const url = new URL(data.payload.url)
    if (url.searchParams.get('limit') === '1') return
    for (const [path, pending] of holds) {
      if (!url.pathname.endsWith(path)) continue
      holds.delete(path)
      const [port] = ports
      const send = port.postMessage.bind(port)
      port.postMessage = (...args) => {
        pending.release = () => send(...args)
      }
      break
    }
  })
}

async function holdReply(page, path) {
  const reply = await page.evaluateHandle((path) => window.holdBoxReply(path), path)
  return {
    wait: () => page.waitForFunction((pending) => !!pending.release, reply),
    release: () => reply.evaluate((pending) => pending.release()),
  }
}

async function assertLocked(button) {
  assert.ok(
    await button.evaluate((node) => node.isConnected && node.disabled && document.activeElement === document.body),
    'The original button must stay disabled with focus on the body',
  )
}

async function pollWithFocus(page, button, whileLocked) {
  const poll = await holdReply(page, '/box/paginated')
  await button.focus()
  const original = await button.elementHandle()
  assert.ok(await original.evaluate((node) => document.activeElement === node))
  await poll.wait()
  await page.waitForFunction((node) => node.disabled, original)
  await assertLocked(original)
  await whileLocked?.(original)
  await poll.release()
  await page.waitForFunction((node) => node.isConnected && !node.disabled, original)
  return original.evaluate((node) => {
    if (document.activeElement === node) return 'original button'
    return document.activeElement.tagName
  })
}

async function beginStart(page, start) {
  const operation = await holdReply(page, '/boxes/mock-box-stopped/start')
  const original = await start.and(page.locator(':enabled')).elementHandle()
  await original.press('Enter')
  await operation.wait()
  // A poll may already have mounted a replacement Start button.
  await page.waitForFunction((node) => !node.isConnected, original)
  return operation
}

async function checkStartFinishesFirst(page, start, next) {
  const operation = await beginStart(page, start)
  // Let one poll restore the stopped row, then hold the next poll.
  const row = page.getByRole('row').filter({ hasText: 'batch-worker' })
  const rowStart = await row.getByRole('button', { name: 'Start', exact: true, disabled: true }).elementHandle()
  const afterPoll = await pollWithFocus(page, next, async (original) => {
    await operation.release()
    // The inert row's native button tracks only the operation, including its transition.
    await page.waitForFunction((node) => node.isConnected && !node.disabled, rowStart)
    assert.ok(await start.isDisabled(), 'Completing Start must not unlock the inspector during polling')
    await assertLocked(original)
  })
  assert.equal(afterPoll, 'original button', 'Next Box must regain focus after the last lock clears')
  assert.ok(await start.isEnabled())
}

export async function checkInspectorFocus(browser, fleetUrl) {
  const page = await browser.newPage({ reducedMotion: 'reduce' })
  page.setDefaultTimeout(15000)
  try {
    await page.addInitScript(interceptReplies)
    await page.goto(fleetUrl)
    const panel = page.getByRole('complementary', { name: 'Box details' })
    const terminal = panel.getByRole('button', { name: 'Terminal', exact: true })
    await terminal.waitFor()
    const afterRefresh = await pollWithFocus(page, terminal)
    const afterLeavingSearch = await pollWithFocus(page, terminal, async () => {
      const search = page.getByLabel('Search by name or ID')
      await search.focus()
      assert.ok(await search.evaluate((input) => document.activeElement === input))
      await search.blur()
    })

    await page.getByRole('link', { name: 'batch-worker', exact: true }).click()
    await page.waitForURL((url) => url.searchParams.get('box') === 'mock-box-stopped')
    const start = panel.getByRole('button', { name: 'Start', exact: true })
    const enabledStart = start.and(page.locator(':enabled'))
    const next = panel.getByRole('button', { name: 'Next Box' })
    await enabledStart.waitFor()
    const afterSwitching = await pollWithFocus(page, next, async (original) => {
      await page.goBack()
      await panel.getByRole('heading', { name: 'web-api', exact: true }).waitFor()
      await assertLocked(original)
      await page.goForward()
      await panel.getByRole('heading', { name: 'batch-worker', exact: true }).waitFor()
      await assertLocked(original)
    })
    assert.equal(afterSwitching, 'BODY', 'Returning to the same Box must not revive a cancelled focus return')

    // A poll brings back the stopped row while Start is still in flight.
    const firstStart = await beginStart(page, start)
    await start.and(page.locator(':disabled')).waitFor()
    await next.and(page.locator(':enabled')).waitFor()
    assert.ok(await page.evaluate(() => document.activeElement === document.body))
    await firstStart.release()
    await enabledStart.waitFor()
    assert.ok(await page.evaluate(() => document.activeElement === document.body), 'Start must not reclaim focus')

    const secondStart = await beginStart(page, start)
    const duringStart = await pollWithFocus(page, next)
    assert.ok(await start.isDisabled(), 'Polling must not unlock a pending operation')
    await secondStart.release()
    await enabledStart.waitFor()
    const afterStart = await next.evaluate((node) => document.activeElement === node)
    assert.deepEqual(
      { afterRefresh, afterLeavingSearch, duringStart, afterStart },
      { afterRefresh: 'original button', afterLeavingSearch: 'BODY', duringStart: 'original button', afterStart: true },
    )
    await checkStartFinishesFirst(page, start, next)
  } finally {
    await page.close()
  }
}
