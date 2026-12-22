// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { createHash } from 'node:crypto'
import { consolePixels } from './console-theme.js'
import type { JsonObject } from './universal-login.js'

export function managedCss(body: string) {
  return `/* BoxLite ${createHash('sha256').update(body).digest('hex')} */\n${body}`
}

export function formStyles(theme: JsonObject, stylesheet: string, metrics?: string) {
  const url = (theme.fonts as JsonObject).font_url
  if (typeof url !== 'string' || !/^https:\/\/[\w.-]+\/auth0\/[\w-]+-[a-f0-9]{8}\.woff2$/.test(url)) {
    throw new Error('expected a versioned Console font')
  }
  const pixels = consolePixels(metrics)
  const rules = stylesheet.replace(/var\(--bl-(\w+)\)/g, (_, key: string) => {
    if (key === 'body' || key === 'section' || key === 'control') return `${pixels[key]}px`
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
