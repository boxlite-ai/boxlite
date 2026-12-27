// @vitest-environment jsdom
import { readdirSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { ConsoleBrand, Logo, LogoText } from './Logo'
import { TemplateIcon } from '@/components/first-run/TemplateIcon'

const dashboard = join(__dirname, '../..')
const repo = join(dashboard, '../..')
const kit = join(repo, 'assets/logo')
const artwork = import.meta.glob<string>('./boxlite-*.svg', { eager: true, import: 'default' })

function readSvg(file: string) {
  return new DOMParser().parseFromString(readFileSync(file, 'utf8'), 'image/svg+xml')
}

describe('BoxLite artwork', () => {
  it('uses the official wordmark in the Console header in both themes', () => {
    const html = renderToStaticMarkup(<ConsoleBrand />)
    const header = new DOMParser().parseFromString(html, 'text/html')
    const names = header.querySelectorAll('img[alt="BoxLite"]')
    expect(names).toHaveLength(2)
    expect(header.body.textContent).toBe('')
    for (const [index, mode] of ['light', 'dark'].entries()) {
      const file = `./boxlite-word-on-${mode}.svg`
      expect(names[index].getAttribute('src')).toBe(artwork[file])
      const original = mode === 'light' ? 'boxlite-word.svg' : 'boxlite-word-dark.svg'
      expect(readFileSync(join(__dirname, file), 'utf8')).toBe(readFileSync(join(kit, original), 'utf8'))
    }
  })

  it('keeps both eyes at least 1.5 px wide on a 24 px symbol canvas', () => {
    const icons = Object.keys(artwork).filter((path) => path.includes('boxlite-icon-'))
    expect(icons).toHaveLength(2)
    for (const file of icons) {
      const svg = readSvg(join(__dirname, file))
      const height = Number(svg.documentElement.getAttribute('viewBox')?.split(' ')[3])
      const eyes = svg.querySelectorAll('#scout-eyes rect')
      expect(eyes).toHaveLength(2)
      for (const eye of eyes) expect((Number(eye.getAttribute('width')) * 24) / height).toBeGreaterThanOrEqual(1.5)
    }
  })

  it('ships each flat kit symbol in the dashboard', () => {
    for (const [mode, suffix] of [
      ['light', ''],
      ['dark', '-dark'],
    ]) {
      const symbol = readFileSync(join(kit, `boxlite-symbol${suffix}.svg`), 'utf8')
      expect(symbol).not.toMatch(/gradient/i)
      expect(readFileSync(join(__dirname, `boxlite-icon-on-${mode}.svg`), 'utf8')).toBe(symbol)
    }
  })

  it('exports the display PNGs at four times their layout sizes', () => {
    for (const [name, width, height] of [
      ['icon', 84, 96],
      ['lockup', 304, 96],
      ['lockup-stacked', 161, 144],
      ['flat-lockup', 304, 96],
      ['flat-lockup-stacked', 161, 144],
      ['symbol', 48, 48],
    ] as const) {
      for (const theme of ['', '-dark']) {
        const png = readFileSync(join(kit, `boxlite-${name}${theme}.png`))
        expect([png.readUInt32BE(16), png.readUInt32BE(20)]).toEqual([width * 4, height * 4])
      }
    }
  })

  it('keeps every single-ink screen reference in a fixed ink', () => {
    const directory = join(kit, 'one-ink')
    const files = readdirSync(directory).filter((file) => file.endsWith('.svg'))
    for (const file of files) {
      const source = readFileSync(join(directory, file), 'utf8')
      expect(source).not.toContain('@media')
      expect(new Set(source.match(/#[0-9a-f]{6}/gi))).toEqual(
        new Set([file.endsWith('-white.svg') ? '#FFFFFF' : '#000000']),
      )
    }
    expect(files).toContain('boxlite-favicon-black.svg')
    expect(files).toContain('boxlite-favicon-white.svg')
  })

  it.each([
    ['symbol', <Logo />, 'boxlite-icon'],
    ['wordmark', <LogoText />, 'boxlite'],
  ] as const)('keeps the one-pixel frame and eyes on both themes of the %s', (_, element, prefix) => {
    const host = document.createElement('div')
    host.innerHTML = renderToStaticMarkup(element)
    const images = Array.from(host.querySelectorAll('img'), (image) => image.getAttribute('src'))
    const files = [`./${prefix}-on-light.svg`, `./${prefix}-on-dark.svg`]
    expect(images).toEqual(files.map((file) => artwork[file]))
    for (const file of files) {
      const svg = readSvg(join(__dirname, file))
      const frame = svg.querySelector('[stroke][stroke-width="1"]')
      expect(frame?.getAttribute('vector-effect')).toBe('non-scaling-stroke')
      expect(svg.querySelectorAll('#scout-eyes rect')).toHaveLength(2)
    }
  })

  it('uses decorative Scout symbols for both themes of the computer-use template', () => {
    const html = renderToStaticMarkup(<TemplateIcon id="computer-use" />)
    const images = new DOMParser().parseFromString(html, 'text/html').querySelectorAll('img')
    expect(Array.from(images, (img) => img.getAttribute('src'))).toEqual([
      artwork['./boxlite-icon-on-light.svg'],
      artwork['./boxlite-icon-on-dark.svg'],
    ])
    for (const image of images) {
      expect(image.getAttribute('alt')).toBe('')
      expect(image.getAttribute('aria-hidden')).toBe('true')
    }
  })

  it('declares a 32 px ICO fallback before the adaptive favicon', () => {
    const html = new DOMParser().parseFromString(readFileSync(join(dashboard, 'index.html'), 'utf8'), 'text/html')
    const icons = Array.from(html.querySelectorAll('link[rel~="icon"]'), (link) => [
      link.getAttribute('href'),
      link.getAttribute('sizes'),
      link.getAttribute('type'),
    ])
    expect(icons).toEqual([
      ['/favicon.ico', '32x32', null],
      ['/icon.svg', null, 'image/svg+xml'],
    ])
  })

  it('ships the same ICO fallback in the CLI and dashboard', () => {
    const cli = join(repo, 'src/cli/web/favicon.ico')
    expect(readFileSync(cli)).toEqual(readFileSync(join(dashboard, 'public/favicon.ico')))
  })

  it('keeps tab colors independent of the background in every copy', () => {
    const master = join(repo, 'assets/logo/boxlite-favicon.svg')
    const source = readFileSync(master, 'utf8')
    for (const file of [join(dashboard, 'public/icon.svg'), join(repo, 'src/cli/web/favicon.svg')]) {
      expect(readFileSync(file, 'utf8')).toBe(source)
    }
    expect(source).toMatch(/prefers-color-scheme:\s*dark/)
    expect(source).not.toContain('fill-opacity')
    expect(readSvg(master).querySelectorAll('.eyes rect')).toHaveLength(2)
  })
})
