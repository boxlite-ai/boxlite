/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'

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
    await event.waitFor({ state: 'attached' })
    const reachable = await event.evaluate((button) => {
      button.scrollIntoView({ block: 'center' })
      const rect = button.getBoundingClientRect()
      return button.contains(document.elementFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2))
    })
    if (!reachable) failures.push('Organization audit events are unreachable in landscape')

    await page.setViewportSize({ width: 568, height: 285 })
    for (const [route, title, submit] of [
      ['domains', 'Request domain', 'Request domain'],
      ['keys', 'New API key', 'Create API key'],
      ['apps', 'New app', 'Start building'],
      ['members', 'Invite member', 'Invite'],
    ]) {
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
