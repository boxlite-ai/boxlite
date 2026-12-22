/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'

export async function checkPanelRetry(page, width) {
  await page.getByRole('link', { name: 'web-api', exact: true }).click()
  const panel = page.getByRole('complementary', { name: 'Box details' })
  if (width >= 665) await panel.getByRole('button', { name: 'Expand details' }).click()
  await panel.getByRole('button', { name: 'Terminal', exact: true }).click()
  const terminal = panel.getByRole('region', { name: 'Box terminal' })
  const session = await terminal.elementHandle()

  // Simulate navigating to a search while the mock list endpoint is unavailable.
  await page.evaluate(() => {
    const url = new URL(location.href)
    url.searchParams.set('preview', 'resource-error')
    url.searchParams.set('q', 'web')
    history.replaceState(history.state, '', url)
    dispatchEvent(new PopStateEvent('popstate', { state: history.state }))
  })
  const retry = page.getByText('Retry', { exact: true })
  await retry.waitFor({ state: 'attached' })
  assert.ok(await retry.isVisible(), 'Retry must stay visible with a full-width inspector at ' + width)
  await page.evaluate(() => {
    const url = new URL(location.href)
    url.searchParams.set('preview', 'fleet')
    history.replaceState(history.state, '', url)
  })
  await retry.click()
  await page.locator('.boxes-table .box-name[title="web-api"]').waitFor({ state: 'attached' })
  assert.equal(await retry.count(), 0)
  assert.ok(await terminal.evaluate((node, previous) => node === previous, session))
}
