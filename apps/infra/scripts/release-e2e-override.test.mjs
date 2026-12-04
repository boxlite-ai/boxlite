// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import test from 'node:test'
import { load } from 'js-yaml'
import { linuxClients } from './release-candidate.mjs'
import { approveFailedTests } from './release-e2e-override.mjs'

const workflow = name => load(readFileSync(new URL('../../../.github/workflows/' + name + '.yml', import.meta.url), 'utf8'))
const e2e = workflow('e2e-cloud')
const release = workflow('mbuild-release')
const rollout = workflow('mdeploy-all')

function temporaryDirectory(t) {
  const dir = mkdtempSync(join(tmpdir(), 'boxlite-review-e2e-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  return dir
}

test('the REST E2E target preserves the original pytest exit code across make', t => {
  const cwd = temporaryDirectory(t)
  mkdirSync(join(cwd, 'apps/e2e'), { recursive: true })
  const target = fileURLToPath(new URL('../../../make/test.mk', import.meta.url))
  const exitFile = join(cwd, 'lane.exitcode')
  writeFileSync(join(cwd, 'python3'), '#!/bin/sh\n[ "$1" = -m ] && [ "$2" = pytest ] || exit 99\nexit "$PYTEST_STATUS"\n', { mode: 0o755 })
  for (const code of [0, 1, 2, 3, 137]) {
    const result = spawnSync('make', ['-f', target, 'test:rest:e2e'], { cwd, env: {
      ...process.env, PATH: cwd + ':' + process.env.PATH, BOXLITE_E2E_EXIT_FILE: exitFile, PYTEST_STATUS: String(code),
    } })
    assert.equal(result.status === 0, code === 0)
    assert.equal(readFileSync(exitFile, 'utf8').trim(), String(code))
  }
})

test('release-only test outcomes require complete and consistent JUnit evidence', t => {
  const cwd = temporaryDirectory(t)
  const script = fileURLToPath(new URL('../../../scripts/ci/release-e2e-result.py', import.meta.url))
  const env = { ...process.env, GITHUB_OUTPUT: join(cwd, 'output'), IDENTITY_RESULT: 'success', CATALOG_RESULT: 'success', SUITE_RESULT: 'success' }
  const report = body => '<testsuites><testsuite><testcase>' + body + '</testcase></testsuite></testsuites>'
  for (const name of ['pytest-identities', 'pytest-catalog']) {
    writeFileSync(join(cwd, name + '.xml'), report(''))
    writeFileSync(join(cwd, name + '.exitcode'), '0')
  }
  function classify(body, outcome, exitCode = outcome === 'success' ? 0 : 1) {
    writeFileSync(join(cwd, 'pytest-junit.exitcode'), String(exitCode))
    const path = join(cwd, 'pytest-junit.xml')
    if (body === null) rmSync(path, { force: true })
    else writeFileSync(path, body)
    writeFileSync(env.GITHUB_OUTPUT, '')
    const result = spawnSync('python3', [script], { cwd, env: { ...env, SUITE_RESULT: outcome } })
    return result.status === 0 ? readFileSync(env.GITHUB_OUTPUT, 'utf8').trim() : 'blocked'
  }
  assert.equal(classify(report(''), 'success'), 'result=success')
  assert.equal(classify(report('<failure/>'), 'failure'), 'result=failure')
  for (const code of [2, 3, 4, 5, 137]) assert.equal(classify(report('<failure/>'), 'failure', code), 'blocked')
  for (const [xml, outcome] of [
    [report(''), 'failure'], [report('<failure/>'), 'cancelled'], [report('<failure/>'), 'success'],
    [report('<error/>'), 'failure'], [report('<skipped/>'), 'success'], [null, 'failure'], ['<partial>', 'failure'],
  ]) assert.equal(classify(xml, outcome), 'blocked')
})

test('the review authorizes only the candidate, run and immutable failure artifact named in the GitHub approval', t => {
  const cwd = temporaryDirectory(t)
  const tag = 'v1.2.3'
  const sha = 'a'.repeat(40)
  const digest = 'sha256:' + 'b'.repeat(64)
  const pins = { tag, sha, images: { api: digest }, runner: { manifest: digest, archive: digest } }
  const clients = Object.fromEntries(Object.values(linuxClients(tag)).flat().map(name => [name, digest]))
  writeFileSync(join(cwd, 'release-candidate.json'), JSON.stringify(pins))
  writeFileSync(join(cwd, 'tested-clients.json'), JSON.stringify(clients))
  const env = { ...process.env, TAG: tag, SHA: sha, CANDIDATE: '12', DIGEST: digest, PINS: JSON.stringify(pins),
    EVIDENCE_ID: '55', GITHUB_RUN_ID: '83', DEPLOYMENT_ATTEMPT: '2' }
  const writer = e2e.jobs.e2e.steps.find(step => step.name === 'Record the deployed pins and tested client hashes')
  execFileSync('bash', ['-eu', '-c', writer.run], { cwd, env: { ...env, GITHUB_RUN_ATTEMPT: '2', RELEASE_TAG: tag, RELEASE_ASSET_DIR: cwd, DECISION: 'failed' } })
  const evidence = JSON.parse(readFileSync(join(cwd, 'acceptance.json'), 'utf8'))
  const review = { state: 'approved', user: { login: 'reviewer' }, environments: [{ name: 'release-e2e-override' }], comment: 'waive 55 incident #123' }
  const receipt = approveFailedTests(evidence, [review], env)
  assert.deepEqual(receipt, { ...evidence, status: 'waived', approval: { reviewer: 'reviewer', reason: 'incident #123', evidence_id: '55' } })
  for (const change of [{ run: 84 }, { attempt: 1 }, { candidate: 13 }, { digest: 'sha256:' + 'c'.repeat(64) }, { tag: 'v1.2.4' }, { sha: 'b'.repeat(40) },
    { images: {} }, { runner: {} }, { clients: {} }, { status: 'passed' }]) {
    assert.throws(() => approveFailedTests({ ...evidence, ...change }, [review], env), undefined, JSON.stringify(change))
  }
  for (const change of [{ state: 'rejected' }, { user: {} }, { comment: 'waive 55  ' }, { comment: 'waive 56 different failure' }, { environments: [{ name: 'prod' }] }]) {
    assert.throws(() => approveFailedTests(evidence, [{ ...review, ...change }], env), /Approve release-e2e-override/)
  }
  assert.throws(() => approveFailedTests(evidence, [], env))
})

test('only release test steps tolerate failure and the protected review gates both downstream paths', () => {
  assert.equal(release.jobs.dev.with.allow_e2e_override, true)
  for (const definition of [rollout, e2e]) {
    assert.equal(definition.on.workflow_call.inputs.allow_e2e_override.default, false)
    assert.equal(definition.on.workflow_dispatch.inputs.allow_e2e_override, undefined)
  }
  assert.deepEqual(e2e.jobs.e2e.steps.filter(step => String(step['continue-on-error']).includes('allow_e2e_override')).map(step => step.id), ['identity', 'catalog', 'suite'])
  const jobs = release.jobs
  assert.equal(jobs['e2e-override'].environment, 'release-e2e-override')
  assert.deepEqual(jobs['e2e-override'].permissions, { contents: 'read', actions: 'read' })
  assert.equal(jobs['e2e-override'].steps.find(step => step.uses?.startsWith('actions/download-artifact')).with['artifact-ids'], '${{ needs.dev.outputs.failure_evidence_id }}')
  const needs = {
    resolve: { outputs: { mode: 'release' } }, dev: { result: 'success', outputs: { e2e_result: 'failure', failure_evidence_id: '55', deployment_attempt: '2', accepted_attempt: '' } },
    'request-e2e-override': { result: 'success' }, 'e2e-override': { result: 'skipped', outputs: { attempt: '' } },
    distribution: { result: 'success' }, 'build-go': { result: 'success' }, 'build-go-other': { result: 'success' }, 'accepted-candidate': { result: 'skipped' },
  }
  function selected(id, cancelled = false) {
    const condition = jobs[id].if.replace(/^\$\{\{\s*|\s*\}\}$/g, '').replace(/needs\.([\w]+-[\w-]+)/g, "needs['$1']")
    return Boolean(new Function('needs', 'github', 'cancelled', 'return (' + condition + ')')(needs, { ref: 'refs/heads/main' }, () => cancelled))
  }
  function downstream() { return ['prod', 'attach'].map(id => selected(id)) }
  assert.equal(selected('request-e2e-override'), true)
  assert.equal(selected('request-e2e-override', true), false)
  for (const key of ['failure_evidence_id', 'deployment_attempt']) {
    const value = needs.dev.outputs[key]
    needs.dev.outputs[key] = ''
    assert.equal(selected('request-e2e-override'), false)
    needs.dev.outputs[key] = value
  }
  needs.resolve.outputs.mode = 'component'
  assert.equal(selected('request-e2e-override'), false)
  needs.resolve.outputs.mode = 'release'
  for (const result of ['skipped', 'failure', 'cancelled']) {
    needs['e2e-override'].result = result
    assert.deepEqual(downstream(), [false, false])
  }
  needs['e2e-override'].result = 'success'
  assert.deepEqual(downstream(), [false, false])
  needs['e2e-override'].outputs.attempt = '2'
  assert.deepEqual(downstream(), [true, true])
  needs.dev.result = 'failure'
  assert.equal(selected('request-e2e-override'), false)
  assert.deepEqual(downstream(), [false, false])
  needs.dev.result = 'success'
  needs.dev.outputs.e2e_result = 'success'
  needs.dev.outputs.accepted_attempt = '2'
  needs['e2e-override'] = { result: 'skipped', outputs: { attempt: '' } }
  assert.equal(selected('request-e2e-override'), false)
  assert.deepEqual(downstream(), [true, true])
})
