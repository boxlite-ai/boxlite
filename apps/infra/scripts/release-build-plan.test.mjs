import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { load } from 'js-yaml'
import { buildKey, planBuilds } from './release-build-plan.mjs'

const sha = '1'.repeat(40)
const receipt = '2'.repeat(64)
const manifest = '3'.repeat(64)
const key = buildKey('v1.2.3', sha, 10)
const workflow = load(readFileSync(new URL('../../../.github/workflows/mbuild-release.yml', import.meta.url)))
const receiptStep = workflow.jobs.publish.steps.find(step => step.name?.includes('steps.saved.outputs.key')).name

function producer(unit, attempt, check, published = '') {
  const source = [key, unit, attempt, check, receipt, published].join('.')
  return {
    name: unit, run_attempt: attempt, check_run_url: 'https://api.github.com/repos/boxlite-ai/boxlite/check-runs/' + check,
    conclusion: 'success',
    steps: [{ name: receiptStep.replace('${{ steps.saved.outputs.key }}', source), conclusion: 'success' }],
  }
}
const select = (jobs, options) => planBuilds({ key, attempt: 4, jobs, registryDigest: () => 'sha256:' + manifest, ...options }).sources

test('resolve uses the completed producer receipt even after GitHub removes all previous artifacts', () => {
  const job = producer('wheels-ubuntu-latest', 1, 123)
  const previousHit = { ...job, run_attempt: 2, steps: [{ name: 'Save release build cache', conclusion: 'skipped' }] }
  assert.equal(select([previousHit, job])[job.name], [key, job.name, 1, 123, receipt, ''].join('.'))
  for (const wrongKey of [buildKey('v1.2.4', sha, 10), buildKey('v1.2.3', 'a'.repeat(40), 10), buildKey('v1.2.3', sha, 11)])
    assert.deepEqual(select([job], { key: wrongKey }), {})
  assert.deepEqual(select([{ ...job, check_run_url: 'checks/124' }]), {})
  assert.deepEqual(select([{ ...job, run_attempt: 2 }]), {})
  assert.deepEqual(select([{ ...job, steps: [{ ...job.steps[0], conclusion: 'skipped' }] }]), {})
  for (const conclusion of ['failure', 'timed_out', 'cancelled'])
    assert.deepEqual(select([job, { ...previousHit, conclusion }]), {})
  assert.deepEqual(select([job, { ...previousHit, steps: [] }]), {}, 'unknown later output invalidates the old receipt')
  const rebuilt = producer(job.name, 3, 456)
  assert.equal(select([rebuilt, previousHit, job])[job.name], [key, job.name, 3, 456, receipt, ''].join('.'))
})

test('image and Runner cache hits require the current GHCR tag digest', () => {
  for (const name of ['api','runner']) {
    const job = producer('ghcr-' + name, 1, 123, manifest)
    assert.ok(select([job])[job.name])
    for (const current of [undefined, 'sha256:' + receipt]) assert.deepEqual(select([job], { registryDigest: () => current }), {})
  }
})
