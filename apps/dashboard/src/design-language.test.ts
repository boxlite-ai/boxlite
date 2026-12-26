/*
 * Modified by BoxLite AI, 2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { readdirSync, readFileSync, statSync } from 'node:fs'
import { join, relative } from 'node:path'
import { describe, expect, it } from 'vitest'

// Lower each ceiling as shared type, radius and elevation roles replace one-off values.
const SRC = join(__dirname)

const RULES = [
  {
    // The stat tile uses a display numeral.
    name: 'arbitrary font sizes (use text-label/meta/body/em/section/page)',
    pattern: /\btext-\[\d+(?:\.\d+)?px\]/g,
    ceiling: 1,
  },
  {
    // Tailwind's stock sizes are a second spelling of the same drift: `text-sm` is 14px,
    // which is not a step of the scale, and the arbitrary-size rule above cannot see it.
    name: 'stock Tailwind font sizes (use text-label/meta/body/em/section/page)',
    pattern: /(?<![\w-])text-(?:xs|sm|base|lg|xl|2xl|3xl|4xl)(?![\w-])/g,
    ceiling: 0,
  },
  {
    name: 'lowercase units after a value (write vCPU and GiB)',
    pattern: /\} (?:vcpu|gib)\b/g,
    ceiling: 0,
  },
  {
    name: 'stock corner sizes (use rounded-inset, rounded-control or rounded-surface)',
    pattern: /\brounded-(?:sm|md|lg|xl|2xl|3xl)\b/g,
    ceiling: 56,
  },
  {
    name: 'arbitrary corner sizes (use a shared radius)',
    pattern: /\brounded-(?:[trbl]{1,2}-)?\[(?!inherit\])/g,
    ceiling: 7,
  },
  {
    name: 'resting shadows (shadow is for floating overlays only)',
    pattern: /(?<![-\w])shadow(?:-(?:xs|sm|md|lg|xl|card))?(?=[\s'"`])/g,
    ceiling: 14,
  },
] as const

function sourceFiles(dir: string): string[] {
  return readdirSync(dir).flatMap((name) => {
    const full = join(dir, name)
    if (statSync(full).isDirectory()) return name === 'mocks' ? [] : sourceFiles(full)
    if (!/\.tsx?$/.test(name) || /\.(test|stories)\.tsx?$/.test(name)) return []
    return [full]
  })
}

describe('design language', () => {
  const files = sourceFiles(SRC)

  for (const rule of RULES) {
    it(`does not grow: ${rule.name}`, () => {
      const hits: string[] = []
      for (const file of files) {
        const text = readFileSync(file, 'utf8')
        const n = (text.match(rule.pattern) ?? []).length
        if (n > 0) hits.push(`${relative(SRC, file)} ×${n}`)
      }
      const total = hits.reduce((sum, h) => sum + Number(h.split('×')[1]), 0)
      expect(
        total,
        `${total} uses (ceiling ${rule.ceiling}). Worst offenders:\n${hits
          .sort((a, b) => Number(b.split('×')[1]) - Number(a.split('×')[1]))
          .slice(0, 8)
          .join('\n')}`,
      ).toBeLessThanOrEqual(rule.ceiling)
    })
  }
})
