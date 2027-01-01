/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'

export async function checkBoxSelection(page) {
  const panel = page.getByRole('complementary', { name: 'Box details' })
  const list = page.locator('.box-collection')
  await panel.getByRole('heading', { name: 'web-api' }).waitFor()
  assert.equal(await panel.locator('[data-chart]').count(), 0)
  assert.doesNotMatch(await panel.innerText(), /Overview|Metrics|Usage|Audit|Attached secrets|Configuration/)
  const [bar, rows] = await Promise.all([panel.boundingBox(), list.boundingBox()])
  assert.ok(rows && rows.height > 0, 'Selecting a Box must leave the list visible')
  assert.ok(await list.locator('.box-scroll:visible').count(), 'Keep the collection scrollable on short screens')
  assert.ok(bar && rows.y + rows.height <= bar.y, 'Box actions must sit below the list and pagination')
  assert.equal(bar.width, rows.width)
  assert.ok(bar.height <= rows.height, 'Quick actions must leave room for browsing')
  if (rows.width >= 800) {
    assert.equal(await page.locator('.boxes-table th:visible').count(), 7, 'Keep all six fields and row actions')
  }
}

export async function checkInlineTerminal(page) {
  const { width, height } = page.viewportSize()
  const panel = page.getByRole('complementary', { name: 'Box details' })
  const terminal = panel.getByRole('region', { name: 'Box terminal' })
  const list = page.locator('.box-collection')
  const before = await list.boundingBox()
  await panel.getByRole('button', { name: 'Terminal', exact: true }).click()
  await terminal.waitFor()
  const rows = await list.boundingBox()
  const inspector = await panel.boundingBox()
  const actions = await panel.getByRole('button', { name: 'Close terminal' }).boundingBox()
  const shell = await terminal.boundingBox()
  assert.ok(rows && rows.width === before.width, 'Opening Terminal must keep the full list width')
  assert.ok(rows.y + rows.height <= inspector.y, 'Box details must stay below the list')
  assert.ok(actions.y + actions.height <= shell.y, 'Keep the actions above the shell')
  assert.equal(shell.width, rows.width)
  assert.ok(shell.height >= height / 2, 'Give the open terminal at least half the screen height')
  assert.ok(shell.y + shell.height <= height + 1, 'The terminal controls must be in reach')
  await terminal.getByRole('button', { name: 'Maximize terminal' }).click()
  assert.deepEqual(await terminal.boundingBox(), { x: 0, y: 0, width, height })
  await terminal.getByRole('button', { name: 'Restore terminal' }).click()
  await panel.getByRole('button', { name: 'Close terminal' }).click()
  assert.equal(await terminal.count(), 0)
  await checkBoxSelection(page)
  return terminal
}

export async function checkBoxOverview(page) {
  const secrets = page.getByRole('region', { name: 'Attached secrets' })
  await secrets.getByText('api.openai.com').waitFor()
  await secrets.getByText('Authorization').waitFor()
  await page.getByText('Read-only', { exact: true }).waitFor()
  await page.getByText('Usage', { exact: true }).waitFor()
  assert.equal(await page.locator('.box-metric svg').count(), 2)
}

async function checkShortList(browser, fleetUrl) {
  const page = await browser.newPage({ viewport: { width: 320, height: 350 }, hasTouch: true })
  page.setDefaultTimeout(5000)
  try {
    const url = new URL(fleetUrl)
    url.searchParams.set('pageSize', '10')
    url.searchParams.set('box', 'mock-box-running')
    await page.goto(url.href)
    await checkBoxSelection(page)
    const list = page.locator('.box-collection')
    const scroll = list.locator('.box-scroll:visible')
    const names = scroll.getByRole('link')
    const panel = page.getByRole('complementary', { name: 'Box details' })
    for (const [index, direction] of [
      [1, 'Next'],
      [2, 'Previous'],
    ]) {
      await list.getByText(`Page ${index} of 2`).waitFor()
      const last = names.last()
      const name = await last.innerText()
      await last.scrollIntoViewIfNeeded()
      assert.ok(await scroll.evaluate((node) => node.scrollTop > 0), 'Scroll to the last Box on each page')
      const header = await list.locator('th:visible').first().boundingBox()
      const row = await last.boundingBox()
      assert.ok(row.y >= header.y + header.height, 'The sticky header must leave the last Box reachable')
      await last.tap()
      await panel.getByRole('link', { name, exact: true }).waitFor()
      await list.getByRole('button', { name: direction, exact: true }).tap()
    }
    await list.getByText('Page 1 of 2').waitFor()
    await list.getByRole('link', { name: 'web-api', exact: true }).waitFor()
  } finally {
    await page.close()
  }
}

