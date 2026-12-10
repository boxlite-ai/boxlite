import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { load } from 'js-yaml'
import { cacheKey } from '../../../.github/actions/release-build-cache/record.mjs'
import { buildKey, planBuilds } from './release-build-plan.mjs'

const sha = '1'.repeat(40)
const receipt = '2'.repeat(64)
const manifest = '3'.repeat(64)
const key = buildKey('v1.2.3', sha, 10)
const workflow = load(readFileSync(new URL('../../../.github/workflows/mbuild-release.yml', import.meta.url)))
const receiptStep = workflow.jobs.publish.steps.find(step => step.name?.includes('steps.saved.outputs.record')).name

function producer(unit, attempt, check, published = '') {
  const source = JSON.stringify({ scope: key, unit, attempt, check: String(check), receipt, manifest: published })
  return {
    name: unit, run_attempt: attempt, check_run_url: 'https://api.github.com/repos/boxlite-ai/boxlite/check-runs/' + check,
    conclusion: 'success',
    steps: [{ name: receiptStep.replace('${{ steps.saved.outputs.record }}', source), conclusion: 'success' }],
  }
}
const select = (jobs, options) => planBuilds({ key, attempt: 4, jobs, ...options }).sources

test('resolve uses the completed producer receipt even after GitHub removes all previous artifacts', () => {
  const job = producer('wheels-ubuntu-latest', 1, 123)
  const previousHit = { ...job, run_attempt: 2, steps: [{ name: 'Save release build cache', conclusion: 'skipped' }] }
  const keyFor = job => cacheKey(job.steps[0].name.slice('Build cache receipt '.length))
  assert.deepEqual(select([previousHit, job])[job.name], { key: keyFor(job), receipt, manifest: '', attempt: 1 })
  for (const wrongKey of [buildKey('v1.2.4', sha, 10), buildKey('v1.2.3', 'a'.repeat(40), 10), buildKey('v1.2.3', sha, 11)])
    assert.deepEqual(select([job], { key: wrongKey }), {})
  assert.deepEqual(select([{ ...job, check_run_url: 'checks/124' }]), {})
  assert.deepEqual(select([{ ...job, run_attempt: 2 }]), {})
  assert.deepEqual(select([{ ...job, steps: [{ ...job.steps[0], conclusion: 'skipped' }] }]), {})
  for (const conclusion of ['failure', 'timed_out', 'cancelled'])
    assert.deepEqual(select([job, { ...previousHit, conclusion }]), {})
  assert.deepEqual(select([job, { ...previousHit, steps: [] }]), {}, 'unknown later output invalidates the old receipt')
  const rebuilt = producer(job.name, 3, 456)
  assert.equal(select([rebuilt, previousHit, job])[job.name].key, keyFor(rebuilt))
})

test('only well-formed GHCR receipt digests reach publisher jobs', () => {
  for (const name of ['api','runner']) {
    const job = producer('ghcr-' + name, 1, 123, manifest)
    assert.ok(select([job])[job.name])
    assert.deepEqual(select([producer(job.name, 1, 123, 'invalid')]), {})
  }
})

test('carried jobs retain the originating check and cannot undo a real rebuild or failure', () => {
  // GitHub run 46630105219 retained the macOS wheel timeline from attempt 2 in attempt 5.
  const built = { ...producer('wheels-macos-15', 2, 142585460576),
    started_at: '2026-12-01T10:58:35Z', completed_at: '2026-12-01T11:31:41Z' }
  const copy = { ...built, run_attempt: 5, check_run_url: 'checks/142687754565' }
  const retry = jobs => select(jobs, { attempt: 6 })
  const first = retry([built])
  assert.ok(first[built.name])
  assert.deepEqual(retry([copy, built]), first)
  assert.deepEqual(retry([copy]), {}, 'a copy alone cannot authenticate a receipt')
  const failed = { ...built, run_attempt: 3, conclusion: 'failure', steps: [] }
  assert.deepEqual(retry([copy, built, failed]), {})
  const replacement = { ...producer(built.name, 4, 4321), started_at: built.started_at, completed_at: built.completed_at }
  assert.deepEqual(retry([copy, replacement, built]), retry([replacement]))
  assert.notDeepEqual(retry([replacement]), first)
  const failedCopy = { ...failed, run_attempt: 5, check_run_url: 'checks/12345' }
  assert.deepEqual(retry([failedCopy, failed, replacement]), retry([replacement]))
})
