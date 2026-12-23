// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { createHash } from 'node:crypto'
import { appendFileSync, readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { setTimeout } from 'node:timers/promises'
import { fileURLToPath } from 'node:url'
import { isDeepStrictEqual as equal } from 'node:util'

import { openArchive, type BrandingArchive } from './branding-archive.js'
import { formStyles, managedCss } from './form-styles.js'
import { ownedPage, pageTemplate } from './page-template.js'
import {
  ACCOUNT_LINK_LOGO,
  canonicalJson,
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

// Auth0 replaces an entire language on PUT. Split out only the owned keys for
// comparison and recovery, retaining the rest from the most recent read.
function promptParts(raw: JsonObject, managed: JsonObject) {
  const owned: JsonObject = {}
  const other = { ...raw }
  for (const [screen, fields] of Object.entries(managed)) {
    if (!Object.hasOwn(raw, screen)) continue
    const rest = { ...object(raw[screen]) }
    const selected: JsonObject = {}
    for (const field of Object.keys(object(fields))) {
      if (Object.hasOwn(rest, field)) selected[field] = rest[field]
      delete rest[field]
    }
    if (Object.keys(selected).length) owned[screen] = selected
    if (Object.keys(rest).length) other[screen] = rest
    else delete other[screen]
  }
  return { owned, other }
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
  restore?: boolean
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
  if (stage !== 'dev' && stage !== 'prod') throw new Error('invalid branding stage')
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
    if (!apply.restore && (stage === 'dev' ? !email || !password : email || password))
      throw new Error('invalid hosted login credentials')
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
  const { target, theme, prompts } =
    apply && !apply.restore ? await checkAssets(stage, http) : await new FileBrandingSource().load(stage)
  const origin = 'https://' + target.auth0TenantDomain
  const key = 'auth0-branding/' + stage + '/' + run + '-' + attempt + '/'
  const revision = { origin, run, attempt, sha }
  const themePath = '/api/v2/branding/themes/default'
  const desired = new Map<string, JsonObject>([[themePath, theme]])
  const css = formStyles(theme, readFileSync(new URL('./branding/forms.css', import.meta.url), 'utf8'))
  for (const form of forms.keys()) desired.set('/api/v2/forms/' + form, { style: { css } })
  for (const { prompt, language, text } of prompts)
    if (language === 'en') desired.set('/api/v2/prompts/' + prompt + '/custom-text/en', text)
  if (stage === 'prod') desired.set(pagePath, { template: pageTemplate(theme) })

  const { get, update } = await managementApi(origin, client, secret, http)
  // Project only writable values. Never archive Form graphs or post them back.
  function state(path: string, raw: JsonObject, write: string): JsonObject {
    if (path === pagePath) {
      if (!ownedPage(raw.body)) throw new Error('unmanaged Auth0 page template')
      return { template: raw.body }
    }
    if (path === themePath) {
      if (
        '/api/v2/branding/themes/' + resourceId(raw.themeId) !== write ||
        raw.displayName !== 'boxlite-console' ||
        theme.displayName !== raw.displayName
      )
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
    return promptParts(raw, object(desired.get(path))).owned
  }

  const live = async (item: Change) => state(item.path, await get(item.path), item.write)
  async function write(item: Change, value: JsonObject, raw: JsonObject) {
    const body = item.path.startsWith('/api/v2/prompts/')
      ? mergePromptText(promptParts(raw, item.after).other, value)
      : value
    await update(item, body)
    if (!equal(await live(item), value)) throw new Error('Auth0 readback mismatch for ' + item.path)
  }

  async function restore(changes: Change[]) {
    const conflicts = []
    for (const item of [...changes].reverse()) {
      try {
        const raw = await get(item.path)
        const value = state(item.path, raw, item.write)
        if (equal(value, item.before)) continue
        if (!equal(value, item.after)) throw new Error('drift')
        await write(item, item.before, raw)
      } catch {
        conflicts.push(item.path)
      }
    }
    if (conflicts.length) throw new Error('Check Auth0 recovery for ' + conflicts.join(', '))
  }

  if (apply?.restore) {
    const { archive } = apply
    const snapshot = archive.read(key + 'before.json')
    if (!snapshot || archive.read(key + 'verified.json') || archive.read(key + 'restored.json')) return
    const saved = JSON.parse(snapshot)
    if (!equal(saved.revision, revision) || !Array.isArray(saved.resources))
      throw new Error('Mismatched branding snapshot')
    const attempted: Change[] = []
    for (const [index, item] of saved.resources.entries()) {
      if (
        !desired.has(item.path) ||
        (item.path === themePath
          ? !/^\/api\/v2\/branding\/themes\/[A-Za-z0-9_-]+$/.test(item.write)
          : item.write !== item.path)
      )
        throw new Error('Invalid recovery target')
      if (archive.read(key + 'attempt-' + index + '.json') !== undefined) attempted.push(item)
    }
    await restore(attempted)
    await archive.create(key + 'restored.json', 'true')
    return
  }

  const resources: Change[] = []
  for (const [path, value] of desired) {
    const raw = await get(path)
    const write = path === themePath ? '/api/v2/branding/themes/' + resourceId(raw.themeId) : path
    const before = state(path, raw, write)
    resources.push({ path, write, before, after: value })
  }
  const pending = resources.filter(({ before, after }) => !equal(before, after))
  const digest = createHash('sha256')
    .update(canonicalJson({ origin, resources: resources.map((item) => ({ ...item })) }))
    .digest('hex')
  if (!apply) {
    const labels = pending.map(({ path }) => forms.get(path.slice('/api/v2/forms/'.length)) ?? path)
    for (const name of labels) console.log('Would update ' + name)
    return { labels, digest }
  }
  if (env.AUTH0_PLAN_DIGEST !== undefined && digest !== env.AUTH0_PLAN_DIGEST)
    throw new Error('Branding plan changed after preview. Run a new preview.')
  const { archive, verify, signal } = apply
  // Keep recovery in the same attempt as the writes. A previous snapshot
  // cannot authorize another write, even if its values still happen to match.
  signal?.throwIfAborted()
  await archive.create(key + 'before.json', JSON.stringify({ revision, resources }))
  const attempted: Change[] = []
  try {
    for (const item of pending) {
      const raw = await get(item.path)
      if (!equal(state(item.path, raw, item.write), item.before))
        throw new Error('Auth0 state changed for ' + item.path)
      signal?.throwIfAborted()
      await archive.create(key + 'attempt-' + resources.indexOf(item) + '.json', 'true')
      attempted.push(item)
      await write(item, item.after, raw)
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
    try {
      await restore(attempted)
      await archive.create(key + 'restored.json', 'true')
    } catch (recovery) {
      throw new AggregateError([error, recovery], 'Auth0 branding failed. ' + (recovery as Error).message)
    }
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
    const result = await syncBranding(process.env, http)
    if (!result) throw new Error('Missing plan')
    const { labels, digest } = result
    if (process.env.GITHUB_OUTPUT)
      appendFileSync(process.env.GITHUB_OUTPUT, 'changed=' + (labels.length > 0) + '\ndigest=' + digest + '\n')
    if (process.env.GITHUB_STEP_SUMMARY)
      appendFileSync(
        process.env.GITHUB_STEP_SUMMARY,
        labels.length
          ? '### Planned Auth0 updates\n\n' + labels.map((label) => '- ' + label).join('\n') + '\n'
          : '### Auth0 branding matches. No updates needed.\n',
      )
  } else if (mode === '--dev-preview') {
    const { runDevPreview } = await import('./tests/hosted-login.js')
    await runDevPreview()
  } else if (mode === '--apply' || mode === '--restore') {
    if (mode === '--apply' && !/^[a-f0-9]{64}$/.test(process.env.AUTH0_PLAN_DIGEST ?? ''))
      throw new Error('Missing approved branding plan')
    const controller = new AbortController()
    for (const event of ['SIGINT', 'SIGTERM']) process.once(event, () => controller.abort())
    await syncBranding(process.env, http, {
      archive: openArchive(),
      restore: mode === '--restore',
      verify: async (...args) => (await import('./tests/hosted-login.js')).runHostedLogin(...args),
      signal: controller.signal,
    })
  } else throw new Error('invalid branding operation')
}
