/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'

// A locator tap can scroll a clipped button into view. Test the actual hit target first.
function hitCenter(button) {
  const rect = button.getBoundingClientRect()
  const x = rect.x + rect.width / 2
  const y = rect.y + rect.height / 2
  return button.contains(document.elementFromPoint(x, y)) ? { x, y } : null
}

async function checkNewBox(page) {
  const dialog = page.getByRole('dialog', { name: 'New Box' })
  const name = dialog.getByRole('textbox', { name: 'Name', exact: true })
  const cancel = dialog.getByRole('button', { name: 'Cancel' })
  const open = page.getByRole('button', { name: 'New Box' })
  await page.setViewportSize({ width: 568, height: 481 })
  await open.tap()
  await name.fill('!test')
  const error = dialog.getByText(/Start with a letter/)
  await error.waitFor()
  const input = await name.elementHandle()
  const scrolls = (el) => el.scrollHeight > el.clientHeight && getComputedStyle(el).overflowY === 'auto'
  for (const height of [481, 480, 481]) {
    await page.setViewportSize({ width: 568, height })
    assert.ok(await input.evaluate((el) => el === document.activeElement), `Name lost focus at ${height}px`)
    assert.equal(await name.inputValue(), '!test')
    assert.equal(await name.getAttribute('aria-invalid'), 'true')
    assert.ok(await error.isVisible())
    assert.equal(await dialog.evaluate(scrolls), height === 480, `New Box dialog scrolling at ${height}px`)
    assert.equal(
      await dialog.locator('.form-dialog-body').evaluate(scrolls),
      height > 480,
      `New Box fields at ${height}px`,
    )
    if (height > 480) assert.ok(await cancel.evaluate(hitCenter), 'New Box footer is hidden')
  }
  await page.keyboard.press('Escape')
  await dialog.waitFor({ state: 'hidden' })

  for (const [width, height] of [
    [375, 667],
    [768, 480],
    [1280, 481],
  ]) {
    await page.setViewportSize({ width, height })
    await open.press('Enter')
    await name.waitFor()
    // Bound the walk so a focus loop fails instead of hanging the suite.
    let reachedCancel = false
    for (let step = 0; step < 40 && !reachedCancel; step++) {
      await page.keyboard.press('Tab')
      assert.ok(await dialog.evaluate((el) => el.contains(document.activeElement)), 'Tab escaped New Box')
      reachedCancel = await cancel.evaluate((el) => el.matches(':focus-visible'))
    }
    assert.ok(reachedCancel, `Tab missed Cancel at ${width}×${height}`)
    assert.ok(await cancel.evaluate(hitCenter), `Focused Cancel is obscured at ${width}×${height}`)
    await page.keyboard.press('Escape')
    await dialog.waitFor({ state: 'hidden' })
  }
}

async function checkSwipe(page, client, dialog) {
  const cancel = dialog.getByRole('button', { name: 'Cancel', exact: true })
  await page.setViewportSize({ width: 568, height: 216 })
  async function scrollToActions() {
    await dialog.evaluate((el) => (el.scrollTop = 0))
    assert.equal(await cancel.evaluate(hitCenter), null, 'Cancel must start out of reach')
    const touch = (type, y) => client.send('Input.dispatchTouchEvent', { type, touchPoints: y ? [{ x: 180, y }] : [] })
    // One slow swipe travels less than the dialog's remaining height.
    for (let i = 0; i < 2; i++) {
      await touch('touchStart', 180)
      for (let y = 170; y >= 30; y -= 10) await touch('touchMove', y)
      await touch('touchEnd')
    }
  }
  await dialog.evaluate((el) => (el.style.overflowY = 'hidden'))
  try {
    await scrollToActions()
    assert.equal(await dialog.evaluate((el) => el.scrollTop), 0)
    assert.equal(await cancel.evaluate(hitCenter), null)
  } finally {
    await dialog.evaluate((el) => el.style.removeProperty('overflow-y'))
  }
  await scrollToActions()
  await page.waitForFunction(
    (el) => el.scrollTop > 0 && el.scrollTop + el.clientHeight >= el.scrollHeight - 1,
    await dialog.elementHandle(),
  )
  const center = await cancel.evaluate(hitCenter)
  assert.ok(center, 'Swipe did not reveal Cancel')
  await page.touchscreen.tap(center.x, center.y)
  await dialog.waitFor({ state: 'hidden' })
}

