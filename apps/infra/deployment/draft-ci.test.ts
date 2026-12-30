// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { runInNewContext } from 'node:vm'
import { load as loadYaml } from 'js-yaml'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '../../..')
const workflow = (name = 'test.yml'): any => loadYaml(readFileSync(join(root, '.github/workflows', name), 'utf8'))
const picomatch = createRequire(import.meta.url)('picomatch') as (patterns: string[]) => (path: string) => boolean
const sdkSuites = ['rust', 'python', 'node', 'go']

function evaluate(expression: string, context: any): any {
  return runInNewContext(expression.replace(/^\$\{\{\s*|\s*\}\}$/g, '')
    .replace(/\.([a-zA-Z_][\w]*-[\w-]+)/g, '["$1"]'), context, { timeout: 1000 })
}

const macosOptionalJobs = ['rust-macos-optional', 'go-darwin-arm64-optional', 'python-macos-optional', 'node-macos-optional']

function context(event: string, draft = false, selected = true, release = false, required = '') {
  const github = { event_name: event, event: { pull_request: { draft } }, ref: 'refs/pull/42/merge' }
  const filter = Object.fromEntries([...sdkSuites, 'api', 'setup', 'infra'].map((suite) => [suite, String(selected)]))
  const spec = workflow().jobs.changes.outputs
  const outputs = Object.fromEntries([...sdkSuites, 'api', 'setup'].map((suite) => [suite,
    String(evaluate(spec[suite], { github, steps: { filter: { outputs: filter } } }))]))
  outputs.infra = String(selected)
  outputs['macos-optional'] = String(evaluate(spec['macos-optional'],
    { github, vars: { BOXLITE_CI_MACOS_REQUIRED: required },
      steps: { release: { outputs: { 'is-release': event === 'pull_request' ? String(release) : '' } } } }))
  return { github, cancelled: () => false, needs: { changes: { result: 'success', outputs } } }
}

test('joining a native stack starts the required Test workflow', () => {
  const types = workflow().on.pull_request.types ?? ['opened', 'synchronize', 'reopened']
  assert.ok(types.includes('stacked'), 'stacked must start Test when an existing PR joins a native stack')
})

test('PR lifecycle triggers include becoming ready and returning to draft', () => {
  const types = workflow().on.pull_request.types ?? ['opened', 'synchronize', 'reopened']
  for (const action of ['opened', 'synchronize', 'reopened', 'ready_for_review', 'converted_to_draft']) {
    assert.ok(types.includes(action), `${action} must recalculate draft eligibility without another push`)
  }
})

for (const [file, job] of [
  ['api-client-drift.yml', 'check-generated-clients'],
  ['build-plugins.yml', 'build'],
] as const) {
  test(`${file} validates matching PRs once they are ready`, () => {
    const spec = workflow(file)
    assert.deepEqual(spec.on.pull_request.types, ['opened', 'synchronize', 'reopened', 'ready_for_review'])
    assert.ok(spec.on.pull_request.paths.length > 0, 'PRs still use path filtering')
    assert.equal(evaluate(spec.jobs[job].if, context('pull_request', true)), false)
    assert.equal(evaluate(spec.jobs[job].if, context('pull_request')), true)
  })
}

test('plugin builds still run for tag pushes and manual dispatches', () => {
  const build = workflow('build-plugins.yml')
  assert.deepEqual(build.on.push.tags, ['boxlite-plugin-v*'])
  assert.ok(Object.hasOwn(build.on, 'workflow_dispatch'))
  for (const event of ['push', 'workflow_dispatch']) {
    assert.equal(evaluate(build.jobs.build.if, { github: { event_name: event } }), true, event)
  }
})

