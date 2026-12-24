/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { join } from 'node:path'
import test from 'node:test'
import { chromium } from 'playwright-core'
import postcss from 'postcss'
import tailwind from 'tailwindcss'
import config from '../../tailwind.config.js'
import { formStyles } from '../../../infra/auth0/form-styles.ts'
import { ownedPage, pageTemplate } from '../../../infra/auth0/page-template.ts'
import { FileBrandingSource } from '../../../infra/auth0/universal-login.ts'
import { loadAccountLinkForm } from '../../../infra/bootstrap/account-link-form.ts'

const apps = join(import.meta.dirname, '../../..')
const read = (path) => readFileSync(join(apps, path), 'utf8')
const axe = createRequire(import.meta.url).resolve('axe-core/axe.min.js')
const email = 'long-address-for-mobile-wrapping-1234567890@example.com'
const { theme, target } = await new FileBrandingSource().load('dev')
const roles = JSON.parse(read('infra/auth0/branding/theme.json'))
const styles = formStyles(theme, read('infra/auth0/branding/forms.css'))
const verification = JSON.parse(read('infra/bootstrap/auth0/email-verification-form.json')).form
const linking = loadAccountLinkForm(target.auth0TenantDomain)

// Only the hosted renderer is simulated. The graphs, content, custom fields and deployed CSS are production inputs.
function component({ type, id, category, label, config }) {
  const field = category === 'FIELD'
  const caption = label
    ? `<label for="${id}" class="af-field-label"><span class="af-fieldLabel-text">${label}</span></label>`
    : ''
  let content
  switch (type) {
    case 'RICH_TEXT':
      content = config.content
        .replace('{{context.user.email}}', email)
        .replace('{{vars.title}}', 'Link your GitHub sign-in')
        .replace('{{vars.lead}}', 'An account already uses this email. Enter its password to link them.')
        .replace('{{vars.error}}', '')
      break
    case 'CUSTOM':
      content = ''
      break
    case 'PASSWORD':
      content = `<input id="${id}" type="password" class="af-passwordField-input" autofocus>`
      break
    case 'NUMBER':
      content = `<input id="${id}" type="number" autofocus>`
      break
    case 'NEXT_BUTTON':
      content = `<button class="af-button af-nextButton">${config.text}</button>`
      break
    case 'RESEND_BUTTON':
      content = `${config.active_text} <button class="af-button">${config.button_text}</button>`
      break
    default:
      assert.fail('Unhandled Form component ' + type)
  }
  return `<div class="af-component af-componentId-${id} ${field ? 'af-field' : ''}">${caption}${content}</div>`
}

async function renderForm(page, graph, contentWidth) {
  const fields = graph.nodes.find((node) => node.type === 'STEP').config.components
  const { colors, borders } = theme
  await page.setContent(`<!doctype html><html lang="en"><title>Account</title>
    <style>
      body { display: flex; width: ${contentWidth}px; min-height: 100svh; margin: 0; padding: 16px; box-sizing: border-box; background: ${theme.page_background.background_color}; }
      main { box-sizing: border-box; width: 100%; margin: auto; max-width: 400px; padding: 24px;
        border: 1px solid ${colors.widget_border}; border-radius: ${borders.widget_corner_radius}px; background: ${colors.widget_background}; }
      @media (min-width: 640px) { main { padding: 40px; } }
      .af-component { margin-bottom: 24px; }
      .af-component:last-child, p { margin: 0; }
      .af-componentId-resend_button { text-align: center; }
      button { background: none; border: none; }
    </style><style>${styles}</style>
    <main>${fields.map(component).join('')}</main></html>`)
  if (graph === linking) {
    for (const { config } of fields.filter((item) => item.type === 'CUSTOM'))
      await page.addScriptTag({ content: config.code })
    await page.evaluate((address) => {
      const params = { address, mode: 'password' }
      const context = { custom: { getParams: () => params }, form: { goForward: () => {} } }
      const account = linkAccountField(context)
      const input = account.init() // Injects the embedded fallback after the managed stylesheet.
      input.id = 'account'
      document.querySelector('.af-componentId-account').append(input)
      account.update()
      document.querySelector('.af-componentId-cancel').append(linkCancelField(context).init())
      window.showCode = () => {
        params.mode = 'code'
        document.querySelector('.af-componentId-error strong').textContent = ''
        document.querySelector('.af-componentId-intro p').textContent =
          'An account already uses this email. Continue to get a code at this address, then enter it to link them.'
        account.update()
      }
    }, email)
  }
  await page.waitForFunction(() => document.activeElement?.autofocus)
  assert.ok(await page.evaluate(async () => (await document.fonts.load('700 13px "BoxLite Console"')).length))
}

