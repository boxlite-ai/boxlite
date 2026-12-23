// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { setTimeout as wait } from 'node:timers/promises'
import { chromium, type Locator, type Page } from 'playwright-core'
import loginPrompt from '../branding/prompts/en/login-id.json' with { type: 'json' }
import passwordPrompt from '../branding/prompts/en/login-password.json' with { type: 'json' }
import signupPrompt from '../branding/prompts/en/signup-id.json' with { type: 'json' }
import { pageTemplate } from '../page-template.js'
import targets from '../targets.json' with { type: 'json' }
import { FileBrandingSource, parseTarget, type JsonObject } from '../universal-login.js'

async function checkLayout(page: Page, button: Locator, custom: boolean) {
  const desktop = page.viewportSize()
  if (!desktop) throw new Error('Missing browser viewport')
  for (const viewport of [desktop, { width: 320, height: 640 }]) {
    await page.setViewportSize(viewport)
    const usable = await button.evaluate(async (element, custom) => {
      await document.fonts.ready
      if (!(element instanceof HTMLButtonElement) || element.disabled) return false
      // Auth0 also includes a hidden password field on the identifier screen.
      const field = element.form?.querySelector(
        location.pathname === '/u/login/password' ? 'input[type=password]' : 'input[name=username], input[name=email]',
      )
      const prompt = custom ? element.closest('#bl-prompt') : document.body
      if (!(field instanceof HTMLInputElement) || field.disabled || !prompt?.contains(field)) return false
      const bounds = prompt.getBoundingClientRect()
      return (
        document.documentElement.scrollWidth <= innerWidth &&
        [field, element].every((control) => {
          if (!control.checkVisibility({ opacityProperty: true, visibilityProperty: true })) return false
          const { left, right, width, height } = control.getBoundingClientRect()
          return (
            width > 0 && height > 0 && left >= Math.max(0, bounds.left) && right <= Math.min(innerWidth, bounds.right)
          )
        })
      )
    }, custom)
    if (!usable) throw new Error('Unusable hosted form')
    const showScene = viewport.width > 900
    if (
      custom &&
      (!(await page.locator('#bl-brand svg').isVisible()) ||
        (await page.locator('#bl-scene').isVisible()) !== showScene)
    )
      throw new Error('Unexpected page layout')
  }
  await page.setViewportSize(desktop)
}

// This anonymous tab is discarded after preview. Keep Auth0's live widget and its styles,
// but replace the native full-page container with the proposed production layout.
export async function verifyDevPreview(page: Page) {
  const { theme } = await new FileBrandingSource().load('prod')
  const template = pageTemplate(theme).replace('{%- auth0:head -%}', '')
  const target = parseTarget(targets, 'dev')
  const issuer = new URL(target.publicOidcIssuer).origin
  let screen = 'sign-in'
  try {
    await page.goto(target.stackOrigin + '/dashboard/images', { waitUntil: 'domcontentloaded' })
    for (const path of ['/u/login/identifier', '/u/signup/identifier']) {
      await page.waitForURL((url) => url.origin === issuer && url.pathname === path)
      await page.getByRole('main').evaluate((widget, source) => {
        const shell = new DOMParser().parseFromString(source, 'text/html')
        const slot = shell.getElementById('bl-prompt')
        const style = shell.head.querySelector('style')
        if (!slot || !style) throw new Error('Missing production layout')
        slot.replaceChildren(widget)
        document.head.append(style)
        document.body.replaceWith(shell.body)
      }, template)
      const form = page.locator('#bl-prompt form').filter({ has: page.getByRole('textbox') })
      await checkLayout(page, form.getByRole('button'), true)
      if (path === '/u/login/identifier') {
        screen = 'signup'
        const href = await page.locator('#bl-prompt a[href*="/u/signup/identifier"]').getAttribute('href')
        const signup = new URL(href ?? '', page.url())
        if (
          signup.origin !== issuer ||
          signup.pathname !== '/u/signup/identifier' ||
          signup.username ||
          signup.password
        )
          throw new Error()
        await page.goto(signup.href, { waitUntil: 'domcontentloaded' })
      }
    }
  } catch {
    throw new Error('Dev preview failed at ' + screen)
  }
}