for (const event of ['pull_request', 'push', 'merge_group', 'schedule', 'workflow_dispatch']) {
  test(`SDK jobs retain selection on ${event} when planning runs`, () => {
    const jobs = workflow().jobs
    const selected = context(event)
    assert.equal(evaluate(jobs.changes.if, selected), true)
    for (const suite of sdkSuites) {
      assert.equal(evaluate(jobs[suite].if, selected), true, suite)
      if (event !== 'schedule' && event !== 'workflow_dispatch') {
        assert.equal(evaluate(jobs[suite].if, context(event, false, false)), false, `${suite}: unchanged files`)
      }
    }
  })
}

test('Test and Lint plan heavy jobs only for selected merge groups', () => {
  for (const name of ['test.yml', 'lint.yml']) {
    const { changes } = workflow(name).jobs
    const queue = changes.steps.find((step: any) => step.id === 'queue')
    assert.equal(queue.uses, './.github/actions/plan-merge-queue-ci')
    assert.equal(evaluate(queue.if, { github: { event_name: 'merge_group' } }), true)
    for (const [event, output, runs] of [
      ['merge_group', 'false', false],
      ['merge_group', 'true', true],
      ['merge_group', '', true],
      ['pull_request', '', true],
      ['push', '', true],
    ] as const) {
      const ctx = { github: { event_name: event }, steps: { queue: { outputs: { 'run-queue-ci': output } } } }
      assert.equal(evaluate(changes.outputs['run-ci'], ctx), runs, name)
      for (const step of changes.steps.slice(changes.steps.indexOf(queue) + 1)) {
        assert.equal(evaluate(step.if ?? 'true', ctx), runs, step.id ?? step.name ?? step.uses)
      }
    }
  }
})

test('Go and Rust selection follows the artifacts each suite uses', () => {
  const jobs = workflow().jobs
  const ctx = context('pull_request')
  ctx.needs.changes.outputs.rust = 'false'
  const native = Object.entries<any>(jobs).filter(([id]) => id.startsWith('build-test-') || id === 'go' || id.startsWith('go-'))
  for (const [id, job] of native) {
    assert.equal(evaluate(job.if, ctx), id !== 'go-darwin-arm64', id)
  }
  const release = context('pull_request', false, true, true)
  for (const [id, job] of native) {
    assert.equal(evaluate(job.if, release), id !== 'go-darwin-arm64-optional', id)
  }
  ctx.needs.changes.outputs.rust = 'true'
  ctx.needs.changes.outputs.go = 'false'
  for (const [id, job] of native) {
    assert.equal(evaluate(job.if, ctx), ['build-test-guest', 'build-test-runtime'].includes(id), id)
  }
})

test('a failed native producer blocks only tests that need its artifacts', () => {
  const jobs = workflow().jobs
  const jobId = (name: string, target: string) => {
    const match = Object.keys(jobs).find(id =>
      jobs[id].name?.replace('${{ matrix.platform.target }}', target) === `${name} (${target})`)
    assert.ok(match, `${name} (${target})`)
    return match
  }
  const waitsFor = (id: string, failed: string): boolean =>
    id === failed || [jobs[id].needs ?? []].flat().some(parent => waitsFor(parent, failed))
  const x64 = 'linux-x64-gnu'
  const linuxArm = 'linux-arm64-gnu'
  const macArm = 'darwin-arm64'
  const targets = [x64, linuxArm, macArm]
  for (const [producer, target, blockedGo] of [
    ['Build Linux guest', x64, [x64]],
    ['Build Linux guest', linuxArm, [linuxArm, macArm]],
    ['Build native test inputs', x64, [x64]],
    ['Go Tests', linuxArm, [linuxArm]],
    ['Go Tests', macArm, [macArm]],
  ] as const) {
    const failed = jobId(producer, target)
    assert.deepEqual(targets.filter(t => waitsFor(jobId('Go Tests', t), failed)), blockedGo, failed)
    assert.equal(waitsFor('rust', failed), false, failed)
    assert.equal(waitsFor('rust-copy-vm', failed), target === x64, failed)
    assert.equal(waitsFor('serve-rest-e2e', failed), target === x64, failed)
    assert.ok(waitsFor('test-conclusion', failed), failed)
  }
})

