// @vitest-environment jsdom
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { Logo, LogoText } from './Logo'

const dashboard = join(__dirname, '../..')
const repo = join(dashboard, '../..')
const artwork = import.meta.glob<string>('./boxlite-*.svg', { eager: true, import: 'default' })

function readSvg(file: string) {
  return new DOMParser().parseFromString(readFileSync(file, 'utf8'), 'image/svg+xml')
}

describe('BoxLite artwork', () => {
  it.each([
    ['symbol', <Logo />, 'boxlite-icon'],
    ['wordmark', <LogoText />, 'boxlite'],
  ] as const)('keeps the one-pixel frame and eyes on both themes of the %s', (_, element, prefix) => {
    const host = document.createElement('div')
    host.innerHTML = renderToStaticMarkup(element)
    const images = Array.from(host.querySelectorAll('img'), (image) => image.getAttribute('src'))
    const files = [`./${prefix}-black.svg`, `./${prefix}-light.svg`]
    expect(images).toEqual(files.map((file) => artwork[file]))
    for (const file of files) {
      const svg = readSvg(join(__dirname, file))
      const frame = svg.querySelector('[stroke][stroke-width="1"]')
      expect(frame?.getAttribute('vector-effect')).toBe('non-scaling-stroke')
      expect(svg.querySelectorAll('#scout-eyes rect')).toHaveLength(2)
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
