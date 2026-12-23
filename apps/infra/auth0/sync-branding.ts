// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { setTimeout } from 'node:timers/promises'
import { fileURLToPath } from 'node:url'
import { isDeepStrictEqual as equal } from 'node:util'

import type { BrandingArchive } from './branding-archive.js'
import { formStyles, managedCss } from './form-styles.js'
import { ownedPage, pageTemplate } from './page-template.js'
import {
  ACCOUNT_LINK_LOGO,
  FileBrandingSource,
  HttpBrandingVerifier,
  mergePromptText,
  projectManaged,
  type JsonObject,
} from './universal-login.js'

const pagePath = '/api/v2/branding/templates/universal-login'

function resourceId(value: unknown) {
  if (typeof value !== 'string' || !/^[A-Za-z0-9_-]+$/.test(value)) throw new Error('invalid Auth0 resource ID')
  return value
}

function object(value: unknown): JsonObject {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('invalid Auth0 document')
  return value as JsonObject
}

function matchesShape(value: JsonObject, template: JsonObject): boolean {
  return Object.entries(template).every(([key, expected]) => {
    const actual = value[key]
    if (typeof expected !== 'object') return typeof actual === typeof expected
    return matchesShape(object(actual), object(expected))
  })
}

interface Change {
  path: string
  write: string
  before: JsonObject
  after: JsonObject
}

async function managementApi(origin: string, client: string, secret: string, http: typeof fetch) {
  async function request(path: string, method: string, body?: JsonObject, token?: string): Promise<JsonObject> {
    const response = await http(origin + path, {
      method,
      redirect: 'error',
      signal: AbortSignal.timeout(15000),
      headers: { 'Content-Type': 'application/json', ...(token && { Authorization: 'Bearer ' + token }) },
      body: body && JSON.stringify(body),
    })
    if (response.status === 404 && method === 'GET' && path.startsWith('/api/v2/prompts/')) return {}
    if (!response.ok) throw new Error(`Auth0 ${method} ${path} failed (HTTP ${response.status})`)
    if (method === 'PATCH' || method === 'PUT') {
      await response.body?.cancel()
      return {}
    }
    return object(await response.json().catch(() => null))
  }
  const access = (
    await request('/oauth/token', 'POST', {
      grant_type: 'client_credentials',
      client_id: client,
      client_secret: secret,
      audience: origin + '/api/v2/',
    })
  ).access_token
  if (typeof access !== 'string' || !access) throw new Error('Auth0 branding token unavailable')
  return {
    get: (path: string) => request(path, 'GET', undefined, access),
    update: (item: Change, value: JsonObject) =>
      request(
        item.write,
        item.path === pagePath || item.path.startsWith('/api/v2/prompts/') ? 'PUT' : 'PATCH',
        value,
        access,
      ),
  }
}

interface Apply {
  archive: BrandingArchive
  verify: (env: NodeJS.ProcessEnv, theme: JsonObject, signal?: AbortSignal) => Promise<void>
  signal?: AbortSignal
}

export async function checkAssets(stage: string, http: typeof fetch) {
  if (stage !== 'dev' && stage !== 'prod') throw new Error('invalid branding stage')
  const desired = await new FileBrandingSource().load(stage)
  const { target, assetUrls } = desired
  await new HttpBrandingVerifier({ fetch: http }).verify(target, [
    ...assetUrls,
    new URL(ACCOUNT_LINK_LOGO, target.stackOrigin).href,
  ])
  return desired
}