// Use the browser's CSS cascade and color conversion to check every resolved role.
async function consoleColors(page) {
  const tokens = { ...roles.colors, page: roles.page_background.background_color }
  delete tokens.captcha_widget_theme
  const colors = await page.evaluate((tokens) => {
    const sample = document.body.appendChild(document.createElement('span'))
    const css = getComputedStyle(sample)
    const resolved = {}
    for (const [key, token] of Object.entries(tokens)) {
      const value = css.getPropertyValue(token).trim()
      sample.style.color = CSS.supports('color', value) ? value : `hsl(${value})`
      if (!sample.style.color) throw new Error('Invalid Console color ' + token)
      resolved[key] = css.color
    }
    sample.remove()
    return resolved
  }, tokens)
  const model = { ...theme.colors, page: theme.page_background.background_color }
  for (const [role, rgb] of Object.entries(colors)) {
    const hex = rgb
      .match(/\d+/g)
      .map((v) => Number(v).toString(16).padStart(2, '0'))
      .join('')
    assert.equal(model[role], '#' + hex.toUpperCase(), role)
  }
  return colors
}

async function checkAutofill(page, field, colors) {
  const session = await page.context().newCDPSession(page)
  await session.send('DOM.enable')
  await session.send('CSS.enable')
  const { root } = await session.send('DOM.getDocument')
  const { nodeId } = await session.send('DOM.querySelector', { nodeId: root.nodeId, selector: 'input:focus' })
  await session.send('CSS.forcePseudoState', { nodeId, forcedPseudoClasses: ['autofill'] })
  assert.ok(await field.evaluate((el, bg) => getComputedStyle(el).boxShadow.includes(bg), colors.input_background))
  assert.equal(await field.evaluate((el) => getComputedStyle(el).webkitTextFillColor), colors.input_filled_text)
  await session.detach()
}

// A fractional page position changes glyph rasterization even when the crop is rounded.
// Snap the whole control for the capture, preserving the label's position within it.
async function action(locator) {
  const { geometry, clip, style } = await locator.evaluate(async (el) => {
    await document.fonts.ready
    const { x, y, width, height } = el.getBoundingClientRect()
    const radius = getComputedStyle(el).borderRadius
    const style = el.getAttribute('style')
    el.style.position = 'relative'
    el.style.left = Math.round(x) - x + 'px'
    el.style.top = Math.round(y) - y + 'px'
    const clip = { x: Math.round(x) + Math.round(width / 2) - 60, y: Math.round(y) + 4, width: 120, height: 40 }
    return { geometry: { radius, width, height }, clip, style }
  })
  try {
    return { geometry, pixels: await locator.page().screenshot({ clip, scale: 'css' }) }
  } finally {
    await locator.evaluate((el, style) => {
      if (style === null) el.removeAttribute('style')
      else el.style.cssText = style
    }, style)
  }
}

function assertActionMatches(actual, expected, name) {
  try {
    assert.deepEqual(actual.geometry, expected.geometry, name)
    assert.ok(actual.pixels.equals(expected.pixels), `${name} must match the Console pixels`)
  } catch (error) {
    const output = join(apps, '../target/dashboard-quality')
    mkdirSync(output, { recursive: true })
    writeFileSync(join(output, 'auth0-expected.png'), expected.pixels)
    writeFileSync(join(output, 'auth0-actual.png'), actual.pixels)
    throw error
  }
}

