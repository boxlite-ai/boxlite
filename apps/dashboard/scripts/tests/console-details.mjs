/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'
import { createRequire } from 'node:module'
import { checkDialogReturn } from './dialog-return.mjs'

const require = createRequire(import.meta.url)
const phone = { width: 320, height: 740 }
const desktop = { width: 1280, height: 900 }

async function fitsPanel(control) {
  return control.evaluate((node) => {
    const rect = node.getBoundingClientRect()
    for (let parent = node.parentElement; parent; parent = parent.parentElement) {
      if (getComputedStyle(parent).overflowX === 'visible') continue
      const left = parent.getBoundingClientRect().left + parent.clientLeft
      if (rect.left < left - 1 || rect.right > left + parent.clientWidth + 1) return false
    }
    return rect.left >= 0 && rect.right <= document.documentElement.clientWidth + 1
  })
}

async function checkReturnFocus(trigger, failures) {
  try {
    await trigger.and(trigger.page().locator(':focus')).waitFor({ timeout: 1500 })
  } catch (error) {
    if (error.name !== 'TimeoutError') throw error
    failures.push('Cancel lost focus on ' + (await trigger.getAttribute('aria-label')))
  }
}

async function checkRepositories(page, base, failures) {
  await page.goto(new URL('ci/connects?preview=ci-repositories', base).href)
  await page.getByRole('button', { name: 'Repositories for demo-developer' }).click()
  const region = page.getByRole('region', { name: 'Installed repositories for demo-developer' })
  const next = region.getByRole('button', { name: 'Next' })
  await next.waitFor()
  const name = region.getByText('demo-developer/release-validation-integration-pipeline-1', { exact: true })
  const install = region.getByRole('link', { name: 'Install app for repos' })
  if (!(await fitsPanel(next)) || !(await fitsPanel(install))) failures.push('Repository controls escape the panel')
  if (!(await fitsPanel(name)) || (await name.evaluate((el) => el.scrollWidth > el.clientWidth + 1)))
    failures.push('Truncated repository name')
  await next.click()
  await region.getByText('demo-developer/release-validation-integration-pipeline-30', { exact: true }).waitFor()
  await page.setViewportSize(desktop)
  assert.ok(await fitsPanel(install))
  assert.ok(await region.evaluate((el) => el.closest('td').colSpan === 5))
}

async function checkApplet(page, base, failures) {
  const app = (query) => new URL('apps/demo-shop?preview=fleet&' + query, base).href
  await page.setViewportSize(phone)
  await page.goto(app('tab=overview'))
  const copy = page.getByRole('button', { name: 'Copy app id' })
  if (!(await fitsPanel(copy))) failures.push('Clipped App id copy button')

  await page.goto(app('tab=deployments&section=services'))
  const service = page.getByRole('button', { name: /web/i, expanded: false })
  const restart = page.getByRole('button', { name: 'Restart', exact: true })
  if (!(await fitsPanel(restart)) || !(await fitsPanel(page.getByText('Healthy', { exact: true }))))
    failures.push('Service actions escape the panel')
  if (await restart.evaluate((node) => !!node.parentElement.closest('button,[role="button"]')))
    failures.push('Restart nested inside disclosure')
  await service.press('Space')
  if (!(await page.getByText('Command', { exact: true }).isVisible())) {
    failures.push('Space cannot show service details')
    await service.press('Enter')
  }
  const processValue = page.getByText('Process', { exact: true }).locator('..').locator('span').last()
  if (await processValue.evaluate((el) => el.scrollWidth > el.clientWidth + 1))
    failures.push('Service process truncated')

  await page.goto(app('tab=deployments&deployment=1'))
  const provision = page.getByText('Provision', { exact: true }).locator('..')
  if (!(await fitsPanel(provision))) failures.push('Deployment step clipped')
  await page.setViewportSize(desktop)
  assert.ok(await fitsPanel(provision))

  await page.setViewportSize(phone)
  await page.goto(app('tab=database&section=sql'))
  await page.locator('textarea').waitFor()
  if (!(await page.getByRole('textbox', { name: 'SQL query' }).isVisible())) failures.push('Unnamed SQL editor')
  if (!(await fitsPanel(page.locator('textarea'))) || !(await fitsPanel(page.getByRole('button', { name: 'Columns' }))))
    failures.push('SQL editor or snippets clipped')
  const identifier = 'order_processing_config_default_distribution_warehouse_id'
  await page.locator('textarea').fill('select ' + identifier + ' from users')
  await page.locator('textarea').press('Control+Enter')
  const error = page.getByTestId('sql-error')
  // The mock API returns a generic error. Include the identifier a database would quote.
  await error.evaluate((el, column) => {
    el.textContent += ' ' + column
  }, identifier)
  if (!(await fitsPanel(error)) || (await error.evaluate((el) => el.scrollWidth > el.clientWidth + 1)))
    failures.push('Long SQL error escapes the editor')
}

