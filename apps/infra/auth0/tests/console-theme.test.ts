// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import test from 'node:test'

import targets from '../targets.json' with { type: 'json' }
import { formStyles } from '../form-styles.js'
import { parseTarget, prepareTheme, type JsonObject } from '../universal-login.js'

const read = (path: string) => readFileSync(join(import.meta.dirname, path), 'utf8')
const css = read('../../../dashboard/src/index.css')
const raw = JSON.parse(read('../branding/theme.json'))
const target = parseTarget(targets, 'dev')
const primary = (value: string) => css + '\n.dark { --primary: ' + value + '; }'

test('dark aliases propagate through the theme and its focus ring', () => {
  const theme = prepareTheme(raw, target, primary('var(--action); --action: var(--sky); --sky: #7dd3fc'))
  const colors = theme.colors as JsonObject
  assert.equal(colors.primary_button, '#7DD3FC')
  assert.equal(colors.base_focus_color, '#7DD3FC')
})

test('missing colors, cyclic aliases, unreadable text and invisible controls fail closed', () => {
  for (const value of ['var(--missing)', 'var(--action); --action: var(--primary)', '#112739']) {
    assert.throws(() => prepareTheme(raw, target, primary(value)), /Console/)
  }
  for (const key of ['header', 'input_border', 'secondary_button_border', 'links_focused_components', 'error']) {
    const changed = structuredClone(raw)
    changed.colors[key] = '--card'
    assert.throws(() => prepareTheme(changed, target, css), /contrast/)
    delete changed.colors[key]
    assert.throws(() => prepareTheme(changed, target, css), /Console/)
  }
})

test('font, type and radii follow the supplied Console files', () => {
  const updated = css.replace('/auth0/manrope-8c2def02.woff2', '/auth0/sample-1234abcd.woff2')
  const metrics = { body: 15, section: 24, control: 6, surface: 10 }
  const theme = prepareTheme(raw, target, updated, JSON.stringify(metrics))
  const fonts = theme.fonts as JsonObject
  assert.equal(fonts.font_url, target.stackOrigin + '/auth0/sample-1234abcd.woff2')
  assert.equal(fonts.reference_text_size, 16)
  assert.deepEqual(fonts.title, { bold: true, size: 150 })
  assert.deepEqual(fonts.body_text, { bold: false, size: 94 })
  const borders = theme.borders as JsonObject
  assert.equal(borders.input_border_radius, 6)
  assert.equal(borders.button_border_radius, 6)
  assert.equal(borders.widget_corner_radius, 10)
  const rendered = formStyles(theme, read('../branding/forms.css'), JSON.stringify(metrics))
  assert.match(rendered, /sample-1234abcd\.woff2/)
  assert.match(rendered, /font: 700 24px\//)
  assert.match(rendered, /font: 400 15px\//)
  assert.match(rendered, /border-radius: 6px/)
  assert.doesNotMatch(rendered, /var\(--bl-/)
  for (const invalid of [{ section: 37 }, { body: 11 }, { control: -1 }, { surface: '1px' }]) {
    assert.throws(() => prepareTheme(raw, target, css, JSON.stringify({ ...metrics, ...invalid })), /Console/)
  }
  for (const bad of ['font.woff2', 'https://example.org/font.woff2', '/auth0/sample-1234abcd.woff2?query']) {
    assert.throws(() => prepareTheme(raw, target, updated.replace('/auth0/sample-1234abcd.woff2', bad)), /Console/)
  }
})

test('the first Console sans family selects its own face even when declared later', () => {
  const updated = css
    .replace("'Manrope', 'Inter'", "'Inter', 'Manrope'")
    .replace('/fonts/InterVariable-4.001.woff2', '/auth0/inter-1234abcd.woff2')
  const theme = prepareTheme(raw, target, updated)
  assert.equal((theme.fonts as JsonObject).font_url, target.stackOrigin + '/auth0/inter-1234abcd.woff2')
  assert.throws(() => prepareTheme(raw, target, css.replace("'Manrope', 'Inter'", "'Missing', 'Inter'")), /Console/)
})
