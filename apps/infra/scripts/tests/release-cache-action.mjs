// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { fileURLToPath } from 'node:url'
import { load } from 'js-yaml'

const actionURL = new URL('../../../../.github/actions/release-build-cache/', import.meta.url)
const action = load(readFileSync(new URL('action.yml', actionURL), 'utf8'))
export async function runScript(id, env) {
  const script = action.runs.steps.find(step => step.id === id).with.script
  const outputs = {}
  const execute = new Function('core', 'process', 'require', 'return (async () => {' + script + '})()')
  await execute({ setOutput: (name, value) => { outputs[name] = value } }, { env }, createRequire(import.meta.url))
  return outputs
}

export async function recordBuild(root, unit, attempt, key, dependency = '', manifest = '') {
  const check = String(100 + attempt)
  const saved = await runScript('pack', { ACTION_DIR: fileURLToPath(actionURL), GITHUB_WORKSPACE: root, UNIT: unit,
    PLAN: JSON.stringify({ key }), CHECK_ID: check, GITHUB_RUN_ATTEMPT: String(attempt), DEPENDENCY: dependency, MANIFEST: manifest })
  return { name: unit, conclusion: 'success', run_attempt: attempt, check_run_url: 'checks/' + check,
    steps: [{ name: 'Build cache receipt ' + saved.record, conclusion: 'success' }] }
}