async function checkConfirmations(page, base, failures) {
  async function checkFocused(control, name) {
    await control.and(page.locator(':focus')).waitFor()
    const visible = await control.evaluate((el) => {
      const rect = el.getBoundingClientRect()
      for (let parent = el.parentElement; parent; parent = parent.parentElement) {
        if (getComputedStyle(parent).overflowY === 'visible' && !parent.matches('[role="dialog"]')) continue
        const frame = parent.getBoundingClientRect()
        if (rect.top < frame.top || rect.bottom > frame.bottom) return false
      }
      return rect.top >= 0 && rect.bottom <= innerHeight
    })
    if (!visible) failures.push('Focused control outside dialog: ' + name)
  }

  await page.setViewportSize({ width: 320, height: 320 })
  await page.goto(new URL('apps/demo-shop?preview=fleet&env=main', base).href)
  const more = page.getByRole('button', { name: 'More', exact: true })
  await more.press('Enter')
  await page.getByRole('menuitem', { name: /^Delete app/ }).press('Enter')
  const dialog = page.getByRole('dialog')
  const cancel = dialog.getByRole('button', { name: 'Cancel' })
  await dialog.waitFor()
  await page.evaluate(() => document.fonts.ready)
  await checkFocused(cancel, 'Cancel')
  await page.keyboard.press('Tab')
  await checkFocused(dialog.getByRole('button', { name: 'Delete app' }), 'Delete app')
  await page.keyboard.press('Escape')
  await dialog.waitFor({ state: 'hidden' })
  await checkReturnFocus(more, failures)

  await page.setViewportSize(phone)
  const access = page.getByRole('button', { name: /Access:/ })
  await access.press('Enter')
  await page.getByRole('menuitem', { name: /Anyone with/ }).press('Enter')
  const description = dialog.locator('[data-slot="dialog-description"]')
  assert.match(await description.innerText(), /\.apps\.example/)
  if (await description.evaluate((el) => el.scrollWidth > el.clientWidth + 1))
    failures.push('Public URL escapes the confirmation')
  await page.keyboard.press('Escape')
  await dialog.waitFor({ state: 'hidden' })
  await checkReturnFocus(access, failures)

  await page.setViewportSize({ width: 320, height: 320 })
  for (const env of ['release-candidate-staging', 'w'.repeat(31)]) {
    await page.goto(new URL('apps/demo-shop?preview=fleet&env=' + env, base).href)
    const switcher = page.getByRole('button', { name: /Switch environment/ })
    if (!(await fitsPanel(switcher))) failures.push('Environment switcher clipped: ' + env)
    await more.press('Enter')
    const menu = page.getByRole('menu')
    if (!(await fitsPanel(menu)) || (await menu.evaluate((el) => el.scrollWidth > el.clientWidth + 1)))
      failures.push('More menu clipped: ' + env)
    await page.keyboard.press('Escape')
    await menu.waitFor({ state: 'hidden' })
    await switcher.press('Enter')
    const remove = page.getByRole('menuitem', { name: 'Delete ' + env + '…' })
    if (await remove.evaluate((el) => el.scrollWidth > el.clientWidth + 1))
      failures.push('Environment action clipped: ' + env)
    await remove.press('Enter')
    const input = dialog.getByRole('textbox')
    await checkFocused(input, 'Environment ' + env)
    await input.fill(env)
    await page.keyboard.press('Tab')
    await checkFocused(cancel, 'Cancel deletion of ' + env)
    await page.keyboard.press('Tab')
    await checkFocused(dialog.getByRole('button', { name: /^Delete / }), 'Delete ' + env)
    await page.keyboard.press('Escape')
    await dialog.waitFor({ state: 'hidden' })
  }
}

