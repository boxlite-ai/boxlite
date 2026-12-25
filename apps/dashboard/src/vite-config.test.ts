/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import path from 'node:path'
import { preprocessCSS, resolveConfig } from 'vite'
import { afterEach, expect, it, vi } from 'vitest'
import consoleConfig from '../vite.config.mts'

const configFile = path.resolve(__dirname, '../vite.config.mts')

afterEach(() => vi.unstubAllEnvs())

it('leaves stylesheets untouched by PostCSS in unit tests', async () => {
  // Autoprefixer rewrites this property whenever the Console's PostCSS config is loaded.
  const css = '.probe {\n  user-select: none;\n}\n'
  const config = await resolveConfig({ configFile }, 'serve', 'test')

  expect((await preprocessCSS(css, path.resolve(__dirname, 'probe.css'), config)).code).toBe(css)
})

it('keeps the PostCSS config for builds', () => {
  vi.stubEnv('VITEST', undefined)

  expect(consoleConfig({ command: 'build', mode: 'production' })).not.toHaveProperty('css.postcss')
})
