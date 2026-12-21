// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 BoxLite AI

import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'

if (process.argv.length !== 3) throw new Error('Usage: node assets/logo/export.mjs OUTPUT_DIRECTORY')
const output = resolve(process.argv[2])

function write(path, bytes) {
  const file = join(output, path)
  mkdirSync(dirname(file), { recursive: true })
  writeFileSync(file, bytes, { flag: 'wx' })
  console.log(path)
}

function source(name) {
  return readFileSync(join(import.meta.dirname, name + '.svg'), 'utf8')
}

// Inkscape needs stroke widths in viewBox units. Convert at the intended
// layout size so a one-pixel frame spans four image pixels in a 4× PNG.
function render(svg, width, height, density, background) {
  const [, , vw, vh] = svg.match(/viewBox="([^"]+)"/)[1].split(' ').map(Number)
  const scale = Math.min(width / vw, height / vh)
  const input = svg.replace(/<path [^>]*vector-effect="non-scaling-stroke"[^>]*>/g, path =>
    path.replace(' vector-effect="non-scaling-stroke"', '')
      .replace(/stroke-width="([\d.]+)"/, (_, n) => `stroke-width="${Number((n / scale).toFixed(7))}"`))
  if (input.includes('non-scaling-stroke')) throw new Error('Unsupported non-scaling element')
  return execFileSync('inkscape', [
    '--pipe', '--export-type=png', '--export-filename=-',
    '--export-width=' + width * density, '--export-height=' + height * density,
    ...(background ? ['--export-background=' + background, '--export-background-opacity=1'] : []),
  ], { input, stdio: ['pipe', 'pipe', 'inherit'] })
}

for (const mode of ['light', 'dark']) {
  const suffix = mode === 'light' ? '' : '-dark'
  const symbol = source('boxlite-symbol' + suffix)
  write(`apps/dashboard/src/assets/boxlite-icon-on-${mode}.svg`, symbol)
  write(`assets/logo/boxlite-symbol${suffix}.png`, render(symbol, 48, 48, 4))
  for (const [kind, width, height] of [['icon', 84, 96], ['lockup', 304, 96], ['lockup-stacked', 161, 144]]) {
    const name = 'boxlite-' + kind + suffix
    const svg = source(name)
    write(`assets/logo/${name}.png`, render(svg, width, height, 4))
    if (mode === 'light' && kind !== 'lockup-stacked') {
      write(`assets/logo/${name}-onwhite.png`, render(svg, width, height, 4, 'white'))
    }
  }
  const word = 'boxlite-word' + suffix
  write(`assets/logo/${word}.png`, render(source(word), 600, 130.5, 4))
  write(`.github/assets/boxlite-banner-${mode}.png`, render(source('sources/banner-' + mode), 560, 142, 2))
}

for (const [name, prefix, width, height] of [
  ['invitation', 'black', 103, 32],
  ['login', 'light', 304, 96],
  ['account-link', 'link', 115, 36],
]) {
  const png = render(source('sources/' + name), width, height, 2)
  const hash = createHash('sha256').update(png).digest('hex')
  write(`apps/dashboard/public/auth0/boxlite-${prefix}-${hash.slice(0, 8)}.png`, png)
}

const tile = source('sources/tile')
// The home screen supplies its own mask. Square only the background, leaving the eyes rounded.
const touchTile = tile.replace(/(<rect id="tile-background"[^>]*?) rx="[^"]+"/, '$1')
if (touchTile === tile) throw new Error('Expected a rounded tile background')
write('apps/dashboard/public/apple-touch-icon.png', render(touchTile, 60, 60, 3))
write('plugins/boxlite/assets/boxlite-icon.png', render(tile, 32, 32, 16))