test('returning to draft cancels the previous Test run for that PR', () => {
  const concurrency = workflow().concurrency
  const draft = context('pull_request', true)
  const ready = context('pull_request', false)
  const group = (ctx: any) => concurrency.group.replace(/\$\{\{\s*(.*?)\s*\}\}/g,
    (_match: string, expression: string) => String(evaluate(expression, ctx)))
  assert.equal(group(draft), group(ready))
  assert.equal(evaluate(concurrency['cancel-in-progress'], draft), true)
})

test('drafts retain formatting and lint checks', () => {
  const ctx = context('pull_request', true)
  Object.assign(ctx.needs.changes.outputs, { c: 'true', quality: 'true' })
  for (const job of ['rustfmt', 'clippy', 'python', 'node', 'c', 'go']) {
    assert.equal(evaluate(workflow('lint.yml').jobs[job].if, ctx), true, job)
  }
})

test('workflow and infrastructure changes run hosted regressions on ready PRs', () => {
  const spec = workflow()
  const infra = spec.jobs.infra
  assert.equal(evaluate(infra.if, context('pull_request')), true)
  assert.equal(evaluate(infra.if, context('pull_request', false, false)), false)
  assert.ok(infra.steps.some((step: any) => step.run === 'make coverage:infra'))
  assert.ok(!infra.steps.some((step: any) => step.uses === './.github/actions/setup-infra'),
    'regressions need no Pulumi CLI, stage configuration, or deployment setup')
  const filter = spec.jobs.changes.steps.find((step: any) => step.uses?.startsWith('dorny/paths-filter'))
  const matches = picomatch((loadYaml(filter.with.filters) as any).infra)
  for (const path of ['apps/infra/deployment/draft-ci.test.ts', '.github/workflows/test.yml', '.github/actions/setup-go/action.yml', '.github/ci-config.json', 'Makefile', 'make/test.mk', 'make/coverage.mk', 'make/changes.mk']) {
    assert.equal(matches(path), true, path)
  }
  assert.ok(infra.steps.some((step: any) => step.run === 'make test:unit:scripts'))
  for (const path of ['scripts/build/download-archive.sh', 'scripts/build/build-libseccomp.sh', 'scripts/build/retry-fetch.sh',
    'scripts/build/install-apk.sh', 'scripts/setup/setup-common.sh', 'apps/proxy/Dockerfile', 'scripts/util.sh']) {
    assert.equal(matches(path), true, path)
  }
  for (const path of ['docs/README.md', '.github/workflows/README.md', 'sdks/go/options.go']) {
    assert.equal(matches(path), false, path)
  }
})

