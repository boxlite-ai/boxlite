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

// Convert CSS pixels to drawing units at the intended size for renderers
// that scale strokes with the artwork. Dash spacing uses the same units.
function fixedStrokes(svg, width, height) {
  const [, , vw, vh] = svg.match(/viewBox="([^"]+)"/)[1].split(' ').map(Number)
  const scale = Math.min(width / vw, height / vh)
  const drawingUnits = pixels => String(Number((pixels / scale).toFixed(7)))
  const input = svg.replace(/<path [^>]*vector-effect="non-scaling-stroke"[^>]*>/g, path =>
    path.replace(' vector-effect="non-scaling-stroke"', '')
      .replace(/stroke-(?:width|dasharray|dashoffset)="[\d. ]+"/g, attribute =>
        attribute.replace(/[\d.]+/g, drawingUnits)))
  if (input.includes('non-scaling-stroke')) throw new Error('Unsupported non-scaling element')
  return input
}

function render(svg, width, height, density, background) {
  const input = fixedStrokes(svg, width, height)
  return execFileSync('inkscape', [
    '--pipe', '--export-type=png', '--export-filename=-',
    '--export-width=' + width * density, '--export-height=' + height * density,
    ...(background ? ['--export-background=' + background, '--export-background-opacity=1'] : []),
  ], { input, stdio: ['pipe', 'pipe', 'inherit'] })
}

function layer(svg) {
  return svg.match(/<svg[^>]*>([\s\S]*)<\/svg>/)[1].trim()
}

function svg(width, height, viewBox, drawing) {
  return `<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}" viewBox="${viewBox}" role="img" aria-label="BoxLite">\n${drawing}\n</svg>\n`
}

function kit(name, drawing, width, height, onWhite = false) {
  write(`assets/logo/${name}.svg`, drawing)
  write(`assets/logo/${name}.png`, render(drawing, width, height, 4))
  if (onWhite) write(`assets/logo/${name}-onwhite.png`, render(drawing, width, height, 4, 'white'))
}

// Dashed rear edges stop short of Scout. Glass uses longer edges that fade toward the center.
const master = source('masters/scout')
const [host, rear, frame, face] = layer(master).split(/(?=<path class="(?:rear|frame)"|<g id="scout")/)
if (!face || !rear.includes('class="rear"') || !frame.includes('class="frame"')) {
  throw new Error('Expected host, rear edges, frame and Scout in the master')
}
const symbolBox = master.match(/viewBox="([^"]+)"/)[1]
const lockupBox = '-47.301 -54 340.959 108'
const faceBox = '-23 -23 46 46'
const cyan = '#00B0F2'
const darkHost = '#host{fill:#88D7FF}.roof{fill-opacity:0.142}.west{fill-opacity:0.0945}.east{fill-opacity:0.034}'
const darkFrame = '.frame{stroke:#D1D1D1}'
const darkFace = `.left,.right,.top,.eyes{fill:${cyan}}.right{fill-opacity:0.19}.rim{stroke:${cyan}}`
const darkSymbol = darkHost + darkFrame + darkFace
const solid = face.replaceAll(/ fill-opacity="[^"]+"/g, '')
const tab = solid.replace('stroke-width="1.5"', 'stroke-width="1"')

function panels(drawing, left, right) {
  return drawing.replace(/(class="(left|right)"[^>]*fill=")[^"]+"/g, (_, prefix, side) =>
    prefix + (side === 'left' ? left : right) + '"')
}

const adaptive = css => `<style>@media (prefers-color-scheme: dark) {${css}}</style>`
const lightTab = panels(tab, '#BDE4F5', '#91D3EF')
const darkTabCss = `.left{fill:#083647}.right{fill:#083D50}.top,.eyes{fill:${cyan}}.rim{stroke:${cyan}}`
const darkTab = `<style>${darkTabCss}</style>` + lightTab
const favicon = svg(16, 16, faceBox, adaptive(darkTabCss) + lightTab)
const cli = adaptive(darkSymbol) + host + frame + face
write('src/cli/web/logo.svg', svg(32, 32, symbolBox, cli))

