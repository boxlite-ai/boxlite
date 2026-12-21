// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

import { type JsonObject, parseTarget, prepareTheme } from '../auth0/universal-login.js'

const bootstrapRoot = dirname(fileURLToPath(import.meta.url))
const auth0Root = join(bootstrapRoot, '..', 'auth0')

/**
 * The Form shares the login font but displays a compact logo at 36 px.
 * Both assets come from the dashboard for the tenant's stage.
 * Unknown tenants keep Auth0's defaults.
 */
function loginPageAssets(tenant: string) {
  const targets = JSON.parse(readFileSync(join(auth0Root, 'targets.json'), 'utf8')) as JsonObject
  const stage = Object.keys(targets).find((name) => (targets[name] as JsonObject)?.auth0TenantDomain === tenant)
  if (!stage) return { fontUrl: null, logoUrl: null }
  const target = parseTarget(targets, stage)
  const theme = prepareTheme(
    JSON.parse(readFileSync(join(auth0Root, 'branding', 'theme.json'), 'utf8')) as JsonObject,
    target,
  )
  const fontUrl = (theme.fonts as JsonObject).font_url
  return {
    fontUrl: typeof fontUrl === 'string' ? fontUrl : null,
    logoUrl: new URL('/auth0/boxlite-link-624b304d.png', target.stackOrigin).href,
  }
}

/**
 * The account link Form for `tenant` with its custom fields' code read in:
 * each CUSTOM component names a file in `auth0/account-link-form/`, and the
 * page's styles, font and logo fill the placeholders in the field that adds
 * them.
 */
export function loadAccountLinkForm(tenant: string) {
  const directory = join(bootstrapRoot, 'auth0', 'account-link-form')
  const form = JSON.parse(readFileSync(join(bootstrapRoot, 'auth0', 'account-link-form.json'), 'utf8'))
  const { fontUrl, logoUrl } = loginPageAssets(tenant)
  const placeholders: Record<string, string> = {
    __LINK_FORM_CSS_JSON__: JSON.stringify(readFileSync(join(directory, 'link-form.css'), 'utf8')),
    __LINK_FONT_URL_JSON__: JSON.stringify(fontUrl),
    __LINK_LOGO_URL_JSON__: JSON.stringify(logoUrl),
  }
  for (const node of form.nodes) {
    for (const component of node.config?.components ?? []) {
      if (component.type !== 'CUSTOM') continue
      let code = readFileSync(join(directory, component.config.code), 'utf8')
      for (const [placeholder, value] of Object.entries(placeholders)) code = code.replace(placeholder, () => value)
      component.config.code = code
    }
  }
  return form
}
