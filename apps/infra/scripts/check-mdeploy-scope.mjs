// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

// Exercise the selected CLI's parser and scope checks without logging in or creating a cloud target.
if (process.env.COMPONENTS === 'api') {
  const { installedRunnerSelector } = await import(pathToFileURL(resolve('mdeploy/src/components.ts')).href)
  if (typeof installedRunnerSelector !== 'function')
    throw new Error('Candidate mdeploy cannot read the installed Runner for API-only deployment; use --components api+runner')
}
const { run } = await import(pathToFileURL(resolve('mdeploy/src/run.ts')).href)
const scopeAccepted = Symbol('scope accepted')
try {
  await run({
    argv: process.argv.slice(2),
    checkLogin: async () => 0,
    targetWith: () => { throw scopeAccepted },
  })
  throw new Error('Candidate mdeploy returned before validating the requested component scope')
} catch (error) {
  if (error !== scopeAccepted) throw error
}