for (const mode of ['light', 'dark']) {
  const light = mode === 'light'
  const suffix = light ? '' : '-dark'
  const ink = light ? '#000000' : '#FFFFFF'
  function singleInk(kind, drawing, width, height) {
    const file = `boxlite-${kind}-${light ? 'black' : 'white'}.svg`
    write('assets/logo/one-ink/' + file, drawing)
    write('assets/logo/print/' + file, fixedStrokes(drawing, width, height))
  }
  const outline = (drawing) => panels(drawing, 'none', 'none').replaceAll(/#[0-9a-f]{6}/gi, ink)
  const style = light ? '' : `<style>${darkSymbol}</style>`
  const flat = style + host + frame + face
  const glass = style + layer(source('masters/glass-' + mode)) + frame + face
  const word = source('boxlite-word' + suffix)
  const horizontal = layer(word).replace(/transform="[^"]+"/, 'transform="translate(66.801 19.011) scale(0.052809)"')
  const stacked = layer(word).replace(/transform="[^"]+"/, 'transform="translate(-87.398 101.471) scale(0.040850)"')
  const symbol = svg(28, 28, symbolBox, flat)
  write(`apps/dashboard/src/assets/boxlite-icon-on-${mode}.svg`, symbol)
  write(`apps/dashboard/src/assets/boxlite-on-${mode}.svg`, svg(531, 201, '-64.4 -70.91 374.65881 141.82', flat + horizontal))
  kit('boxlite-symbol' + suffix, symbol, 48, 48)
  write(`assets/logo/boxlite-word${suffix}.png`, render(word, 600, 130.5, 4))
  singleInk('favicon', svg(16, 16, faceBox, outline(tab)), 16, 16)
  for (const [kind, width, height, box, text] of [
    ['icon', 84, 96, '-47.301 -54 94.603 108', ''],
    ['lockup', 304, 96, lockupBox, horizontal],
    ['lockup-stacked', 161, 144, '-88.988 -54 177.975 159.471', stacked],
  ]) {
    const layout = mark => svg(width, height, box, mark + text)
    if (text) kit('boxlite-flat-' + kind + suffix, layout(flat), width, height)
    kit('boxlite-' + kind + suffix, layout(glass), width, height, light && kind !== 'lockup-stacked')
    singleInk(kind, outline(layout(rear + frame + solid)), width, height)
  }
  const banner = svg(560, 142, '-136.92 -66 520.2 132', glass + horizontal)
  write(`assets/logo/sources/banner-${mode}.svg`, banner)
  write(`.github/assets/boxlite-banner-${mode}.png`, render(banner, 560, 142, 2))
  for (const [placement, prefix, width, height, mark] of light
    ? [['invitation', 'black', 103, 32, flat]]
    : [['account-link', 'link', 115, 36, flat], ['login', 'light', 304, 96, glass]]) {
    const lockup = svg(width, height, lockupBox, mark + horizontal)
    write(`assets/logo/sources/${placement}.svg`, lockup)
    const png = render(lockup, width, height, 2)
    const hash = createHash('sha256').update(png).digest('hex').slice(0, 8)
    write(`apps/dashboard/public/auth0/boxlite-${prefix}-${hash}.png`, png)
  }
}

// Leave a quarter of the face width on each side. Only the plugin needs rounded corners.
const tile = radius => svg(24, 24, '-34.5 -34.5 69 69',
  `<rect x="-34.5" y="-34.5" width="69" height="69" rx="${radius}" fill="#282B42"/>` + darkTab)
write('assets/logo/sources/tile.svg', tile(14.375))
write('apps/dashboard/public/apple-touch-icon.png', render(tile(0), 60, 60, 3))
write('plugins/boxlite/assets/boxlite-icon.png', render(tile(14.375), 32, 32, 16))

// Each ICO directory entry points to a complete PNG in the same buffer.
const sizes = [16, 32, 48]
const header = Buffer.alloc(6 + 16 * sizes.length)
header.writeUInt16LE(1, 2)
header.writeUInt16LE(sizes.length, 4)
let offset = header.length
const images = sizes.map((size, index) => {
  const png = render(svg(16, 16, faceBox, lightTab), size, size, 1)
  const entry = 6 + 16 * index
  header[entry] = size
  header[entry + 1] = size
  header.writeUInt16LE(1, entry + 4)
  header.writeUInt16LE(32, entry + 6)
  header.writeUInt32LE(png.length, entry + 8)
  header.writeUInt32LE(offset, entry + 12)
  offset += png.length
  return png
})
const ico = Buffer.concat([header, ...images])
write('assets/logo/boxlite-favicon.svg', favicon)
for (const [path, name] of [['apps/dashboard/public', 'icon.svg'], ['src/cli/web', 'favicon.svg']]) {
  write(path + '/favicon.ico', ico)
  write(path + '/' + name, favicon)
}