async function checkPrompt(page: Page, title: string, action: string, theme: JsonObject) {
  await page.getByRole('heading', { name: title, exact: true }).waitFor()
  const button = page.getByRole('button', { name: action, exact: true })
  await button.waitFor()
  const colors = theme.colors as JsonObject
  const widget = theme.widget as JsonObject
  const rgb = (hex: unknown) => {
    const bytes = String(hex).slice(1).match(/../g)
    return `rgb(${bytes?.map((pair) => parseInt(pair, 16)).join(', ')})`
  }
  const matches = await button.evaluate(
    async (element, expected) => {
      if (!expected.custom) {
        const logo = [...document.images].find((image) => image.currentSrc === expected.logo)
        if (!logo || logo.getBoundingClientRect().height !== expected.height) return false
        await logo.decode()
      }
      await document.fonts.ready
      const style = getComputedStyle(element)
      let card = element.parentElement
      while (card && getComputedStyle(card).backgroundColor !== expected.card) card = card.parentElement
      return (
        card !== null &&
        getComputedStyle(document.body).backgroundColor === expected.background &&
        style.backgroundColor === expected.primary &&
        style.color === expected.label &&
        style.borderRadius === expected.radius &&
        performance.getEntriesByName(expected.font).length > 0
      )
    },
    {
      card: rgb(colors.widget_background),
      background: rgb((theme.page_background as JsonObject).background_color),
      primary: rgb(colors.primary_button),
      label: rgb(colors.primary_button_label),
      radius: `${(theme.borders as JsonObject).button_border_radius}px`,
      logo: String(widget.logo_url),
      custom: widget.logo_position === 'none',
      height: Number(widget.logo_height),
      font: String((theme.fonts as JsonObject).font_url),
    },
  )
  if (!matches) throw new Error('Unexpected hosted theme')
  await checkLayout(page, button, widget.logo_position === 'none')
}

// Pin the controls to the checked document. A locator could resolve again after navigation.
async function credential(page: Page, endpoint: string, selector: string, action: string, value: string) {
  const field = await page.locator(selector).elementHandle()
  const button = await page.getByRole('button', { name: action, exact: true }).elementHandle()
  const safe = await button.evaluate(
    (node, { endpoint, field }) => {
      if (!(node instanceof HTMLButtonElement) || !(field instanceof HTMLInputElement)) return false
      const form = node.form
      if (!form || form !== field.form) return false
      // Auth0's buttons are named "action" and shadow the form.action DOM property.
      const target = new URL(form.getAttribute('action') || location.href, document.baseURI)
      return (
        location.origin + location.pathname === endpoint &&
        form.method === 'post' &&
        target.origin + target.pathname === endpoint &&
        !node.hasAttribute('formaction') &&
        !node.hasAttribute('formmethod')
      )
    },
    { endpoint, field },
  )
  if (!safe) throw new Error('Unexpected credential form')
  await field.fill(value)
  await button.click()
}

// The public custom domain can serve a previous template after Management API readback.
async function waitForTemplate(page: Page, theme: JsonObject, pause: (ms: number) => Promise<void>) {
  const template = pageTemplate(theme)
  const stamp = template.slice(template.lastIndexOf('<!-- BoxLite '))
  const url = page.url()
  for (const delay of [0, 5000, 15000, 30000, 45000]) {
    if (delay) {
      await pause(delay)
      if (page.url() !== url) throw new Error('Unexpected navigation')
      await page.reload({ waitUntil: 'domcontentloaded' })
    }
    if (page.url() !== url) throw new Error('Unexpected navigation')
    if (await page.evaluate((mark) => new XMLSerializer().serializeToString(document).includes(mark), stamp)) return
  }
  throw new Error('Stale production template')
}