test('a draft PR defers every job without reporting a passing required Test check', () => {
  const { jobs } = workflow()
  const draft = context('pull_request', true)
  assert.equal(evaluate(jobs.changes.if, draft), false, 'drafts skip test planning')
  for (const [id, job] of Object.entries<any>(jobs)) {
    if (id === 'changes' || id === 'test-conclusion') continue
    assert.ok([job.needs].flat().includes('changes'), `${id} must depend on test planning`)
    assert.doesNotMatch(job.if ?? '', /\b(?:always|cancelled|failure)\(/, id)
  }

  const conclusion = jobs['test-conclusion']
  assert.equal(evaluate(conclusion.if, draft), false)
  // A skipped job may report its name expression verbatim.
  const rawName = conclusion.name.replace(/^\$\{\{\s*|\s*\}\}$/g, '')
  assert.notEqual(rawName, 'Test (conclusion)')
  assert.notEqual(evaluate(conclusion.name, draft), 'Test (conclusion)')
  for (const event of ['pull_request', 'push', 'merge_group', 'schedule', 'workflow_dispatch']) {
    const active = context(event)
    assert.equal(evaluate(conclusion.if, active), true, event)
    assert.equal(evaluate(conclusion.name, active), 'Test (conclusion)', event)
  }
})

test('the required conclusion propagates infrastructure regression failures', () => {
  const conclusion = workflow().jobs['test-conclusion']
  assert.ok(conclusion.needs.includes('infra'), 'hosted regression failures must block the required conclusion')
  for (const result of ['success', 'skipped', 'failure', 'cancelled']) {
    const needs = Object.fromEntries(conclusion.needs.map((name: string) => [name, { result: name === 'infra' ? result : 'skipped' }]))
    const script = conclusion.steps[0].run.replaceAll('${{ toJSON(needs) }}', JSON.stringify(needs))
    const run = spawnSync('bash', ['-eo', 'pipefail', '-c', script], { encoding: 'utf8', timeout: 10_000 })
    assert.equal(run.error, undefined)
    assert.equal(run.status === 0, result === 'success' || result === 'skipped', run.stderr)
  }
})

test('an ordinary PR runs macOS tests outside the required conclusion', () => {
  const { jobs } = workflow()
  const gated = { 'rust-macos': 'rust-macos-optional', 'go-darwin-arm64': 'go-darwin-arm64-optional',
    python: 'python-macos-optional', node: 'node-macos-optional' }
  assert.deepEqual(Object.values(gated), macosOptionalJobs)
  const needs = (id: string) => [jobs[id].needs].flat()
  for (const [required, optional] of Object.entries(gated)) {
    assert.ok(jobs['test-conclusion'].needs.includes(required), required)
    assert.ok(!jobs['test-conclusion'].needs.includes(optional), optional + ' must not gate')
    assert.deepEqual(jobs[optional].steps, jobs[required].steps, optional)
    assert.deepEqual(needs(optional), needs(required), optional)
    assert.equal(jobs[optional]['continue-on-error'], undefined, optional + ' must report its own failure')
    assert.match(jobs[optional].name, /, optional\)$/)
  }
  const selected = (id: string, ctx: object) => evaluate(jobs[id].if, ctx)
  const ordinary = context('pull_request')
  for (const id of macosOptionalJobs) assert.equal(selected(id, ordinary), true, id)
  for (const id of ['rust-macos', 'go-darwin-arm64']) assert.equal(selected(id, ordinary), false, id)
  const unselected = context('pull_request', false, false)
  for (const id of macosOptionalJobs) assert.equal(selected(id, unselected), false, id + ' follows the path filter')
  const cases = [context('pull_request', false, true, true), context('pull_request', false, true, false, 'true'),
    context('push'), context('schedule'), context('workflow_dispatch')]
  for (const ctx of cases) {
    for (const id of macosOptionalJobs) assert.equal(selected(id, ctx), false, id + ' ' + ctx.github.event_name)
    for (const id of ['rust-macos', 'go-darwin-arm64']) assert.equal(selected(id, ctx), true, id + ' ' + ctx.github.event_name)
  }
  const queue = context('merge_group')
  for (const id of macosOptionalJobs) assert.equal(selected(id, queue), false, id + ' in the queue')
})

