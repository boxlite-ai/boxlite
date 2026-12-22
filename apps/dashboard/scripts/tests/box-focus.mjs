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

async function pollWithFocus(page, button, moveToSearch = false) {
  const poll = await holdReply(page, '/box/paginated')
  await button.focus()
  const original = await button.elementHandle()
  assert.ok(await original.evaluate((node) => document.activeElement === node))
  await poll.wait()
  await page.waitForFunction((node) => node.disabled, original)
  assert.ok(await page.evaluate(() => document.activeElement === document.body), 'Chromium must blur the button')
  if (moveToSearch) {
    const search = page.getByLabel('Search by name or ID')
    await search.focus()
    assert.ok(await search.evaluate((input) => document.activeElement === input))
    await search.blur()
  }
  await poll.release()
  await page.waitForFunction((node) => node.isConnected && !node.disabled, original)
  return original.evaluate((node) => {
    if (document.activeElement === node) return 'original button'
    return document.activeElement.tagName
  })
}

async function beginStart(page, start) {
  const operation = await holdReply(page, '/boxes/mock-box-stopped/start')
  await start.and(page.locator(':enabled')).press('Enter')
  await operation.wait()
  await start.waitFor({ state: 'detached' })
  return async () => {
    await operation.release()
    await start.and(page.locator(':enabled')).waitFor()
  }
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
    const afterLeavingSearch = await pollWithFocus(page, terminal, true)

    await page.getByRole('link', { name: 'batch-worker', exact: true }).click()
    const start = panel.getByRole('button', { name: 'Start', exact: true })
    const next = panel.getByRole('button', { name: 'Next Box' })

    // A poll brings back the stopped row while Start is still in flight.
    const finishStart = await beginStart(page, start)
    await start.and(page.locator(':disabled')).waitFor()
    await next.and(page.locator(':enabled')).waitFor()
    assert.ok(await page.evaluate(() => document.activeElement === document.body))
    await finishStart()
    assert.ok(await page.evaluate(() => document.activeElement === document.body), 'Start must not reclaim focus')

    const finishSecondStart = await beginStart(page, start)
    const duringStart = await pollWithFocus(page, next)
    assert.ok(await start.isDisabled(), 'Polling must not unlock a pending operation')
    await finishSecondStart()
    const afterStart = await next.evaluate((node) => document.activeElement === node)
    assert.deepEqual(
      { afterRefresh, afterLeavingSearch, duringStart, afterStart },
      { afterRefresh: 'original button', afterLeavingSearch: 'BODY', duringStart: 'original button', afterStart: true },
    )
  } finally {
    await page.close()
  }
}
