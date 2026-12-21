// @vitest-environment jsdom
import { readFileSync } from 'node:fs'
import { basename, join } from 'node:path'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { Logo, LogoText } from './Logo'

function artwork(src: string) {
  const inline = 'data:image/svg+xml,'
  if (src.startsWith(inline)) return decodeURIComponent(src.slice(inline.length))
  const asset = basename(new URL(src).pathname)
  expect(asset).toMatch(/\.svg$/)
  return readFileSync(join(__dirname, asset), 'utf8')
}

describe('BoxLite artwork', () => {
  it.each([
    ['symbol', <Logo />],
    ['wordmark', <LogoText />],
  ] as const)('keeps a one-pixel frame on both themes of the %s', (_, element) => {
    const host = document.createElement('div')
    host.innerHTML = renderToStaticMarkup(element)
    const images = host.querySelectorAll('img')
    expect(images).toHaveLength(2)
    for (const image of images) {
      const svg = new DOMParser().parseFromString(artwork(image.src), 'image/svg+xml')
      const frame = svg.querySelector('[stroke][stroke-width="1"]')
      expect(frame?.getAttribute('vector-effect')).toBe('non-scaling-stroke')
    }
  })

  it('offers the theme-aware tab icon without a competing fixed-color icon', () => {
    const root = join(__dirname, '../..')
    const html = new DOMParser().parseFromString(readFileSync(join(root, 'index.html'), 'utf8'), 'text/html')
    const icons = Array.from(html.querySelectorAll('link[rel~="icon"]'), (link) => link.getAttribute('href'))
    expect(icons).toEqual(['/icon.svg'])
    expect(readFileSync(join(root, 'public/icon.svg'), 'utf8')).toMatch(/prefers-color-scheme:\s*dark/)
  })
})
