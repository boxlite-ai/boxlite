// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { appendFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { setTimeout } from 'node:timers/promises'
import { fileURLToPath } from 'node:url'
import { isDeepStrictEqual as equal } from 'node:util'

import type { BrandingArchive } from './branding-archive.js'
import { formStyles, managedCss } from './form-styles.js'
import { ownedPage, pageRevision, pageTemplate } from './page-template.js'
import targets from './targets.json' with { type: 'json' }
import {
  ACCOUNT_LINK_LOGO,
  HttpBrandingVerifier,
  parseTarget,
  prepareTheme,
  projectManaged,
  type JsonObject,
} from './universal-login.js'

const pagePath = '/api/v2/branding/templates/universal-login'
const prompts = [
  'consent',
  'device-flow',
  'email-otp-challenge',
  'login-email-verification',
  'login',
  'login-id',
  'login-password',
  'logout',
  'reset-password',
  'signup',
  'signup-id',
  'signup-password',
]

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

// Auth0 PUT replaces all custom text for one prompt and language.
function mergeText(current: JsonObject, overrides: JsonObject) {
  const merged = { ...current }
  for (const [screen, value] of Object.entries(overrides)) {
    const fields = object(value)
    if (
      !/^[a-z][a-z-]+$/.test(screen) ||
      !Object.keys(fields).length ||
      Object.entries(fields).some(
        ([key, text]) =>
          !/^[a-z][a-zA-Z-]+$/.test(key) || typeof text !== 'string' || !text.trim() || /[<>]/.test(text),
      )
    )
      throw new Error('invalid prompt text')
    merged[screen] = { ...object(current[screen] ?? {}), ...fields }
  }
  return merged
}

type Mode = '--preview' | '--preflight' | '--apply' | '--verify' | '--restore'
interface Change {
  path: string
  write: string
  before: JsonObject
  after: JsonObject
}