export async function verifyHostedLogin(
  page: Page,
  env: NodeJS.ProcessEnv,
  theme: JsonObject,
  pause: (ms: number) => Promise<void> = wait,
) {
  let step = 'configuration'
  try {
    const { STAGE: stage, AUTH0_BRANDING_TEST_EMAIL: email = '', AUTH0_BRANDING_TEST_PASSWORD: password = '' } = env
    if (stage !== 'dev' && stage !== 'prod') throw new Error()
    if (stage === 'dev' ? !email || !password : email || password) throw new Error()
    const target = parseTarget(targets, stage)
    const issuer = new URL(target.publicOidcIssuer).origin
    const destination = `${target.stackOrigin}/dashboard/images`
    const login = `${issuer}/u/login/identifier`
    const signIn = loginPrompt['login-id']
    const signUp = signupPrompt['signup-id']
    const passwordScreen = passwordPrompt['login-password']
    let state = ''
    let callback = false
    let authorizations = 0
    page.on('request', (request) => {
      const url = new URL(request.url())
      const params = url.searchParams
      if (url.origin === issuer && url.pathname === '/authorize') {
        authorizations++
        if (params.get('redirect_uri')?.replace(/\/$/, '') === target.stackOrigin) state = params.get('state') ?? ''
      }
      if (
        request.isNavigationRequest() &&
        request.frame() === page.mainFrame() &&
        url.origin === target.stackOrigin &&
        url.pathname === '/' &&
        params.has('state')
      ) {
        callback = Boolean(state && params.get('state') === state && params.get('code') && !params.has('error'))
      }
    })

    step = 'Console entry'
    await page.goto(destination, { waitUntil: 'domcontentloaded' })
    step = 'hosted sign-in'
    await page.waitForURL((url) => url.origin + url.pathname === login)
    if (!state || authorizations !== 1) throw new Error()
    if (stage === 'prod') await waitForTemplate(page, theme, pause)
    await checkPrompt(page, signIn.title, signIn.buttonText, theme)
    await page.locator('input[name=username]').waitFor()
    step = 'hosted signup'
    await page.getByRole('link', { name: signIn.signupActionLinkText, exact: true }).click()
    await page.waitForURL((url) => url.origin === issuer && url.pathname === '/u/signup/identifier')
    if (stage === 'prod') await waitForTemplate(page, theme, pause)
    await checkPrompt(page, signUp.title, signUp.buttonText, theme)
    if (stage === 'prod') return

    step = 'email'
    await page.getByRole('link', { name: signUp.loginActionLinkText, exact: true }).click()
    await page.waitForURL((url) => url.origin + url.pathname === login)
    await credential(page, login, 'input[name=username]', signIn.buttonText, email)
    step = 'password'
    await checkPrompt(page, passwordScreen.title, passwordScreen.buttonText, theme)
    const session = async (navigate: () => Promise<unknown>) => {
      const [response] = await Promise.all([
        page.waitForResponse((response) => {
          const url = new URL(response.url())
          return (
            url.origin === target.apiOrigin &&
            ['/users/me', '/api/users/me'].includes(url.pathname) &&
            response.request().method() === 'GET' &&
            response.frame() === page.mainFrame()
          )
        }),
        navigate(),
      ])
      if (response.status() !== 200 || !callback || authorizations !== 1) throw new Error()
      const user = await response.json()
      if (typeof user.id !== 'string' || !user.id || user.email.toLowerCase() !== email.toLowerCase()) throw new Error()
      await page.locator('header[aria-label="Application navigation"]').waitFor()
      if (page.url() !== destination || authorizations !== 1) throw new Error()
      return user.id
    }
    step = 'password submission and callback'
    const id = await session(() =>
      credential(page, `${issuer}/u/login/password`, 'input[type=password]', passwordScreen.buttonText, password),
    )
    step = 'session restoration'
    if ((await session(() => page.reload())) !== id) throw new Error()
  } catch {
    // Browser exceptions may echo fill values, response bodies and redirect URLs.
    throw new Error(`Hosted login failed at ${step}`)
  }
}

async function withBrowser(verify: (page: Page) => Promise<void>, signal?: AbortSignal) {
  if (process.env.DEBUG || process.env.NODE_DEBUG || process.env.PWDEBUG)
    throw new Error('Disable browser debug logging')
  signal?.throwIfAborted()
  // The branding process owns signal handling so it can restore attempted writes.
  const browser = await chromium.launch({
    channel: 'chrome',
    env: { PATH: process.env.PATH, HOME: process.env.HOME },
    handleSIGINT: false,
    handleSIGTERM: false,
  })
  const interrupt = () => void browser.close().catch(() => {})
  signal?.addEventListener('abort', interrupt, { once: true })
  try {
    signal?.throwIfAborted()
    const page = await browser.newPage({ locale: 'en-US', serviceWorkers: 'block', acceptDownloads: false })
    page.setDefaultTimeout(20000)
    await verify(page)
    signal?.throwIfAborted()
  } finally {
    signal?.removeEventListener('abort', interrupt)
    await browser.close()
  }
}

export async function runDevPreview() {
  await withBrowser(verifyDevPreview)
}

export async function runHostedLogin(env: NodeJS.ProcessEnv, theme: JsonObject, signal?: AbortSignal) {
  await withBrowser((page) => verifyHostedLogin(page, env, theme, (ms) => wait(ms, undefined, { signal })), signal)
  console.log('Verified hosted login')
}
