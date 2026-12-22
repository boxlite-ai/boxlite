// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { isDeepStrictEqual } from 'node:util'

import targets from './targets.json' with { type: 'json' }
import {
  ACCOUNT_LINK_LOGO,
  HttpBrandingVerifier,
  parseTarget,
  prepareTheme,
  projectManaged,
  type JsonObject,
} from './universal-login.js'

function managedCss(body: string) {
  return `/* BoxLite ${createHash('sha256').update(body).digest('hex')} */\n${body}`
}

export function formStyles(theme: JsonObject, stylesheet: string) {
  const url = (theme.fonts as JsonObject).font_url
  if (typeof url !== 'string' || !/^https:\/\/[\w.-]+\/auth0\/[\w-]+-[a-f0-9]{8}\.woff2$/.test(url)) {
    throw new Error('expected a versioned Console font')
  }
  const rules = stylesheet.replace(/var\(--bl-(\w+)\)/g, (_, key: string) => {
    const color = (theme.colors as JsonObject)[key]
    if (typeof color !== 'string' || !/^#[a-f0-9]{6}$/i.test(color)) throw new Error(`invalid Form color ${key}`)
    return color
  })
  const css = managedCss(
    `@font-face{font-family:'BoxLite Console';src:url('${url}') format('woff2');font-weight:300 800;font-display:swap}\n${rules.trim()}`,
  )
  if (css.length > 5000 || !rules.trim() || css.includes('var(--bl-')) throw new Error('invalid Auth0 Form CSS')
  return css
}

function resourceId(value: unknown) {
  if (typeof value !== 'string' || !/^[A-Za-z0-9_-]+$/.test(value)) throw new Error('invalid Auth0 resource ID')
  return value
}

export async function syncBranding(
  env: NodeJS.ProcessEnv,
  read: (path: string) => string,
  http: typeof fetch,
  apply: boolean,
) {
  const target = parseTarget(targets, env.STAGE ?? '')
  const client = env.AUTH0_BRANDING_CLIENT_ID
  const secret = env.AUTH0_BRANDING_CLIENT_SECRET
  if (!client || !secret) throw new Error('missing Auth0 branding credentials')
  const forms = [
    { name: 'BoxLite email verification', id: resourceId(env.AUTH0_VERIFICATION_FORM_ID) },
    { name: 'BoxLite account link', id: resourceId(env.AUTH0_LINK_FORM_ID) },
  ]
  const theme = prepareTheme(
    JSON.parse(read('apps/infra/auth0/branding/theme.json')),
    target,
    read('apps/dashboard/src/index.css'),
  )
  const css = formStyles(theme, read('apps/infra/auth0/branding/forms.css'))
  await new HttpBrandingVerifier({ fetch: http }).verify(target, [
    String((theme.widget as JsonObject).logo_url),
    String((theme.fonts as JsonObject).font_url),
    new URL(ACCOUNT_LINK_LOGO, target.stackOrigin).href,
  ])

  const origin = `https://${target.auth0TenantDomain}`
  async function request(path: string, method: string, body?: JsonObject, token?: string) {
    const response = await http(origin + path, {
      method,
      redirect: 'error',
      signal: AbortSignal.timeout(15000),
      headers: { 'Content-Type': 'application/json', ...(token && { Authorization: `Bearer ${token}` }) },
      body: body && JSON.stringify(body),
    })
    if (!response.ok) throw new Error(`Auth0 ${method} ${path} failed (HTTP ${response.status})`)
    if (method === 'PATCH') {
      await response.body?.cancel()
      return {}
    }
    const value = await response.json().catch(() => null)
    if (!value || typeof value !== 'object' || Array.isArray(value))
      throw new Error(`invalid Auth0 response from ${path}`)
    return value as JsonObject
  }
  const { access_token: token } = await request('/oauth/token', 'POST', {
    grant_type: 'client_credentials',
    client_id: client,
    client_secret: secret,
    audience: `${origin}/api/v2/`,
  })
  if (typeof token !== 'string' || !token) throw new Error('Auth0 branding token unavailable')
  const get = (path: string) => request(path, 'GET', undefined, token)
  const themePath = '/api/v2/branding/themes/default'
  const current = await get(themePath)
  const id = resourceId(current.themeId)
  if (current.displayName !== 'boxlite-console' || theme.displayName !== current.displayName) {
    throw new Error('unexpected default Auth0 theme')
  }

  // Validate every target before the first write. Never send a Form graph back.
  const resources = [{ path: themePath, write: `/api/v2/branding/themes/${id}`, before: current, desired: theme }]
  for (const form of forms) {
    const path = `/api/v2/forms/${form.id}`
    const before = await get(path)
    if (before.id !== form.id || before.name !== form.name) throw new Error(`unexpected Form for ${form.name}`)
    const existing = (before.style as JsonObject | undefined)?.css ?? ''
    if (typeof existing !== 'string' || (existing && existing !== managedCss(existing.split('\n').slice(1).join('\n'))))
      throw new Error(`unmanaged CSS on ${form.name}`)
    resources.push({ path, write: path, before, desired: { style: { css } } })
  }

  for (const { path, write, before, desired } of resources) {
    const matches = (value: JsonObject) => isDeepStrictEqual(projectManaged(value, desired), desired)
    if (matches(before)) {
      console.log(`Verified ${path} unchanged`)
      continue
    }
    console.log(`${apply ? 'Updating' : 'Would update'} ${path}`)
    if (!apply) continue
    if (!isDeepStrictEqual(await get(path), before)) throw new Error(`Auth0 state changed for ${path}`)
    await request(write, 'PATCH', desired, token)
    const after = await get(path)
    if (!matches(after) || after.id !== before.id || after.themeId !== before.themeId || after.name !== before.name) {
      throw new Error(`Auth0 readback mismatch for ${path}`)
    }
    console.log(`Verified ${path}`)
  }
}

if (fileURLToPath(import.meta.url) === resolve(process.argv[1] ?? '')) {
  // Read blobs only. The release can differ from the workflow owning credentials and targets.
  const cwd = process.env.GITHUB_WORKSPACE ? join(process.env.GITHUB_WORKSPACE, 'branding-source') : process.cwd()
  const read = (path: string) =>
    execFileSync('git', ['show', `HEAD:${path}`], { cwd, encoding: 'utf8', env: { PATH: process.env.PATH } })
  await syncBranding(process.env, read, fetch, process.argv[2] === '--apply')
}