function releaseInputs(target: ReturnType<typeof parseTarget>, read: (path: string) => string) {
  // Bind the trusted markup to the same digest in dev and prod.
  const hash = createHash('sha256').update('page-template\0').update(pageRevision).update('\0')
  const input = (path: string) => {
    const data = read(path)
    hash.update(path).update('\0').update(data).update('\0')
    return data
  }
  const root = 'apps/infra/auth0/branding/'
  const metrics = input('apps/dashboard/console-theme.json')
  const theme = prepareTheme(
    JSON.parse(input(root + 'theme.json')),
    target,
    input('apps/dashboard/src/index.css'),
    metrics,
  )
  const css = formStyles(theme, input(root + 'forms.css'), metrics)
  const copy = prompts.map((name) => ({
    path: '/api/v2/prompts/' + name + '/custom-text/en',
    text: object(JSON.parse(input(root + 'prompts/en/' + name + '.json'))),
  }))
  const digest = 'sha256:' + hash.digest('hex')
  return { theme, css, copy, digest }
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

export async function syncBranding(
  env: NodeJS.ProcessEnv,
  read: (path: string) => string,
  http: typeof fetch,
  mode: Mode,
  archive?: BrandingArchive,
) {
  const target = parseTarget(targets, env.STAGE ?? '')
  const client = env.AUTH0_BRANDING_CLIENT_ID
  const secret = env.AUTH0_BRANDING_CLIENT_SECRET
  if (!client || !secret) throw new Error('missing Auth0 branding credentials')
  const forms = new Map([
    [resourceId(env.AUTH0_VERIFICATION_FORM_ID), 'BoxLite email verification'],
    [resourceId(env.AUTH0_LINK_FORM_ID), 'BoxLite account link'],
  ])
  if (forms.size !== 2) throw new Error('duplicate Auth0 resource ID')
  const { theme, css, copy, digest } = releaseInputs(target, read)
  if (env.GITHUB_ACTIONS && target.stage === 'prod' && mode !== '--preview' && !env.EXPECTED_DIGEST)
    throw new Error('missing approved dev branding digest')
  if (env.EXPECTED_DIGEST && digest !== env.EXPECTED_DIGEST) throw new Error('Auth0 release digest mismatch')
  if (mode !== '--preflight' && mode !== '--restore') {
    await new HttpBrandingVerifier({ fetch: http }).verify(target, [
      String((theme.widget as JsonObject).logo_url),
      String((theme.fonts as JsonObject).font_url),
      new URL(ACCOUNT_LINK_LOGO, target.stackOrigin).href,
    ])
  }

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

  // Recovery checks each live resource independently so drift on one cannot
  // prevent safe recovery of the rest.
  const restoring = mode === '--restore'
  const resources: Change[] = [
    { path: themePath, write: themeWrite, before: restoring ? {} : state(themePath, current), after: theme },
  ]
  for (const form of forms.keys()) {
    const path = '/api/v2/forms/' + form
    resources.push({
      path,
      write: path,
      before: restoring ? {} : state(path, await get(path)),
      after: { style: { css } },
    })
  }
  for (const { path, text } of copy) {
    const before = restoring ? {} : await get(path)
    resources.push({ path, write: path, before, after: mergeText(before, text) })
  }
  if (target.stage === 'prod') {
    resources.push({
      path: pagePath,
      write: pagePath,
      before: restoring ? {} : state(pagePath, await get(pagePath)),
      after: { template: pageTemplate(theme) },
    })
  }
  const pending = resources.filter(({ before, after }) => !equal(before, after))
  if (mode === '--preview' || mode === '--preflight') {
    for (const { path } of pending) console.log('Would update ' + path)
    return digest
  }

  const { GITHUB_RUN_ID: run, GITHUB_RUN_ATTEMPT: attempt, RELEASE_SHA: sha } = env
  if (
    !archive ||
    !/^[1-9]\d*$/.test(run ?? '') ||
    !/^[1-9]\d*$/.test(attempt ?? '') ||
    !/^[a-f0-9]{40}$/.test(sha ?? '')
  )
    throw new Error('missing branding archive or release identity')
  const key = `auth0-branding/${target.stage}/${run}-${attempt}/`
  const release = { origin, run, attempt, sha, digest }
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

  if (mode === '--apply') {
    await archive.create(key + 'before.json', JSON.stringify({ release, resources }))
    const attempted = []
    try {
      for (const item of pending) {
        if (!equal(await live(item), item.before)) throw new Error('Auth0 state changed for ' + item.path)
        attempted.push(item)
        await write(item, item.after)
      }
    } catch (error) {
      await restore(attempted)
      throw error
    }
  } else {
    const saved = JSON.parse(await archive.read(key + 'before.json'))
    if (
      !equal(saved.release, release) ||
      !Array.isArray(saved.resources) ||
      saved.resources.length !== resources.length ||
      resources.some(({ path, write }, i) => {
        const entry = saved.resources[i]
        return (
          entry?.path !== path || entry.write !== write || (path === pagePath && !ownedPage(entry.before?.template))
        )
      })
    )
      throw new Error('wrong branding snapshot')
    if (mode === '--restore') {
      // Only the prior values come from storage. Bind each expected change
      // to the release inputs and never accept additional writable fields.
      const changes = resources.map((item, i) => {
        const before = object(saved.resources[i].before)
        const isPrompt = item.path.startsWith('/api/v2/prompts/')
        const after = isPrompt ? mergeText(before, item.after) : item.after
        if (
          !equal(after, saved.resources[i].after) ||
          (!isPrompt && (!matchesShape(before, after) || !equal(projectManaged(before, after), before)))
        )
          throw new Error('invalid branding snapshot for ' + item.path)
        return { ...item, before, after }
      })
      await restore(changes)
    } else {
      if (pending.length || resources.some(({ before }, i) => !equal(before, saved.resources[i].after)))
        throw new Error('Auth0 state changed during hosted verification')
      await archive.create(key + 'verified.json', JSON.stringify({ release, resources }))
    }
  }
  return digest
}

// Only data blobs at the pinned release commit may cross into this workflow.
export function readRelease(path: string) {
  const cwd = process.env.GITHUB_WORKSPACE ? join(process.env.GITHUB_WORKSPACE, 'branding-source') : process.cwd()
  const revision = process.env.RELEASE_SHA ?? 'HEAD'
  if (revision !== 'HEAD' && !/^[0-9a-f]{40}$/.test(revision)) throw new Error('invalid release SHA')
  return execFileSync('git', ['show', `${revision}:${path}`], {
    cwd,
    encoding: 'utf8',
    env: { PATH: process.env.PATH },
  })
}

if (fileURLToPath(import.meta.url) === resolve(process.argv[1] ?? '')) {
  const mode = process.argv[2] ?? '--preview'
  if (!['--preview', '--preflight', '--apply', '--verify', '--restore'].includes(mode))
    throw new Error('invalid branding operation')
  const archive =
    mode === '--preview' || mode === '--preflight'
      ? undefined
      : await (await import('./branding-archive.js')).openArchive(parseTarget(targets, process.env.STAGE ?? '').stage)
  const digest = await syncBranding(
    process.env,
    readRelease,
    async (url, init) => {
      // Pace Management API calls within the free tenant's sustained rate.
      if (String(url).includes('.auth0.com/api/v2/')) await setTimeout(525)
      return fetch(url, init)
    },
    mode as Mode,
    archive,
  )
  if (mode === '--preflight' && process.env.GITHUB_OUTPUT)
    appendFileSync(process.env.GITHUB_OUTPUT, `digest=${digest}\n`)
}