async function checkBillingTabs(page, base, failures) {
  await page.goto(new URL('billing?tab=wallet&preview=subscription-cards', base).href)
  const wallet = page.getByRole('tab', { name: 'Wallet', selected: true })
  await wallet.waitFor()
  await page.addStyleTag({ content: '* { letter-spacing: 0.12em !important }' })
  await page.evaluate(() => document.fonts.ready)
  for (const width of [320, 381, 390, 420, 1280]) {
    await page.setViewportSize({ width, height: phone.height })
    if (!(await fitsPanel(wallet))) failures.push('Wallet tab clipped with wider text at ' + width)
  }
}

async function checkEnvironment(page, base, failures, checkConfirmation) {
  await page.goto(new URL('apps/demo-shop?env=staging&preview=fleet', base).href)
  const switcher = page.getByRole('button', { name: 'Switch environment, current staging' })
  await switcher.click()
  const menu = page.getByRole('menu')
  if (!(await fitsPanel(menu))) failures.push('Environment menu clipped')
  if (
    await menu.evaluate((el) => {
      const rect = el.getBoundingClientRect()
      return rect.left < 4 || rect.right > window.innerWidth - 4
    })
  )
    failures.push('No room for environment menu focus')
  await page.keyboard.press('Escape')
  await page.getByRole('menu').waitFor({ state: 'hidden' })
  await switcher.and(page.locator(':focus')).waitFor()
  await switcher.press('Enter')
  const remove = page.getByRole('menuitem', { name: 'Delete staging…' })
  await remove.press('End')
  await remove.press('Enter')
  const dialog = page.getByRole('dialog')
  await dialog.waitFor()
  if (!(await dialog.getByRole('heading', { name: 'Delete staging?' }).isVisible()))
    failures.push('Confirmation names a different environment')
  const inset = await dialog.evaluate((el) => {
    const body = el.querySelector('[data-slot="dialog-description"]')
    return body.getBoundingClientRect().left - el.getBoundingClientRect().left
  })
  if (inset < 16) failures.push('Confirmation text touches the edge')
  const confirm = dialog.getByRole('button', { name: /^Delete / })
  assert.ok(await confirm.isDisabled())
  await dialog.getByRole('textbox').fill('staging')
  await checkConfirmation(dialog, confirm)
  await dialog.getByRole('button', { name: 'Cancel' }).press('Enter')
  await dialog.waitFor({ state: 'hidden' })
  await checkReturnFocus(switcher, failures)
}

async function checkRuntimeLog(page, base, failures) {
  const logs = page.waitForResponse((response) => response.url().split('?')[0].endsWith('/demo-shop/logs'))
  await page.goto(new URL('apps/demo-shop?tab=logs&preview=fleet', base).href)
  const [entry] = await (await logs).json()
  const row = page.getByRole('button', { name: /web Storefront ready/ })
  const message = page.locator('pre')
  const close = page.getByRole('button', { name: 'Close', exact: true })
  await page.evaluate(() => {
    Object.defineProperty(navigator, 'clipboard', { value: { writeText: (text) => (window.copiedLog = text) } })
  })
  for (const size of [phone, desktop]) {
    await page.setViewportSize(size)
    await row.waitFor()
    if (!(await fitsPanel(row))) failures.push('Log row clipped at ' + size.width)
    await row.click()
    await message.waitFor()
    assert.equal(await message.textContent(), entry.line)
    await page.getByRole('button', { name: 'Copy', exact: true }).click()
    assert.equal(await page.evaluate(() => window.copiedLog), `${entry.ts} [${entry.source}] ${entry.line}`)
    // Stress intrinsic sizing in the mounted detail without changing the clipboard fixture.
    await message.evaluate((el) => {
      el.textContent += '\n' + 'a'.repeat(512)
    })
    if (
      !(await fitsPanel(close)) ||
      !(await fitsPanel(message)) ||
      (await message.evaluate((el) => el.scrollWidth > el.clientWidth))
    )
      failures.push('Long log escapes detail at ' + size.width)
    await close.click()
    await message.waitFor({ state: 'hidden' })
  }
}

