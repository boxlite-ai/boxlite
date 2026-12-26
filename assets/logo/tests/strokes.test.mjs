// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 BoxLite AI

import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { test } from 'node:test'
import { fixedStrokes } from '../strokes.mjs'

const symbol = readFileSync(new URL('../one-ink/boxlite-icon-black.svg', import.meta.url), 'utf8')

test('converts the frame and dashed rear edges at the declared size', () => {
  const print = readFileSync(new URL('../print/boxlite-icon-black-print.svg', import.meta.url), 'utf8')
  assert.equal(fixedStrokes(symbol, 84, 96), print)
})

for (const [name, value] of [
  ['stroke-dasharray', '4,2'],
  ['stroke-dashoffset', '-2.75'],
  ['stroke-width', '1px'],
  ['stroke-width', '1.2.3'],
  ['stroke-width', '1 2'],
]) {
  test(`rejects unsupported ${name}="${value}" during export`, () => {
    const input = symbol.replace(new RegExp(`${name}="[^"]*"`), `${name}="${value}"`)
    assert.throws(() => fixedStrokes(input, 84, 96), new RegExp(name))
  })
}