test('a macOS job that got a runner gates an ordinary PR, and one still waiting does not', (t) => {
  const job = workflow().jobs['test-conclusion']
  const gate = job.steps.find((s: any) => s.env?.JOBS_URL)
  assert.deepEqual(job.permissions, { actions: 'read' })
  assert.equal(gate.if, "needs.changes.outputs.macos-optional == 'true'")
  assert.equal(gate.env.SELECTED, '${{ toJSON(needs.changes.outputs) }}')
  assert.match(gate.env.JOBS_URL, /\/actions\/runs\/\$\{\{ github\.run_id \}\}\/jobs$/)
  assert.match(gate.run, /\$JOBS_URL\?filter=all&per_page=100&page=\$page/, 'earlier attempts must be read')
  assert.equal(evaluate(gate.env.WAIT_MINUTES, { vars: {} }), '10')
  assert.equal(evaluate(gate.env.WAIT_MINUTES, { vars: { BOXLITE_CI_MACOS_RUNNER_WAIT_MINUTES: '25' } }), '25')
  const dir = mkdtempSync(join(tmpdir(), 'macos-gate-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  // The stand-in for curl serves one saved response per poll and repeats the last one.
  writeFileSync(join(dir, 'curl'), '#!/bin/bash\nn=$(cat "$FAKE/n" 2>/dev/null || echo 0); n=$((n + 1)); echo "$n" > "$FAKE/n"\n' +
    '[ ! -f "$FAKE/fail-from" ] || [ "$n" -lt "$(cat "$FAKE/fail-from")" ] || exit 22\n' +
    'f="$FAKE/poll$n.json"; [ -f "$f" ] || f="$FAKE/last.json"; cat "$f"\n', { mode: 0o755 })
  const names = Object.fromEntries(macosOptionalJobs.map((id) => [id, workflow().jobs[id].name.replace(/\$\{\{[^}]*\}\}/g, 'x')]))
  // Real listings carry every step of every job, which makes them larger than one argument may be.
  const steps = Array.from({ length: 40 }, (_, number) => ({ name: 'step ' + number, status: 'completed', number, padding: 'x'.repeat(900) }))
  const row = (id: string, status: string, conclusion: string | null = null, runner: number | null = 7, attempt = 1) =>
    ({ name: names[id] + ' (macos-15)', status, conclusion, runner_id: runner, run_attempt: attempt, steps })
  const passed = (id: string) => row(id, 'completed', 'success')
  const linuxFailure = { name: 'Rust Tests (linux-x64-gnu)', status: 'completed', conclusion: 'failure', runner_id: 3 }
  const run = (polls: object[][], selected = { rust: 'true', go: 'true', python: 'true', node: 'true' }, key = 'jobs', wait = '0') => {
    for (const file of ['n', 'poll1.json', 'poll2.json']) rmSync(join(dir, file), { force: true })
    polls.forEach((jobs, i) => writeFileSync(join(dir, i === polls.length - 1 ? 'last.json' : `poll${i + 1}.json`), JSON.stringify({ [key]: jobs })))
    return spawnSync('bash', ['-c', gate.run], { encoding: 'utf8', env: { ...process.env, FAKE: dir, PATH: dir + ':' + process.env.PATH,
      GH_TOKEN: 'token', JOBS_URL: 'https://api.invalid/jobs', SELECTED: JSON.stringify(selected), WAIT_MINUTES: wait, POLL_SECONDS: '0' } })
  }
  const reads = () => Number(readFileSync(join(dir, 'n'), 'utf8'))
  const others = (id: string) => macosOptionalJobs.filter((other) => other !== id).map(passed)
  const listing = [...macosOptionalJobs.map(passed), linuxFailure]
  assert.ok(JSON.stringify(listing).length > 131072, 'the listing must exceed the size of one argument')
  assert.equal(run([listing]).status, 0, 'only optional macOS jobs are judged')
  assert.notEqual(run([listing], undefined, 'message').status, 0, 'a response without a job list cannot pass')
  for (const id of macosOptionalJobs) {
    for (const conclusion of ['failure', 'timed_out', 'cancelled']) {
      const result = run([[...others(id), row(id, 'completed', conclusion)]])
      assert.equal(result.status, 1, id + ' ' + conclusion + ' on a runner must gate')
      assert.match(result.stdout, /::error::/)
    }
    for (const [label, jobs] of [
      ['queued', [...others(id), row(id, 'queued', null, 0)]],
      ['queued with a null runner', [...others(id), row(id, 'queued', null, null)]],
      ['not created', others(id)],
      ['cancelled before a runner', [...others(id), row(id, 'completed', 'cancelled', 0)]],
      ['cancelled with a null runner', [...others(id), row(id, 'completed', 'cancelled', null)]],
    ] as const) {
      const result = run([jobs as object[]])
      assert.equal(result.status, 0, id + ' ' + label + ' must not gate: ' + result.stderr)
      assert.match(result.stdout, /::warning::No macOS runner picked up /, id + ' ' + label)
      assert.equal(reads(), 1, id + ' ' + label + ' is left out once the grace period is over')
    }
    // Inside the grace period a queued job is polled again, so its later result still gates.
    const queued = [...others(id), row(id, 'queued', null, 0)]
    const assigned = run([queued, [...others(id), row(id, 'in_progress')], [...others(id), row(id, 'completed', 'failure')]], undefined, 'jobs', '1')
    assert.equal(assigned.status, 1, id + ' queued then failed within the grace period must gate')
    assert.doesNotMatch(assigned.stdout, /::warning::/)
    assert.equal(reads(), 3, id + ' is read until it has a result')
    const late = run([queued, queued, [...others(id), passed(id)]], undefined, 'jobs', '1')
    assert.equal(late.status, 0, late.stderr)
    assert.doesNotMatch(late.stdout, /::warning::/, id + ' picked up within the grace period is judged, not left out')
    assert.equal(reads(), 3)
    const started = run([[...others(id), row(id, 'in_progress')], [...others(id), row(id, 'completed', 'failure')]])
    assert.equal(started.status, 1, id + ' is awaited once it has a runner')
    const finished = run([[...others(id), row(id, 'in_progress')], [...others(id), passed(id)]])
    assert.equal(finished.status, 0, finished.stderr)
    assert.doesNotMatch(finished.stdout, /::warning::/)
    const failedFirst = row(id, 'completed', 'failure')
    const stuckRerun = run([[...others(id), row(id, 'queued', null, 0, 2), failedFirst]])
    assert.equal(stuckRerun.status, 1, id + ': a rerun without a runner cannot erase the earlier failure')
    assert.equal(run([[...others(id), failedFirst, row(id, 'completed', 'success', 7, 2)]]).status, 0, id + ': a passing rerun clears it')
    assert.equal(run([[...others(id), row(id, 'completed', 'failure', 7, 2), passed(id)]]).status, 1, id + ': the newest result decides')
    const requeued = run([[...others(id), passed(id), row(id, 'queued', null, 0, 2)]])
    assert.equal(requeued.status, 0, requeued.stderr)
    assert.doesNotMatch(requeued.stdout, /::warning::/, id + ': an earlier pass stands when the rerun finds no runner')
  }
  const unselected = run([[passed('rust-macos-optional')]], { rust: 'true', go: 'false', python: 'false', node: 'false' })
  assert.equal(unselected.status, 0, unselected.stderr)
  assert.doesNotMatch(unselected.stdout, /::warning::/, 'an unselected suite is not awaited')
  // One listing spans two pages: a full first page, then the page holding the macOS jobs.
  const firstPage = Array.from({ length: 100 }, (_, i) => ({ name: 'Linux job ' + i, status: 'completed', conclusion: 'success', runner_id: 3, run_attempt: 1 }))
  const failing = [...others('go-darwin-arm64-optional'), row('go-darwin-arm64-optional', 'completed', 'failure')]
  assert.equal(run([firstPage, macosOptionalJobs.map(passed)]).status, 0, 'jobs on a second page are read')
  assert.equal(run([firstPage, failing]).status, 1, 'a failure on a second page gates')
  writeFileSync(join(dir, 'fail-from'), '2')
  assert.notEqual(run([firstPage, macosOptionalJobs.map(passed)]).status, 0, 'an unreadable second page cannot pass')
  writeFileSync(join(dir, 'fail-from'), '1')
  assert.notEqual(run([[]]).status, 0, 'an unreadable job list cannot pass')
  rmSync(join(dir, 'fail-from'))
  assert.notEqual(run([macosOptionalJobs.map(passed)], undefined, 'jobs', 'soon').status, 0, 'a non-numeric grace period cannot pass')
})

test('the PR release classifier decides whether macOS tests gate', () => {
  const { changes } = workflow().jobs
  const ids = changes.steps.map((step: any) => step.id)
  const classify = changes.steps[ids.indexOf('release')]
  assert.equal(classify.uses, './.github/actions/is-release-pr')
  assert.ok(ids.indexOf('release') < ids.indexOf('queue'), 'steps after queue follow the queue plan')
  for (const [event, runs] of [['pull_request', true], ['merge_group', false], ['push', false]] as const) {
    assert.equal(evaluate(classify.if, { github: { event_name: event } }), runs, event)
  }
  for (const [event, release, required, optional] of [
    ['pull_request', 'false', '', true], ['pull_request', 'true', '', false],
    ['pull_request', 'false', 'true', false], ['pull_request', 'false', 'false', true],
    ['merge_group', '', '', false], ['push', '', '', false], ['schedule', '', '', false], ['workflow_dispatch', '', '', false],
  ] as const) {
    const ctx = { github: { event_name: event }, vars: { BOXLITE_CI_MACOS_REQUIRED: required },
      steps: { release: { outputs: { 'is-release': release } } } }
    assert.equal(evaluate(changes.outputs['macos-optional'], ctx), optional, [event, release, required].join(' '))
  }
})

test('release Rust runs on macOS even without a Rust path change', () => {
  const jobs = workflow().jobs
  const ctx = context('merge_group', false, false)
  const outputs = ctx.needs.changes.outputs
  outputs['is-release'] = 'true'
  assert.equal(evaluate(jobs['rust-macos'].if, ctx), true)
  assert.equal(evaluate(jobs.rust.if, ctx), false)
  assert.equal(evaluate(jobs['rust-copy-vm'].if, ctx), false)
  outputs.rust = 'true'
  assert.equal(evaluate(jobs.rust.if, ctx), true)
  outputs.go = 'true'
  assert.equal(evaluate(jobs['go-darwin-arm64'].if, ctx), true)
  outputs['is-release'] = 'false'
  assert.equal(evaluate(jobs['rust-macos'].if, ctx), false)
  assert.equal(evaluate(jobs['go-darwin-arm64'].if, ctx), false)
  assert.equal(evaluate(jobs['go-linux-arm64'].if, ctx), true)
})

test('queue conclusion requires successful macOS jobs for the selected release suites', () => {
  const job = workflow().jobs['test-conclusion']
  const ctx = context('merge_group')
  assert.equal(evaluate(job.if, { ...ctx, cancelled: () => true }), true)
  const gate = job.steps.find((s: any) => s.env?.TEST_JOBS)
  assert.equal(evaluate(gate.if, ctx), true)
  assert.equal(gate.env.TEST_JOBS, '${{ toJSON(needs) }}')
  const results = Object.fromEntries(job.needs.map((id: string) => [id, { result: 'success' }]))
  const mac = JSON.stringify([{ target: 'darwin-arm64' }])
  const sdk = JSON.stringify([{ platform: { target: 'darwin-arm64' } }])
  const plan: Record<string, string> = { ...ctx.needs.changes.outputs, 'is-release': 'true', 'darwin-arm64': mac,
    'python-test-matrix': sdk, 'node-test-matrix': sdk }
  results.changes.outputs = plan
  const passes = () => spawnSync('bash', ['-ec', gate.run], {
    env: { ...process.env, TEST_JOBS: JSON.stringify(results) },
  }).status === 0
  assert.equal(passes(), true)
  for (const id of ['rust-macos', 'python', 'node', 'go-darwin-arm64']) {
    for (const result of ['skipped', 'cancelled', 'failure']) {
      results[id].result = result
      assert.equal(passes(), false, id + ' ' + result)
    }
    results[id].result = 'success'
  }
  plan['node-test-matrix'] = '[]'
  assert.equal(passes(), false, 'Linux-only SDK success cannot qualify a release')
  plan.node = 'false'
  results.node.result = 'skipped'
  assert.equal(passes(), true, 'unselected SDK may skip')
  plan['is-release'] = ''
  assert.equal(passes(), false, 'unknown queue classification cannot pass')
  plan['is-release'] = 'false'
  results['rust-macos'].result = 'skipped'
  assert.equal(passes(), true)
})