export async function checkMobileViewport(browser, fleetUrl) {
  const page = await browser.newPage({
    viewport: { width: 402, height: 764 },
    isMobile: true,
    hasTouch: true,
    reducedMotion: 'reduce',
  })
  page.setDefaultTimeout(15000)
  const client = await page.context().newCDPSession(page)
  const failures = []
  // A normal headless resize keeps the small and dynamic heights equal.
  // Navigation and viewport changes reset this emulation override.
  async function collapseToolbar() {
    await page.evaluate(() => document.fonts.ready)
    await client.send('Emulation.setSmallViewportHeightDifferenceOverride', { difference: 76 })
  }
  async function checkBottom(label, locator) {
    const bounds = await locator.boundingBox()
    const bottom = Math.round(bounds.y + bounds.height)
    if (Math.abs(bottom - page.viewportSize().height) > 1) failures.push(`${label} ends at ${bottom}px`)
  }
  async function checkDialogAction(dialog, name) {
    const action = dialog.getByRole('button', { name, exact: true })
    await action.waitFor()
    // Playwright can scroll overflow:hidden ancestors that a finger cannot.
    await dialog.evaluate((el) => {
      if (['auto', 'scroll'].includes(getComputedStyle(el).overflowY)) el.scrollTop = el.scrollHeight
    })
    const bounds = await dialog.boundingBox()
    const rect = await action.boundingBox()
    const bottom = Math.min(bounds.y + bounds.height, page.viewportSize().height)
    if (rect.y < Math.max(0, bounds.y) || rect.y + rect.height > bottom) failures.push(`${name} is clipped`)
  }

  try {
    const url = new URL(fleetUrl)
    url.searchParams.set('pageSize', '10')
    await page.goto(url.href)
    await checkNewBox(page)
    await page.setViewportSize({ width: 402, height: 764 })
    const name = 'ci-job-0123456789abcdef0123456789abcdef'
    await page.getByRole('button', { name: 'New Box' }).click()
    await page.getByRole('textbox', { name: 'Name', exact: true }).fill(name)
    await page.getByRole('button', { name: 'Create Box', exact: true }).click()
    await page.getByRole('heading', { name, exact: true }).waitFor()
    await page.goBack()
    await page.getByText('Page 1 of 2').waitFor()
    await page.getByRole('table', { name: 'Boxes' }).getByRole('link', { name }).tap()
    const panel = page.getByRole('complementary', { name: 'Box details' })
    await panel.getByRole('button', { name: 'Terminal', exact: true }).waitFor()
    await collapseToolbar()
    await checkBottom('Boxes', page.getByRole('main'))
    for (const [width, height] of [
      [402, 688],
      [375, 665],
      [320, 764],
    ]) {
      await page.setViewportSize({ width, height })
      const heading = panel.getByRole('heading', { name })
      if (await heading.evaluate((el) => el.scrollWidth > el.clientWidth)) failures.push('Box name overflows')
      const nameLink = heading.getByRole('link', { name, exact: true })
      const clipped = await nameLink.evaluate((el) => {
        if (el.scrollWidth > el.clientWidth || el.scrollHeight > el.clientHeight) return true
        // An ancestor can clip the link without changing the link's own dimensions.
        return new Promise((resolve) => {
          const observer = new IntersectionObserver(([entry]) => {
            observer.disconnect()
            resolve(entry.intersectionRatio < 1)
          })
          observer.observe(el)
        })
      })
      if (clipped) failures.push(`Box name is clipped at ${width}×${height}`)
      for (const action of ['Copy Box ID', 'Terminal', 'Stop']) {
        const button = panel.getByRole('button', { name: action, exact: true })
        const fits = await button.evaluate((el) => {
          const rect = el.getBoundingClientRect()
          return (
            rect.bottom <= Math.min(innerHeight, el.closest('aside').getBoundingClientRect().bottom) &&
            rect.left >= 0 &&
            rect.right <= innerWidth
          )
        })
        if (!fits) failures.push(`${action} is clipped at ${width}×${height}`)
      }
    }

    await page.setViewportSize({ width: 1024, height: 768 })
    await collapseToolbar()
    await checkBottom('Sidebar', page.locator('.workspace-navigation'))

    await page.setViewportSize({ width: 568, height: 320 })
    await page.goto(new URL('audit?preview=fleet', fleetUrl).href)
    const event = page.getByRole('button', { name: /^View details for/ }).first()
    for (const filter of ['All resources', 'Box']) {
      if (filter === 'Box') {
        await page.getByRole('combobox', { name: 'Resource type' }).tap()
        const [filtered] = await Promise.all([
          page.waitForResponse((response) => new URL(response.url()).searchParams.get('targetType') === 'box'),
          page.getByRole('option', { name: 'Box', exact: true }).tap(),
        ])
        assert.ok(filtered.ok(), 'The Box audit filter request failed')
      }
      await event.waitFor({ state: 'attached' })
      await event.evaluate((button) => button.scrollIntoView({ block: 'center' }))
      const center = await event.evaluate(hitCenter)
      assert.ok(center, `Organization audit events are unreachable in landscape (${filter})`)
      await page.touchscreen.tap(center.x, center.y)
      const details = page.getByRole('dialog', { name: filter === 'Box' ? /\bbox$/i : undefined })
      await details.getByText('Event ID', { exact: true }).waitFor()
      await page.keyboard.press('Escape')
      await details.waitFor({ state: 'hidden' })
    }

    for (const [route, title, submit] of [
      ['domains', 'Request domain', 'Request domain'],
      ['keys', 'New API key', 'Create API key'],
      ['apps', 'New app', 'Start building'],
      ['members', 'Invite member', 'Invite'],
    ]) {
      await page.setViewportSize({ width: 568, height: 285 })
      await page.goto(new URL(route + '?preview=fleet', fleetUrl).href)
      await page.getByRole('button', { name: title, exact: true }).click()
      const dialog = page.getByRole('dialog', { name: title })
      await dialog.waitFor()
      await collapseToolbar()
      if (route === 'members') {
        const email = dialog.getByRole('textbox', { name: 'Email' })
        if (await email.evaluate((el) => el.form.clientHeight < el.offsetHeight))
          failures.push('Email field is clipped')
      }
      await checkDialogAction(dialog, submit)
      if (route === 'domains') await checkSwipe(page, client, dialog)
    }

    await page.setViewportSize({ width: 320, height: 640 })
    await page.goto(new URL('apps/demo-shop?preview=fleet&tab=auth&section=methods', fleetUrl).href)
    await page.getByRole('button', { name: /GitHub.*Ready/ }).click()
    const signIn = page.getByRole('dialog', { name: 'GitHub sign-in' })
    await signIn.getByRole('switch', { name: 'Use BoxLite-managed keys' }).click()
    await checkDialogAction(signIn, 'Save')

    await page.setViewportSize({ width: 402, height: 764 })
    for (const path of ['/settings/ci/callback', '/auth-error.html', '/logout']) {
      await page.goto(new URL(path, fleetUrl).href)
      await page.getByRole('heading', { level: 1 }).waitFor()
      await collapseToolbar()
      const card = page.locator(path === '/settings/ci/callback' ? 'main > div' : 'main')
      const bounds = await card.boundingBox()
      if (Math.abs(bounds.y * 2 + bounds.height - page.viewportSize().height) > 2)
        failures.push(`${path} is off center`)
    }
    assert.deepEqual(failures, [], 'Mobile browser toolbar layout')
  } finally {
    await page.close()
  }
}
