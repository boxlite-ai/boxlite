/* Copyright 2027 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'

export async function checkDialogReturn(page, base, failures) {
  const dialog = page.getByRole('dialog')
  const close = dialog.getByRole('button', { name: 'Close', exact: true })
  const gear = page.getByRole('button', { name: 'Auth settings' })
  const connect = page.getByRole('button', { name: 'Connect a registry', exact: true })
  const update = page.getByRole('button', { name: /Update the credential for ghcr\.io/ })

  async function checkFocus(control, message) {
    try {
      await control.and(page.locator(':focus')).waitFor({ timeout: 1500 })
    } catch (error) {
      if (error.name !== 'TimeoutError') throw error
      failures.push(message)
    }
  }

  async function dismiss(action, target, label) {
    await dialog.waitFor()
    if (action === 'Escape') await page.keyboard.press('Escape')
    else await close.click()
    await dialog.waitFor({ state: 'hidden' })
    await checkFocus(target, label + ' lost focus after ' + action)
  }

  async function followPullError() {
    await page.goto(new URL('boxes/mock-box-private?preview=fleet', base).href)
    await page.getByRole('link', { name: /Connect a registry for quay\.io/ }).press('Enter')
    assert.equal(await dialog.getByLabel('Registry', { exact: true }).inputValue(), 'quay.io')
  }

  for (const [width, reducedMotion] of [
    [1280, 'no-preference'],
    [320, 'reduce'],
  ]) {
    await page.setViewportSize({ width, height: 820 })
    await page.emulateMedia({ reducedMotion })
    await page.goto(new URL('apps/demo-shop?preview=fleet&tab=auth&section=methods', base).href)
    for (const action of ['Escape', 'Close']) {
      await gear.press('Enter')
      await dialog.waitFor()
      await checkFocus(close, 'Auth settings opened without focus at ' + width)
      await dismiss(action, gear, 'Auth settings at ' + width)
    }

    for (const action of ['Escape', 'Close']) {
      await followPullError()
      await dismiss(action, connect, 'Private pull link at ' + width)
    }
    await connect.press('Enter')
    await dismiss('Escape', connect, 'Connect at ' + width)
    await update.press('Enter')
    await dismiss('Close', update, 'Update at ' + width)
  }

  await followPullError()
  // Move to the filter as soon as the background unlocks, before deferred focus restoration.
  const filter = page.locator('[aria-label="Filter registries"]:enabled')
  await filter.evaluate((input) => {
    const observer = new MutationObserver(() => {
      if (input.closest('[inert]')) return
      observer.disconnect()
      input.focus()
    })
    observer.observe(document.body, { subtree: true, attributeFilter: ['inert'] })
  })
  await page.keyboard.press('Escape')
  await dialog.waitFor({ state: 'hidden' })
  await page.evaluate(() => new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done))))
  await checkFocus(filter, 'Closing the registry dialog stole focus from the filter')
}