test('the production layout keeps tall prompts readable on phones, desktop and RTL pages', async (t) => {
  const browser = await chromium.launch({ executablePath: chromium.executablePath() })
  t.after(() => browser.close())
  const { theme: prod } = await new FileBrandingSource().load('prod')
  assert.equal(prod.widget.logo_position, 'none')
  assert.equal(prod.widget.social_buttons_layout, 'bottom')
  const source = pageTemplate(prod)
  assert.ok(ownedPage(source))
  assert.ok(!ownedPage(source.replace('Privacy', 'Changed')))
  assert.doesNotMatch(source, /_widget-auto-layout|<script|@@/)
  assert.throws(
    () => pageTemplate({ ...prod, colors: { ...prod.colors, body_text: '</style>' } }),
    /invalid page color/,
  )
  for (const width of [320, 900, 1024, 1440]) {
    const page = await browser.newPage({ viewport: { width, height: 600 } })
    const html = source
      .replace('{{locale}}', 'en')
      .replace("{{dir | default: 'auto'}}", width === 1024 ? 'rtl' : 'ltr')
      .replace('{%- auth0:head -%}', '<title>BoxLite</title>')
      .replace(
        '{%- auth0:widget -%}',
        '<main style="height:1200px"><section style="width:400px"><div style="width:400px"><h1>Sign in</h1><button>Continue</button></div></section></main>',
      )
    await page.setContent(html)
    assert.equal(await page.locator('#bl-scene').isVisible(), width > 900)
    assert.equal(await page.locator('#bl-prompt main').count(), 1)
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth))
    await page.keyboard.press('Tab')
    assert.ok(await page.getByRole('button').evaluate((el) => el === document.activeElement))
    await page.keyboard.press('Tab')
    assert.ok(
      await page
        .getByRole('link', { name: 'Terms' })
        .evaluate((el) => el.getBoundingClientRect().bottom <= innerHeight),
    )
    await page.close()
  }
})

