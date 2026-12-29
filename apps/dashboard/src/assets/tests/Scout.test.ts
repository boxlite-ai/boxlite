// @vitest-environment jsdom
import { readdirSync, readFileSync } from 'node:fs'
import { basename, join } from 'node:path'
import { describe, expect, it } from 'vitest'

const repo = join(__dirname, '../../../../..')
const kit = 'assets/logo'
const dashboard = 'apps/dashboard/src/assets'

function list(directory: string, pattern: RegExp) {
  return readdirSync(join(repo, directory))
    .filter((file) => pattern.test(file))
    .map((file) => join(directory, file))
}

function read(file: string) {
  return new DOMParser().parseFromString(readFileSync(join(repo, file), 'utf8'), 'image/svg+xml')
}

function eyes(svg: Document) {
  return Array.from(svg.querySelectorAll('g rect'), (eye) =>
    ['x', 'y', 'width', 'height', 'rx'].map((key) => eye.getAttribute(key)),
  )
}

describe('BoxLite artwork across placements', () => {
  const symbol = read(join(kit, 'boxlite-symbol.svg'))
  const outline = symbol.querySelector('path[stroke-width="1.5"]')?.getAttribute('d')
  const files = [
    join(kit, 'masters/scout.svg'),
    ...list(kit, /^boxlite-(?!word).*\.svg$/),
    ...list(join(kit, 'sources'), /\.svg$/),
    ...list(join(kit, 'one-ink'), /\.svg$/),
    ...list(dashboard, /^boxlite-(?!word-).*\.svg$/),
    'src/cli/web/logo.svg',
    'src/cli/web/favicon.svg',
    'apps/dashboard/public/icon.svg',
  ]

  it.each(files)('preserves Scout’s eyes and joined outline in %s', (file) => {
    const svg = read(file)
    expect(eyes(svg)).toEqual(eyes(symbol))
    expect(Array.from(svg.querySelectorAll('path[stroke]'), (path) => path.getAttribute('d'))).toContain(outline)
    const frame = svg.querySelector('path.frame')
    if (file.includes('favicon') || file.endsWith('/icon.svg') || file.endsWith('/tile.svg')) {
      expect(frame).toBeNull()
    } else {
      expect(frame?.getAttribute('stroke-width')).toBe('1')
      expect(frame?.getAttribute('vector-effect')).toBe('non-scaling-stroke')
    }
  })

  it.each(['black', 'white'])('dashes only the three rear edges in framed %s artwork', (ink) => {
    const color = ink === 'black' ? '#000000' : '#FFFFFF'
    const print = (kind: string) => read(join(kit, 'one-ink', `boxlite-${kind}-${ink}.svg`))
    expect(print('favicon').querySelectorAll('path[stroke]')).toHaveLength(1)
    expect(print('favicon').querySelector('[stroke-dasharray]')).toBeNull()
    const edges = read(join(kit, 'masters/scout.svg')).querySelector('path.rear')?.getAttribute('d')
    for (const kind of ['icon', 'lockup', 'lockup-stacked']) {
      const svg = print(kind)
      const rear = svg.querySelector('path.rear')
      expect(rear, `missing rear edges in ${kind}`).not.toBeNull()
      expect(rear?.getAttribute('stroke-dasharray')).toBe('4 2')
      expect(rear?.getAttribute('stroke-dashoffset')).toBe('2.75')
      expect(svg.querySelectorAll('[stroke-dasharray]')).toHaveLength(1)
      expect(rear?.getAttribute('d')).toBe(edges)
      expect(edges?.match(/M/g)).toHaveLength(3)
      expect(rear?.getAttribute('stroke')).toBe(color)
      expect(rear?.getAttribute('vector-effect')).toBe('non-scaling-stroke')
      expect(Number(rear?.getAttribute('stroke-width'))).toBeGreaterThan(0)
      expect(Number(rear?.getAttribute('stroke-width'))).toBeLessThan(1)
      expect(svg.documentElement.outerHTML).not.toMatch(/opacity|gradient|url\(/i)
    }
  })

  const references = list(join(kit, 'one-ink'), /\.svg$/)
  const printFile = (file: string) => join(kit, 'print', basename(file, '.svg') + '-print.svg')

  it('gives each print copy a distinct filename', () => {
    expect(list(join(kit, 'print'), /\.svg$/).sort()).toEqual(references.map(printFile).sort())
  })

  it.each(references)('preserves the artwork and printed stroke lengths of %s', (file) => {
    const screen = read(file)
    const print = read(printFile(file)).documentElement
    for (const name of ['width', 'height', 'viewBox']) {
      expect(print.getAttribute(name)).toBe(screen.documentElement.getAttribute(name))
    }
    const [, , width, height] = print.getAttribute('viewBox')?.split(' ').map(Number) ?? []
    const scale = Math.min(Number(print.getAttribute('width')) / width, Number(print.getAttribute('height')) / height)
    expect(print.querySelector('[vector-effect]')).toBeNull()
    const strokes = print.querySelectorAll('path[stroke]')
    const originals = screen.querySelectorAll('path[stroke]')
    expect(strokes).toHaveLength(originals.length)
    strokes.forEach((path, index) => {
      const original = originals[index]
      original.removeAttribute('vector-effect')
      for (const name of ['stroke-width', 'stroke-dasharray', 'stroke-dashoffset']) {
        const expected = original.getAttribute(name)?.split(' ').map(Number) ?? []
        const lengths = path.getAttribute(name)?.split(' ').map(Number) ?? []
        expect(lengths).toHaveLength(expected.length)
        lengths.forEach((value, i) => expect(value * scale, name).toBeCloseTo(expected[i], 5))
        path.removeAttribute(name)
        original.removeAttribute(name)
      }
    })
    expect(print.outerHTML).toBe(screen.documentElement.outerHTML)
  })

  it.each(['', '-dark'])('includes both flat lockups in the kit for theme "%s"', (suffix) => {
    for (const arrangement of ['', '-stacked']) {
      const svg = read(join(kit, `boxlite-flat-lockup${arrangement}${suffix}.svg`))
      expect(svg.querySelector('linearGradient, radialGradient')).toBeNull()
      expect(svg.querySelector('path[transform]')?.getAttribute('d')).toBe(
        read(join(kit, `boxlite-word${suffix}.svg`))
          .querySelector('path')
          ?.getAttribute('d'),
      )
    }
  })

  it('packs three transparent PNG sizes into the fallback', () => {
    const ico = readFileSync(join(repo, 'apps/dashboard/public/favicon.ico'))
    expect(ico.readUInt16LE(4)).toBe(3)
    for (const [index, size] of [16, 32, 48].entries()) {
      const entry = 6 + 16 * index
      expect([ico[entry], ico[entry + 1]]).toEqual([size, size])
      const start = ico.readUInt32LE(entry + 12)
      const png = ico.subarray(start, start + ico.readUInt32LE(entry + 8))
      expect(png.subarray(1, 4).toString()).toBe('PNG')
      expect([png.readUInt32BE(16), png.readUInt32BE(20), png[25]]).toEqual([size, size, 6])
      expect(png.subarray(-8, -4).toString()).toBe('IEND')
    }
  })
})
