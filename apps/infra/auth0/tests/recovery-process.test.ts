// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import test from 'node:test'
import { pageTemplate } from '../page-template.js'
import { FileBrandingSource, type JsonObject } from '../universal-login.js'

test('a new CLI process restores only the interrupted attempt, including its unacknowledged write', async (t) => {
  const root = mkdtempSync(join(tmpdir(), 'auth0-recovery-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  const file = join(root, 'tenant.json')
  const output = join(root, 'output')
  const summary = join(root, 'summary')
  const { theme, prompts } = await new FileBrandingSource().load('prod')
  const themePath = '/api/v2/branding/themes/default'
  const login = '/api/v2/prompts/login-id/custom-text/en'
  const signup = '/api/v2/prompts/signup-id/custom-text/en'
  const resources: Record<string, JsonObject> = {
    [themePath]: { ...theme, themeId: 'thm_1', widget: { ...(theme.widget as JsonObject), logo_height: 53 } },
    '/api/v2/forms/verify': { id: 'verify', name: 'BoxLite email verification', style: { css: '' } },
    '/api/v2/forms/link': { id: 'link', name: 'BoxLite account link', style: { css: '' } },
    '/api/v2/branding/templates/universal-login': { body: pageTemplate(theme) },
  }
  for (const { prompt, language, text } of prompts)
    resources[`/api/v2/prompts/${prompt}/custom-text/${language}`] = text
  const desiredSignup = resources[signup]
  resources[login] = {}
  resources[signup] = {}
  const tenant = (): { resources: typeof resources; writes: string[] } => JSON.parse(readFileSync(file, 'utf8'))
  const initial = { resources, writes: [] }
  writeFileSync(file, JSON.stringify(initial))

  const run = (mode: '--preview' | '--apply' | '--restore', overrides: NodeJS.ProcessEnv = {}) => {
    const args = [
      '--conditions=development',
      '--import',
      'tsx',
      '--import',
      './tests/recovery-process.mjs',
      'sync-branding.ts',
      mode,
    ]
    const result = spawnSync(process.execPath, args, {
      cwd: dirname(import.meta.dirname),
      encoding: 'utf8',
      timeout: 15_000,
      env: {
        NODE_V8_COVERAGE: process.env.NODE_V8_COVERAGE,
        STAGE: 'prod',
        RUNNER_TEMP: root,
        GITHUB_OUTPUT: output,
        GITHUB_STEP_SUMMARY: summary,
        GITHUB_RUN_ID: '32',
        GITHUB_RUN_ATTEMPT: '1',
        GITHUB_REF: 'refs/heads/main',
        GITHUB_SHA: 'a'.repeat(40),
        VERIFIED_DEV_SHA: 'a'.repeat(40),
        AUTH0_BRANDING_CLIENT_ID: 'fixture',
        AUTH0_BRANDING_CLIENT_SECRET: 'example-only',
        AUTH0_LINK_FORM_ID: 'link',
        AUTH0_VERIFICATION_FORM_ID: 'verify',
        ...overrides,
      },
    })
    assert.ifError(result.error)
    if (mode === '--apply') assert.equal(result.signal, 'SIGKILL', result.stderr)
    else assert.equal(result.status, 0, result.stderr)
  }
  run('--preview')
  assert.deepEqual(tenant(), initial)
  const plan = /^changed=true\ndigest=([a-f0-9]{64})\n$/.exec(readFileSync(output, 'utf8'))
  assert.ok(plan)
  run('--apply', { AUTH0_PLAN_DIGEST: plan[1] })
  const interrupted = tenant()
  assert.deepEqual(interrupted.writes, [
    '/api/v2/branding/themes/thm_1',
    '/api/v2/forms/verify',
    '/api/v2/forms/link',
    login,
  ])
  assert.notDeepEqual(interrupted.resources[login], {})

  // An operator independently applied the planned signup text after termination.
  interrupted.resources[signup] = desiredSignup
  writeFileSync(file, JSON.stringify(interrupted))
  writeFileSync(output, '')
  writeFileSync(summary, '')
  run('--preview')
  assert.match(readFileSync(output, 'utf8'), /^changed=false\n/)
  assert.match(readFileSync(summary, 'utf8'), /No updates needed/)
  assert.deepEqual(tenant(), interrupted)

  run('--restore', { GITHUB_RUN_ATTEMPT: '2' })
  assert.deepEqual(tenant(), interrupted)
  run('--restore')
  const restored = tenant()
  assert.deepEqual(restored.resources, { ...resources, [signup]: desiredSignup })
  assert.deepEqual(restored.writes, [...interrupted.writes, ...interrupted.writes.slice().reverse()])
  run('--restore')
  assert.deepEqual(tenant(), restored)
})
