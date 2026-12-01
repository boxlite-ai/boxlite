// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { load } from 'js-yaml'
import { buildKey, planBuilds } from './release-build-plan.mjs'

const workflows = new URL('../../../.github/workflows/', import.meta.url)
const workflow = name => load(readFileSync(new URL(name + '.yml', workflows), 'utf8'))
const { platforms } = JSON.parse(readFileSync(new URL('../ci-config.json', workflows)))
const linux = platforms.find(platform => platform.os === 'ubuntu-latest')
const sha = '1'.repeat(40)
const native = 'a'.repeat(64)
const manifest = 'b'.repeat(64)

function fixture() {
  const state = { key: buildKey('v1.2.3', sha), attempt: 2, platforms, images: ['api'], artifacts: [], jobs: [],
    registryDigest: () => 'sha256:' + manifest }
  function record(workflowName, jobId, title, artifacts, metadata = {}) {
    const job = workflow(workflowName).jobs[jobId]
    const check = 500 + state.jobs.length
    const name = job.steps.find(step => step.name?.startsWith('Record verifi') || step.name?.startsWith('Record the published')).with.name
    const context = { 'github.run_attempt': 1, 'job.check_run_id': check, ...metadata }
    for (const [step, artifactName] of Object.entries(artifacts)) {
      const id = state.artifacts.length + 100
      const hash = id.toString(16).padStart(64, '0')
      state.artifacts.push({ id, name: artifactName, digest: 'sha256:' + hash, expired: false })
      context['steps.' + step + '.outputs.artifact-id'] = id
      context['steps.' + step + '.outputs.artifact-digest'] = hash
    }
    const rendered = name.replace(/\$\{\{ (.*?) \}\}/g, (_, expression) => {
      if (expression.endsWith(').key')) return state.key
      assert.ok(Object.hasOwn(context, expression), expression)
      return context[expression]
    })
    state.artifacts.push({ id: 100 + state.artifacts.length, name: rendered, expired: false })
    state.jobs.push({ name: title, run_attempt: 1, check_run_url: 'https://api.github.com/repos/boxlite-ai/boxlite/check-runs/' + check, conclusion: 'success' })
  }
  record('build-runtime', 'build', 'runtime x64', { runtime: 'runtime-linux-x64-gnu', cli: 'cli-linux-x64-gnu' })
  record('build-node', 'build', 'node x64', { native: 'artifacts-linux-x64-gnu', packages: 'npm-linux-x64-gnu' })
  record('build-wheels', 'build_wheels', 'wheels x64', { wheels: 'wheels-ubuntu-latest' })
  record('build-c', 'build', 'c x64', { archive: 'c-sdk-linux-x64-gnu' }, { 'steps.origin.outputs.native': native })
  record('build-runner-binary', 'build', 'runner', { archive: 'runner-linux-amd64' }, { 'steps.origin.outputs.native': native })
  record('mbuild-release', 'publish', 'publish api', { pins: 'ghcr-api' }, { 'steps.built.outputs.manifest': manifest })
  record('mbuild-release', 'publish-runner', 'publish runner', { pins: 'ghcr-runner' }, {
    'steps.built.outputs.manifest': manifest, 'steps.source.outputs.id': state.artifacts.find(a => a.name === 'runner-linux-amd64').id,
  })
  return state
}

test('whole-run retries reuse only successful, immutable outputs for the same tag and SHA', () => {
  const state = fixture()
  const plan = planBuilds(state)
  for (const component of ['runtime','node','c','wheels']) assert.deepEqual(plan[component], platforms.filter(p => p !== linux))
  assert.equal(plan.reuseRunner, true)
  assert.deepEqual(plan.images, ['api','runner'])
  for (const key of [buildKey('v1.2.4', sha), buildKey('v1.2.3', '2'.repeat(40))]) {
    const miss = planBuilds({ ...state, key })
    assert.deepEqual(miss.runtime, platforms)
    assert.deepEqual(miss.images, [])
    assert.equal(miss.reuseRunner, false)
  }
  state.artifacts.find(a => a.name === 'cli-linux-x64-gnu').id++
  state.artifacts.find(a => a.name === 'artifacts-linux-x64-gnu').digest = 'sha256:' + native
  state.artifacts.find(a => a.name === 'wheels-ubuntu-latest').expired = true
  state.jobs.find(j => j.name === 'c x64').conclusion = 'failure'
  const miss = planBuilds(state)
  for (const component of ['runtime','node','c','wheels']) assert.deepEqual(miss[component], platforms)
  assert.equal(miss.reuseRunner, false)
  assert.deepEqual(miss.images, ['api'])
})

test('rebuild native dependents, missing outputs and moved registry tags independently', () => {
  const state = fixture()
  const proof = state.artifacts.find(a => a.name.includes('.lib_' + native) && a.name.includes('.503.'))
  proof.name = proof.name.replace(native, 'c'.repeat(64))
  const miss = planBuilds({ ...state, registryDigest: () => 'sha256:' + native })
  assert.equal(miss.reuseRunner, false)
  assert.deepEqual(miss.images, [])
  state.artifacts = state.artifacts.filter(a => a.name !== 'npm-linux-x64-gnu')
  assert.deepEqual(planBuilds(state).node, platforms)
  state.jobs.push({ name: 'wheels x64', run_attempt: 2, conclusion: 'cancelled' })
  assert.deepEqual(planBuilds({ ...state, attempt: 3 }).wheels, platforms)
})
