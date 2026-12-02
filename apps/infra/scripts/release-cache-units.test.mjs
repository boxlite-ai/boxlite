// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI
import assert from 'node:assert/strict'
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import test from 'node:test'
import { load } from 'js-yaml'
import { buildKey, planBuilds } from './release-build-plan.mjs'
import { saveFiles } from '../../../.github/actions/release-build-cache/files.mjs'

const root = new URL('../../../', import.meta.url)
const actionDir = fileURLToPath(new URL('.github/actions/release-build-cache/', root))
const action = load(readFileSync(join(actionDir, 'action.yml'), 'utf8'))
const workflow = load(readFileSync(new URL('.github/workflows/build-wheels.yml', root), 'utf8'))
const platforms = JSON.parse(readFileSync(new URL('.github/ci-config.json', root))).platforms
const scope = buildKey('v0.16.1', 'a'.repeat(40), 10)

async function runScript(id, env) {
  const script = action.runs.steps.find(step => step.id === id).with.script
  const outputs = {}
  const execute = new Function('core', 'process', 'require', 'return (async () => {' + script + '})()')
  await execute({ setOutput: (name, value) => { outputs[name] = value } }, { env }, createRequire(import.meta.url))
  return outputs
}

test('wheel cache receipts survive save, retry planning and verified restore for every platform and literal label', async t => {
  const steps = workflow.jobs.build_wheels.steps
  const unitFor = (id, platform) => steps.find(step => step.id === id).with.unit
    .replace(/\$\{\{ matrix\.(\w+) \}\}/g, (_, field) => platform[field])
  const units = platforms.map(platform => {
    assert.equal(unitFor('cache', platform), unitFor('saved', platform))
    return unitFor('saved', platform)
  })
  assert.equal(new Set(units).size, platforms.length)
  for (const unit of new Set(['wheels-ubuntu-24.04-arm', ...units, 'wheels-平台 +_[]?,(v2)'])) {
    const dir = mkdtempSync(join(tmpdir(), 'wheel-cache-'))
    t.after(() => rmSync(dir, { recursive: true, force: true }))
    const output = join(dir, 'wheelhouse')
    mkdirSync(output)
    writeFileSync(join(output, 'boxlite.whl'), unit)
    writeFileSync(join(output, 'producer.json'), '{}')
    const env = { ACTION_DIR: actionDir, GITHUB_WORKSPACE: dir, UNIT: unit, PREFIX: scope, CHECK_ID: '123', GITHUB_RUN_ATTEMPT: '1', MANIFEST: '' }
    const saved = await runScript('pack', env)
    const job = { name: 'Build wheels', run_attempt: 1, check_run_url: 'checks/123', conclusion: 'success',
      steps: [{ name: 'Build cache receipt ' + saved.record, conclusion: 'success' }] }
    const source = planBuilds({ key: scope, attempt: 2, jobs: [job] }).sources[unit]
    assert.match(saved.key, /^release-output-v2-[a-f0-9]{64}$/)
    assert.equal(source.key, saved.key)
    rmSync(output, { recursive: true })
    const restored = await runScript('verify', { ...env, RECEIPT: source.receipt })
    assert.equal(restored.hit, true)
    assert.equal(readFileSync(join(output, 'boxlite.whl'), 'utf8'), unit)
  }
})

test('cache inventory matches target punctuation literally and rejects path components', async t => {
  const dir = mkdtempSync(join(tmpdir(), 'release-cache-path-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  writeFileSync(join(dir, 'producer.json'), '{}')
  const target = 'linux.[ab]+_x64'
  const name = 'boxlite-c-v1-' + target + '.tar.gz'
  writeFileSync(join(dir, name), 'literal')
  writeFileSync(join(dir, 'boxlite-c-v1-linux.a+_x64.tar.gz'), 'other target')
  await saveFiles({ root: dir, unit: 'c-' + target })
  const { files } = JSON.parse(readFileSync(join(dir, '.release-build-cache/receipt.json')))
  assert.deepEqual(Object.keys(files).sort(), [name, 'producer.json'])
  for (const suffix of ['', '.', '..', 'x/y', 'x\\y', 'x\ny']) {
    await assert.rejects(saveFiles({ root: dir, unit: 'wheels-' + suffix }), /cache unit/i)
  }
})
