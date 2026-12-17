// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { existsSync } from 'node:fs'
import { resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

// Exercise the selected CLI's parser and scope checks without logging in or creating a cloud target.
const component = process.env.COMPONENTS
const componentsPath = resolve('mdeploy/src/components.ts')
const supported = existsSync(componentsPath) ? await import(pathToFileURL(componentsPath).href) : {}
if (component === 'api' && typeof supported.installedRunnerSelector !== 'function')
  throw new Error('Candidate mdeploy cannot preserve the installed Runner; select a supported infrastructure revision')
if ((component === 'runner' || component === 'api+runner') && typeof supported.verifyRunnerPolicyRevisions !== 'function')
  throw new Error('Candidate mdeploy cannot safely publish Runner startup metadata; select a supported infrastructure revision')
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
