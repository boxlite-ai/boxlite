// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 BoxLite AI

import { createHash } from 'node:crypto'
import { readdirSync, readFileSync } from 'node:fs'
import { join, resolve } from 'node:path'

// These test inputs live outside the apps/ workspace that Nx watches.
const repo = resolve(import.meta.dirname, '../../..')
const kit = readdirSync(join(repo, 'assets/logo'), { recursive: true })
  .filter((file) => /\.(svg|png|mjs)$/.test(file))
  .map((file) => `assets/logo/${file}`)
const cli = readdirSync(join(repo, 'src/cli/web'))
  .filter((file) => ['logo.svg', 'favicon.svg', 'favicon.ico'].includes(file))
  .map((file) => `src/cli/web/${file}`)

const hash = createHash('sha256')
for (const file of [...kit, ...cli].sort()) {
  const digest = createHash('sha256')
    .update(readFileSync(join(repo, file)))
    .digest()
  hash.update(file).update('\0').update(digest)
}
console.log(hash.digest('hex'))