async function checkBoxTimestamps(browser, fleetUrl) {
  const page = await browser.newPage({ locale: 'zh-TW', timezoneId: 'Asia/Taipei' })
  page.setDefaultTimeout(10000)
  try {
    // The local date is one day ahead of UTC. The first audit event is three minutes old.
    await page.clock.setFixedTime(new Date('2026-12-14T23:45:12Z'))
    await page.goto(new URL('boxes/mock-box-running?preview=fleet', fleetUrl).href)
    const metrics = page.locator('.box-metric')
    await metrics.last().waitFor()
    const titles = await metrics.evaluateAll((nodes) => nodes.map((node) => node.title))

    await page.goto(new URL('boxes/mock-box-running/audit?preview=fleet', fleetUrl).href)
    const viewDetails = page.getByRole('button', { name: 'View details' }).first()
    const rowTime = page.getByRole('cell').first()
    await viewDetails.waitFor()
    const event = '12/15/2026, 7:42:12 AM'
    const row = await rowTime.innerText()
    await viewDetails.click()
    const details = await page.getByRole('dialog').innerText()
    assert.deepEqual(titles, ['12/15/2026, 7:45:12 AM', '12/15/2026, 7:45:12 AM'])
    assert.ok(row.includes(event), row)
    assert.ok(details.includes(event), details)

    await page.goto(new URL('audit?preview=fleet', fleetUrl).href)
    await viewDetails.waitFor()
    const local = await page.evaluate(() => new Date(Date.now() - 3 * 60_000).toLocaleString())
    assert.ok((await rowTime.innerText()).includes(local), 'Organization Audit keeps the browser locale')
  } finally {
    await page.close()
  }
}

export async function checkBoxOpening(browser, fleetUrl) {
  await checkBoxTimestamps(browser, fleetUrl)
  await checkShortList(browser, fleetUrl)
  const page = await browser.newPage({ viewport: { width: 1280, height: 830 } })
  page.setDefaultTimeout(10000)
  const documents = []
  const detailRequests = []
  page.on('request', (request) => {
    const path = new URL(request.url()).pathname
    if (request.resourceType() === 'document') documents.push(path)
    if (
      path.endsWith('/metrics/history') ||
      path.endsWith('/secret-bindings') ||
      path.includes('/audit/organizations/')
    )
      detailRequests.push(path)
  })
  try {
    const url = new URL(fleetUrl)
    url.searchParams.set('q', 'web')
    url.searchParams.set('box', 'mock-box-running')
    const panel = page.getByRole('complementary', { name: 'Box details' })
    const heading = page.getByRole('heading', { name: 'web-api', level: 1 })
    const selected = panel.getByRole('link', { name: 'web-api' })
    for (const reduced of [false, true]) {
      await page.emulateMedia({ reducedMotion: reduced ? 'reduce' : 'no-preference' })
      documents.length = detailRequests.length = 0
      await page.goto(url.href)
      await selected.waitFor()
      await checkBoxSelection(page)
      await page.evaluate(() => {
        window.boxEntrances = []
        document.addEventListener('animationstart', (event) => {
          if (event.target.matches('.page-container')) window.boxEntrances.push(event.animationName)
        })
      })
      assert.deepEqual(detailRequests, [])
      const link = reduced ? selected : panel.getByRole('link', { name: 'Open full page' })
      await link.press('Enter')
      await heading.waitFor()
      assert.deepEqual(documents, ['/dashboard/boxes'])
      assert.ok(await heading.evaluate((node) => node === document.activeElement))
      await checkBoxOverview(page)
      if (!reduced) await page.waitForFunction(() => window.boxEntrances.length)
      const expected = reduced ? 0 : 1
      assert.equal(await page.evaluate(() => window.boxEntrances.length), expected)
      await page.goBack()
      await selected.waitFor()
      assert.equal(await page.getByLabel('Search by name or ID').inputValue(), 'web')
      await page.goForward()
      await heading.waitFor()
      await checkBoxOverview(page)
      assert.equal(await page.evaluate(() => window.boxEntrances.length), expected)
      assert.deepEqual(documents, ['/dashboard/boxes'])
    }
  } finally {
    await page.close()
  }
}