export async function syncBranding(env: NodeJS.ProcessEnv, http: typeof fetch, apply?: Apply) {
  const stage = env.STAGE ?? ''
  const { GITHUB_RUN_ID: run, GITHUB_RUN_ATTEMPT: attempt, GITHUB_SHA: sha } = env
  if (apply) {
    if (
      env.GITHUB_REF !== 'refs/heads/main' ||
      !/^[1-9]\d*$/.test(run ?? '') ||
      !/^[1-9]\d*$/.test(attempt ?? '') ||
      !/^[a-f0-9]{40}$/.test(sha ?? '')
    )
      throw new Error('missing branding workflow identity')
    if (stage === 'prod' && env.VERIFIED_DEV_SHA !== sha) throw new Error('expected dev verification for this commit')
    const email = env.AUTH0_BRANDING_TEST_EMAIL
    const password = env.AUTH0_BRANDING_TEST_PASSWORD
    if (stage === 'dev' ? !email || !password : email || password) throw new Error('invalid hosted login credentials')
    if (env.DEBUG || env.NODE_DEBUG || env.PWDEBUG) throw new Error('Disable browser debug logging')
  }
  const client = env.AUTH0_BRANDING_CLIENT_ID
  const secret = env.AUTH0_BRANDING_CLIENT_SECRET
  if (!client || !secret) throw new Error('missing Auth0 branding credentials')
  const forms = new Map([
    [resourceId(env.AUTH0_VERIFICATION_FORM_ID), 'BoxLite email verification'],
    [resourceId(env.AUTH0_LINK_FORM_ID), 'BoxLite account link'],
  ])
  if (forms.size !== 2) throw new Error('duplicate Auth0 resource ID')
  const { target, theme, prompts } = await checkAssets(stage, http)
  const css = formStyles(theme, readFileSync(new URL('./branding/forms.css', import.meta.url), 'utf8'))
  const origin = 'https://' + target.auth0TenantDomain
  const { get, update } = await managementApi(origin, client, secret, http)
  const themePath = '/api/v2/branding/themes/default'
  const current = await get(themePath)
  const id = resourceId(current.themeId)
  const themeWrite = '/api/v2/branding/themes/' + id

  // Project only writable values. Never archive Form graphs or post them back.
  function state(path: string, raw: JsonObject): JsonObject {
    if (path === pagePath) {
      if (!ownedPage(raw.body)) throw new Error('unmanaged Auth0 page template')
      return { template: raw.body }
    }
    if (path === themePath) {
      if (raw.themeId !== id || raw.displayName !== 'boxlite-console' || theme.displayName !== raw.displayName)
        throw new Error('unexpected default Auth0 theme')
      const values = projectManaged(raw, theme)
      if (!matchesShape(values, theme)) throw new Error('incomplete default Auth0 theme')
      return values
    }
    if (path.startsWith('/api/v2/forms/')) {
      const form = path.slice('/api/v2/forms/'.length)
      if (raw.id !== form || raw.name !== forms.get(form)) throw new Error('unexpected Auth0 Form')
      const existing = (raw.style as JsonObject | undefined)?.css ?? ''
      if (
        typeof existing !== 'string' ||
        (existing && existing !== managedCss(existing.split('\n').slice(1).join('\n')))
      )
        throw new Error('unmanaged CSS on Auth0 Form')
      return { style: { css: existing } }
    }
    return raw
  }

  const resources: Change[] = [{ path: themePath, write: themeWrite, before: state(themePath, current), after: theme }]
  for (const form of forms.keys()) {
    const path = '/api/v2/forms/' + form
    resources.push({ path, write: path, before: state(path, await get(path)), after: { style: { css } } })
  }
  for (const { prompt, language, text } of prompts) {
    if (language !== 'en') continue
    const path = '/api/v2/prompts/' + prompt + '/custom-text/en'
    const before = await get(path)
    resources.push({ path, write: path, before, after: mergePromptText(before, text) })
  }
  if (stage === 'prod') {
    resources.push({
      path: pagePath,
      write: pagePath,
      before: state(pagePath, await get(pagePath)),
      after: { template: pageTemplate(theme) },
    })
  }
  const pending = resources.filter(({ before, after }) => !equal(before, after))
  if (!apply) {
    for (const { path } of pending) console.log('Would update ' + path)
    return
  }

  const { archive, verify, signal } = apply
  const key = `auth0-branding/${stage}/${run}-${attempt}/`
  const revision = { origin, run, attempt, sha }
  const live = async (item: Change) => state(item.path, await get(item.path))
  async function write(item: Change, value: JsonObject) {
    await update(item, value)
    if (!equal(await live(item), value)) throw new Error('Auth0 readback mismatch for ' + item.path)
  }

  async function restore(changes: Change[]) {
    const conflicts = []
    for (const item of [...changes].reverse()) {
      try {
        const value = await live(item)
        if (equal(value, item.before)) continue
        if (!equal(value, item.after)) throw new Error('drift')
        await write(item, item.before)
      } catch {
        conflicts.push(item.path)
      }
    }
    if (conflicts.length) throw new Error('Check Auth0 recovery for ' + conflicts.join(', '))
  }

  // Keep recovery in the same attempt as the writes. A previous snapshot
  // cannot authorize another write, even if its values still happen to match.
  signal?.throwIfAborted()
  await archive.create(key + 'before.json', JSON.stringify({ revision, resources }))
  const attempted: Change[] = []
  try {
    for (const item of pending) {
      if (!equal(await live(item), item.before)) throw new Error('Auth0 state changed for ' + item.path)
      signal?.throwIfAborted()
      attempted.push(item)
      await write(item, item.after)
    }
    signal?.throwIfAborted()
    await verify(env, theme, signal)
    const verified = []
    for (const item of resources) {
      signal?.throwIfAborted()
      const value = await live(item)
      if (!equal(value, item.after)) throw new Error('Auth0 state changed during hosted verification for ' + item.path)
      verified.push({ path: item.path, value })
    }
    signal?.throwIfAborted()
    await archive.create(key + 'verified.json', JSON.stringify({ revision, resources: verified }))
  } catch (error) {
    await restore(attempted)
    throw error
  }
}

if (fileURLToPath(import.meta.url) === resolve(process.argv[1] ?? '')) {
  const mode = process.argv[2] ?? '--preview'
  const http: typeof fetch = async (url, init) => {
    // Pace Management API calls within the free tenant's sustained rate.
    if (String(url).includes('.auth0.com/api/v2/')) await setTimeout(525)
    return fetch(url, init)
  }
  if (mode === '--assets') {
    for (const stage of ['dev', 'prod']) await checkAssets(stage, http)
  } else if (mode === '--preview') {
    await syncBranding(process.env, http)
  } else if (mode === '--apply') {
    const stage = process.env.STAGE
    if (stage !== 'dev' && stage !== 'prod') throw new Error('invalid branding stage')
    const controller = new AbortController()
    for (const event of ['SIGINT', 'SIGTERM']) process.once(event, () => controller.abort())
    const { runHostedLogin } = await import('./tests/hosted-login.js')
    const { openArchive } = await import('./branding-archive.js')
    await syncBranding(process.env, http, {
      archive: await openArchive(stage),
      verify: runHostedLogin,
      signal: controller.signal,
    })
  } else throw new Error('invalid branding operation')
}