test('Forms match the rendered Console at phone and desktop widths', async (t) => {
  const html = read('dashboard/auth-error.html')
  const { css } = await postcss([tailwind({ ...config, content: [{ raw: html, extension: 'html' }] })]).process(
    read('dashboard/src/index.css'),
    { from: join(apps, 'dashboard/src/index.css') },
  )
  // Keep native button and link glyphs on the same antialiasing path in Linux Chromium.
  const browser = await chromium.launch({ executablePath: chromium.executablePath(), args: ['--disable-lcd-text'] })
  t.after(() => browser.close())
  for (const [width, gutter] of [[320], [320, 0], [320, 10], [1280]]) {
    const page = await browser.newPage({ viewport: { width, height: 900 }, hasTouch: width === 320 })
    page.setDefaultTimeout(5000)
    await page.route('**/*', (route) => {
      const url = new URL(route.request().url())
      if (url.href === 'https://console.test/') return route.fulfill({ contentType: 'text/html', body: html })
      if (url.pathname === '/src/index.css') return route.fulfill({ contentType: 'text/css', body: css })
      if (!/^\/auth0\/[\w-]+\.(woff2|png)$/.test(url.pathname)) return route.abort()
      return route.fulfill({
        path: join(apps, 'dashboard/public', url.pathname),
        headers: { 'Access-Control-Allow-Origin': '*' },
      })
    })
    await page.goto('https://console.test/')
    // Exercise both overlay and reserved scrollbars on every platform, plus the native layout.
    if (gutter !== undefined) {
      await page.evaluate((gutter) => {
        document.documentElement.style.scrollbarGutter = 'auto'
        document.documentElement.style.paddingInlineEnd = gutter + 'px'
      }, gutter)
    }
    const contentWidth = await page.evaluate(() => document.body.getBoundingClientRect().width)
    if (gutter !== undefined) assert.equal(contentWidth, width - gutter)
    const button = page.getByRole('link')
    await button.evaluate((el) => {
      el.textContent = 'Continue'
    })
    const expected = await action(button)
    const colors = await consoleColors(page)
    const body = await button.evaluate((el) => parseFloat(getComputedStyle(el).fontSize))
    const heading = await page.getByRole('heading').evaluate((el) => getComputedStyle(el).fontSize)
    const radius = await page.getByRole('main').evaluate((el) => getComputedStyle(el).borderRadius)
    if (width === 320) {
      await button.evaluate((el) => {
        el.parentElement.style.position = 'relative'
        el.parentElement.style.left = '0.5px'
        el.parentElement.style.top = '0.25px'
      })
      const shifted = await action(button)
      assertActionMatches(shifted, expected, 'Fractional page placement')
      await button.evaluate((el) => {
        el.style.fontWeight = '400'
      })
      const lighter = await action(button)
      assert.deepEqual(lighter.geometry, expected.geometry)
      assert.ok(!lighter.pixels.equals(expected.pixels), 'A lighter label must change the pixels')
    }
    for (const graph of [verification, linking]) {
      await page.goto('about:blank')
      await renderForm(page, graph, contentWidth)
      assert.equal(await page.getByRole('main').evaluate((el) => getComputedStyle(el).borderRadius), radius)
      assert.equal(await page.getByRole('heading').evaluate((el) => getComputedStyle(el).fontSize), heading)
      const field = page.getByLabel(graph === linking ? 'Password' : 'Verification code')
      assert.equal(await field.evaluate((el) => getComputedStyle(el).outlineWidth), '2px')
      assert.equal(
        await field.evaluate((el) => parseFloat(getComputedStyle(el).fontSize)),
        width === 320 ? Math.max(16, body) : body,
      )
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), width)
      const actual = await action(page.getByRole('button', { name: 'Continue' }))
      assertActionMatches(actual, expected, `${graph.name} at ${width}px (${contentWidth}px available)`)
      assert.equal(await page.evaluate(() => document.body.scrollWidth), contentWidth)
      await field.fill(graph === linking ? 'sample' : '123456')
      await checkAutofill(page, field, colors)
      await field.evaluate((el) => el.setAttribute('aria-invalid', 'true'))
      assert.equal(await field.evaluate((el) => getComputedStyle(el).borderColor), colors.error)
      await page.keyboard.press('Tab')
      assert.equal(await page.evaluate(() => document.activeElement.textContent), 'Continue')
      if (graph === linking) {
        assert.equal(await page.getByLabel('Email address').inputValue(), email)
        assert.equal(await page.getByLabel('Email address').isDisabled(), true)
        assert.equal(await page.getByRole('button', { name: 'Cancel' }).isVisible(), true)
        await page.locator('.af-componentId-error strong').evaluate((el) => {
          el.textContent = 'Could not link this account.'
        })
      } else {
        const resend = page.getByRole('button', { name: 'Resend' })
        assert.equal(await resend.evaluate((el) => getComputedStyle(el).color), colors.links_focused_components)
        assert.equal(await resend.evaluate((el) => getComputedStyle(el).textDecorationLine), 'underline')
        await resend.evaluate((el) => {
          el.disabled = true
          el.textContent = 'Resend in 60 seconds'
        })
        assert.equal(await resend.evaluate((el) => getComputedStyle(el).color), colors.input_labels_placeholders)
      }
      await page.addScriptTag({ path: axe })
      await checkAccessibility(page, graph.name)
      if (graph === linking) {
        await page.evaluate(() => window.showCode())
        assert.equal(await field.isHidden(), true)
        const code = await action(page.getByRole('button', { name: 'Continue' }))
        assertActionMatches(code, expected, `Link by code at ${width}px`)
        await checkAccessibility(page, 'Link by code')
      }
    }
    await page.close()
  }
})

async function checkAccessibility(page, name) {
  const ids = await page.evaluate(async () => {
    const runOnly = { type: 'tag', values: ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'] }
    return (await window.axe.run(document, { runOnly })).violations.map((violation) => violation.id)
  })
  assert.deepEqual(ids, [], name + ' accessibility')
}