async function checkTabs(page, base, failures) {
  await page.setViewportSize(phone)
  await page.goto(new URL('boxes/mock-box-running/audit?preview=fleet', base).href)
  const nav = page.getByRole('navigation', { name: 'Box pages' })
  const first = nav.getByRole('link', { name: 'Overview' })
  await nav.getByRole('link', { name: 'Terminal' }).focus()
  await page.keyboard.press('Shift+Tab')
  assert.ok(await first.evaluate((el) => el.matches(':focus-visible')))
  for (const link of [first, nav.getByRole('link', { name: 'Audit' })]) {
    await link.focus()
    const clear = await link.evaluate((el) => {
      const range = document.createRange()
      range.selectNodeContents(el)
      const text = range.getBoundingClientRect()
      const box = el.getBoundingClientRect()
      return el.matches(':focus-visible') && text.left - box.left >= 4 && box.right - text.right >= 4
    })
    if (!clear) failures.push('Inset ring touches ' + (await link.innerText()))
  }
  await first.focus()
  await page.setViewportSize(desktop)
  await page.keyboard.press('Enter')
  await page.waitForURL((url) => url.pathname.endsWith('/boxes/mock-box-running'))
  await page.setViewportSize(phone)
  await page.goto(new URL('apps/demo-shop?tab=database&section=connection&preview=fleet', base).href)
  const connection = page.getByRole('tab', { name: 'Connection', selected: true })
  await connection.waitFor()
  await page.evaluate(() => document.fonts.ready)
  if (!(await fitsPanel(connection))) failures.push('Selected Applet section hidden on deep link')
  await page.setViewportSize(desktop)
  assert.ok(await fitsPanel(connection))
  await page.setViewportSize(phone)
  await page.evaluate(() => new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done))))
  if (!(await fitsPanel(connection))) failures.push('Selected Applet section hidden after resize')
  await connection.focus()
  await page.keyboard.press('ArrowLeft')
  await page.getByRole('tab', { name: /Backups/, selected: true }).waitFor()
}

async function checkReverseFocus(page, base, failures) {
  async function backTo(control, label) {
    await page.keyboard.press('Shift+Tab')
    await control.and(page.locator(':focus-visible')).waitFor()
    const exposed = await control.evaluate(async (el) => {
      await new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done)))
      const bounds = (el.closest('.resource-filter') ?? el).getBoundingClientRect()
      const header = document.querySelector('.workspace-navigation').getBoundingClientRect()
      const hit = document.elementFromPoint(bounds.left + bounds.width / 2, bounds.top + bounds.height / 2)
      return bounds.top >= header.bottom && el.contains(hit)
    })
    if (!exposed) failures.push('Header obscures ' + label + ' at ' + page.viewportSize().width)
  }

  for (const size of [phone, { width: 568, height: 320 }]) {
    await page.setViewportSize(size)
    await page.goto(new URL('images?preview=resource-error', base).href)
    const retry = page.getByRole('button', { name: 'Retry', exact: true })
    await retry.nth(1).focus()
    await backTo(retry.first(), 'Retry')

    await page.goto(new URL('apps/demo-shop?tab=deployments&preview=fleet', base).href)
    await page.getByRole('button', { name: 'All', exact: true }).focus()
    await backTo(page.getByPlaceholder('Filter deployments…'), 'Filter deployments')
    await page.keyboard.press('Shift+Tab')
    const section = page.getByRole('tablist', { name: 'Section' })
    await backTo(section.getByRole('tab', { selected: true }), 'Deployments section')

    await page.goto(new URL('apps/demo-shop?tab=database&section=connection&preview=fleet', base).href)
    const connection = section.getByRole('tab', { name: 'Connection', selected: true })
    await connection.focus()
    await page.evaluate(() => document.fonts.ready)
    await page.keyboard.press('Tab')
    const scroll = await section.evaluate((el) => el.scrollLeft)
    if (size === phone) assert.ok(scroll > 0, 'Expected a horizontally scrolled section list')
    await backTo(connection, 'Connection')
    assert.equal(await section.evaluate((el) => el.scrollLeft), scroll)
    await page.keyboard.press('ArrowLeft')
    const backups = section.getByRole('tab', { name: /Backups/, selected: true })
    await backups.waitFor()
    if (!(await fitsPanel(backups))) failures.push('Hidden Backups tab after ArrowLeft')
  }

  await page.setViewportSize(desktop)
  await page.goto(new URL('audit?preview=fleet', base).href)
  const details = page.getByRole('button', { name: /^View details for / })
  await details.last().focus()
  const count = await details.count()
  assert.ok(count > 10, 'Expected a scrollable page of audit events')
  for (let index = count - 2; index >= 0; index--) {
    await page.keyboard.press('Shift+Tab')
    const visible = await details.nth(index).evaluate((el) => {
      const rect = el.getBoundingClientRect()
      return (
        el.matches(':focus-visible') &&
        el.contains(document.elementFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2))
      )
    })
    if (!visible) failures.push('Audit table obscures row ' + (index + 1))
  }
}

