// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { dirname, isAbsolute, join } from 'node:path'

export interface BrandingArchive {
  create(key: string, data: string): Promise<void>
  read(key: string): string | undefined
}

// Keep tenant data out of public Actions artifacts. The cleanup step runs on this same runner.
export function openArchive(root = process.env.RUNNER_TEMP): BrandingArchive {
  if (!root || !isAbsolute(root)) throw new Error('Missing private runner directory')
  const file = (key: string) => {
    if (!/^auth0-branding\/(dev|prod)\/[1-9]\d*-[1-9]\d*\/(before|verified|restored|attempt-\d+)\.json$/.test(key))
      throw new Error('Invalid recovery key')
    return join(root, key)
  }
  return {
    async create(key, data) {
      const path = file(key)
      mkdirSync(dirname(path), { recursive: true, mode: 0o700 })
      writeFileSync(path, data, { mode: 0o600, flag: 'wx', flush: true })
    },
    read(key) {
      const path = file(key)
      return existsSync(path) ? readFileSync(path, 'utf8') : undefined
    },
  }
}
