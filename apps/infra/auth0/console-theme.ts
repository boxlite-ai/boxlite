// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { readFileSync } from 'node:fs'
import type { JsonObject } from './universal-login.js'

export function consolePixels(
  source = readFileSync(new URL('../../dashboard/console-theme.json', import.meta.url), 'utf8'),
) {
  const values = JSON.parse(source)
  function pixels(key: string, min: number, max: number): number {
    const value = values?.[key]
    if (!Number.isInteger(value) || value < min || value > max) throw new Error(`invalid Console ${key} size`)
    return value
  }
  const body = pixels('body', 12, 24)
  return {
    body,
    section: pixels('section', body, 36),
    control: pixels('control', 1, 10),
    surface: pixels('surface', 0, 50),
  }
}

export function consoleFont(css: string) {
  const family = /--font-sans:\s*['"]?([\w -]+)['"]?\s*,/.exec(css)?.[1]
  for (const [, face] of css.matchAll(/@font-face\s*\{([^{}]+)\}/g)) {
    if (!family || /font-family:\s*['"]?([\w -]+)['"]?\s*;/.exec(face)?.[1] !== family) continue
    const path = /src:\s*url\(['"]?(\/auth0\/[\w-]+-[a-f0-9]{8}\.woff2)['"]?\)/.exec(face)?.[1]
    if (path) return path
  }
  throw new Error('expected a versioned Console sans font')
}

function luminance(colors: JsonObject, key: string) {
  const color = colors[key]
  if (typeof color !== 'string' || !/^#[\da-f]{6}$/i.test(color)) throw new Error(`invalid Console color ${key}`)
  const [r, g, b] = [1, 3, 5].map((offset) => {
    const channel = Number.parseInt(color.slice(offset, offset + 2), 16) / 255
    return channel <= 0.04045 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4
  })
  return 0.2126 * r + 0.7152 * g + 0.0722 * b
}

// Check the colors as paired on prompts and Forms. The outer card border is decorative.
export function checkContrast(colors: JsonObject) {
  if (!colors.widget_border || colors.captcha_widget_theme !== 'dark') throw new Error('incomplete dark Console theme')
  function check(background: string, minimum: number, ...roles: string[]) {
    const base = luminance(colors, background)
    for (const role of roles) {
      const ink = luminance(colors, role)
      if ((Math.max(ink, base) + 0.05) / (Math.min(ink, base) + 0.05) < minimum) {
        throw new Error(`low Console contrast for ${role} on ${background}`)
      }
    }
  }
  check(
    'widget_background',
    4.5,
    'header',
    'body_text',
    'input_labels_placeholders',
    'secondary_button_label',
    'links_focused_components',
    'base_focus_color',
    'error',
    'success',
  )
  check('widget_background', 3, 'primary_button', 'secondary_button_border', 'input_border')
  check('primary_button', 4.5, 'primary_button_label')
  check('base_hover_color', 4.5, 'secondary_button_label')
  check('read_only_background', 4.5, 'input_labels_placeholders')
  check('input_background', 4.5, 'input_filled_text', 'input_labels_placeholders')
  check('input_background', 3, 'input_border', 'base_focus_color', 'icons', 'error')
}