async function checkActions(page, base, failures) {
  await page.addInitScript({ path: require.resolve('axe-core/axe.min.js') })
  async function checkBackground(label) {
    const hiddenFocus = await page.evaluate(
      async () => (await window.axe.run(document, { runOnly: ['aria-hidden-focus'] })).violations.length,
    )
    if (hiddenFocus) failures.push('Focusable background behind ' + label)
  }
  async function contrast(control, label) {
    const violations = await control.evaluate(async (el) => {
      for (const animation of document.getAnimations()) {
        if (animation.effect.getTiming().iterations !== Infinity) animation.finish()
      }
      const report = await window.axe.run(el, { runOnly: ['color-contrast'] })
      return report.violations.length
    })
    if (violations) failures.push('Low contrast on ' + label)
  }
  for (const theme of ['dark', 'light']) {
    async function checkConfirmation(dialog, confirm) {
      assert.ok(await confirm.isEnabled())
      const label = theme + ' ' + (await confirm.innerText()) + ' confirmation'
      await page.mouse.move(1, 1)
      await contrast(confirm, label)
      await confirm.hover()
      await contrast(confirm, label + ' on hover')
      await page.mouse.move(1, 1)
      await dialog.getByRole('button', { name: 'Cancel' }).press('Tab')
      await confirm.and(page.locator(':focus-visible')).waitFor()
      await contrast(confirm, label + ' on focus')
    }
    await page.evaluate((value) => localStorage.setItem('boxlite-theme', value), theme)
    await checkEnvironment(page, base, failures, checkConfirmation)
    await page.goto(new URL('images/img-python?preview=fleet', base).href)
    const unpin = page.getByRole('button', { name: /^Unpin / })
    await unpin.first().waitFor()
    for (const button of await unpin.all()) await contrast(button, theme + ' Unpin')
    await page.goto(new URL('apps?preview=fleet', base).href)
    const more = page.getByRole('button', { name: 'More', exact: true }).first()
    await more.click()
    const remove = page.getByRole('menuitem', { name: 'Delete' })
    await contrast(remove, theme + ' Delete menu item')
    await checkBackground(theme + ' menu')
    await page.keyboard.press('Tab')
    const menu = page.getByRole('menu')
    await menu.focus()
    if (await menu.evaluate((el) => el.matches(':focus-visible') && getComputedStyle(el).outlineStyle === 'none'))
      failures.push('Menu lacks a visible focus outline')
    await page.keyboard.press('End')
    await remove.and(page.locator(':focus-visible')).waitFor()
    await page.keyboard.press('Escape')
    await menu.waitFor({ state: 'hidden' })
    await more.and(page.locator(':focus')).waitFor()
    await more.press('Enter')
    await remove.click()
    const dialog = page.getByRole('alertdialog')
    await checkConfirmation(dialog, dialog.getByRole('button', { name: 'Delete' }))
    await dialog.getByRole('button', { name: 'Cancel' }).click()
    await dialog.waitFor({ state: 'hidden' })
    await checkReturnFocus(more, failures)
  }
  await page.setViewportSize(desktop)
  await page.goto(new URL('boxes?preview=fleet', base).href)
  const actions = page.getByRole('button', { name: 'Actions for web-api', exact: true })
  await actions.click()
  await page.getByRole('menuitem', { name: 'Delete' }).waitFor()
  await checkBackground('Box inspector menu')
  await page.keyboard.press('Escape')
  await actions.and(page.locator(':focus')).waitFor()
}

export async function checkDetails(page, base, failures) {
  await page.setViewportSize(phone)
  await checkRepositories(page, base, failures)
  await checkApplet(page, base, failures)
  await checkConfirmations(page, base, failures)
  await checkBillingTabs(page, base, failures)
  await checkRuntimeLog(page, base, failures)
  await checkTabs(page, base, failures)
  await checkReverseFocus(page, base, failures)
  await checkDialogReturn(page, base, failures)
  await checkActions(page, base, failures)
}
