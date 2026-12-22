// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'
import type { JsonObject } from './universal-login.js'

// Only this trusted checkout supplies markup. Release data supplies validated colors.
const source = readFileSync(new URL('./branding/page.html', import.meta.url), 'utf8')
const digest = (body: string) => createHash('sha256').update(body).digest('hex')
export const pageRevision = digest(source)

function stamp(body: string) {
  return body + '<!-- BoxLite ' + digest(body) + ' -->'
}

export function ownedPage(value: unknown): value is string {
  if (typeof value !== 'string') return false
  const offset = value.lastIndexOf('<!-- BoxLite ')
  return offset > 0 && value === stamp(value.slice(0, offset))
}

export function pageTemplate(theme: JsonObject) {
  const palette = { ...(theme.colors as JsonObject), ...(theme.page_background as JsonObject) }
  // Use system sans until the Console serves the versioned Manrope face.
  const system = String((theme.fonts as JsonObject)?.font_url).endsWith('/ibm-plex-mono-400-ba204497.woff2')
    ? '#bl-prompt :is(h1, p, input, button, label, a) { font-family: system-ui, sans-serif; }'
    : ''
  return stamp(
    source.replace('/*@@SANS@@*/', system).replace(/@@(\w+)@@/g, (_, key: string) => {
      const color = palette[key]
      if (typeof color !== 'string' || !/^#[a-f\d]{6}$/i.test(color)) throw new Error('invalid page color ' + key)
      return color
    }),
  )
}
