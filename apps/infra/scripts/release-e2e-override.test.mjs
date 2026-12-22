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
import { approveFailedTests, reviewHistory, subject } from './release-e2e-override.mjs'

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
    EVIDENCE_ID: '55', GITHUB_RUN_ID: '83', DEPLOYMENT_ATTEMPT: '1', E2E_ATTEMPT: '2' }
  const writer = e2e.jobs.e2e.steps.find(step => step.name === 'Record the deployed pins and tested client hashes')
  execFileSync('bash', ['-eu', '-c', writer.run], { cwd, env: { ...env, GITHUB_RUN_ATTEMPT: '2', RELEASE_TAG: tag, RELEASE_ASSET_DIR: cwd, DECISION: 'failed' } })
  const evidence = JSON.parse(readFileSync(join(cwd, 'acceptance.json'), 'utf8'))
  env.GITHUB_RUN_ATTEMPT = '2'
  const reviewer = { id: 'U1', login: 'reviewer' }
  const review = { id: 'B', state: 'APPROVED', user: reviewer, comment: ' incident #123 ' }
  const prior = { ...review, id: 'A' }
  const reviewers = [{ type: 'User', reviewer: { node_id: 'U1' } }]
  const approve = (data, reviews, binding, current = env) =>
    approveFailedTests(data, { environment: 'E', reviewers, reviews }, current, binding)
  const first = { ...env, E2E_ATTEMPT: '1', GITHUB_RUN_ATTEMPT: '1', EVIDENCE_ID: '54' }
  const one = { environment: 'E', subject: subject(first), reviewIds: [] }
  assert.equal(approve({ ...evidence, attempt: 1 }, [prior], one, first).approval.review_id, 'A')
  const two = { environment: 'E', subject: subject(env), reviewIds: ['A'] }
  assert.throws(() => approve(evidence, [prior], two), /exactly one/)
  assert.throws(() => approve(evidence, [prior, review], one), /another request/)
  assert.throws(() => subject({ ...env, GITHUB_RUN_ATTEMPT: '3' }), /current attempt/)
  assert.deepEqual(approve(evidence, [prior, review], two), { ...evidence, status: 'waived', approval: {
    reviewer: 'reviewer', reason: 'incident #123', evidence_id: '55', review_id: 'B',
  } })
  for (const change of [{ run: 84 }, { attempt: 1 }, { candidate: 13 }, { digest: 'sha256:' + 'c'.repeat(64) },
    { tag: 'v1.2.4' }, { sha: 'b'.repeat(40) }, { images: {} }, { runner: {} }, { clients: {} }, { status: 'passed' }])
    assert.throws(() => approve({ ...evidence, ...change }, [prior, review], two))
  for (const change of [{ state: 'REJECTED' }, { user: {} }, { user: { id: 'U2', login: 'other' } }, { comment: ' \t ' }])
    assert.throws(() => approve(evidence, [prior, { ...review, ...change }], two))
  assert.throws(() => approve(evidence, [review], two), /Incomplete prior/)
  assert.throws(() => approve(evidence, [prior, review, { ...review, id: 'C' }], two), /exactly one/)

  const save = (name, json) => writeFileSync(join(cwd, name), JSON.stringify(json))
  const waiver = { id: 'E', name: 'release-e2e-override' }
  const page = nodes => ({ nodes, totalCount: nodes.length, pageInfo: { hasNextPage: false } })
  const history = reviews => save('history.json', { data: { node: { runAttempt: 2, deploymentReviews:
    page(reviews.map(item => ({ ...item, environments: page([waiver]) }))) } } })
  save('run.json', { id: 83, run_attempt: 2, node_id: 'run' })
  save('environment.json', { name: waiver.name, node_id: waiver.id, protection_rules: [{ type: 'required_reviewers', reviewers }] })
  writeFileSync(join(cwd, 'gh'), `#!/bin/sh
case "$2" in
  repos/example/repo/actions/runs/83) cat run.json ;;
  repos/example/repo/environments/release-e2e-override) cat environment.json ;;
  graphql) cat history.json ;;
  *) exit 42 ;;
esac
`, { mode: 0o755 })
  const cliEnv = { ...env, GITHUB_REPOSITORY: 'example/repo', GITHUB_OUTPUT: join(cwd, 'out'), PATH: cwd + ':' + env.PATH }
  const cli = fileURLToPath(new URL('./release-e2e-override.mjs', import.meta.url))
  history([prior])
  execFileSync(process.execPath, [cli, 'request'], { cwd, env: cliEnv })
  const binding = readFileSync(cliEnv.GITHUB_OUTPUT, 'utf8').trim().slice('binding='.length)
  assert.deepEqual(JSON.parse(binding), two)
  mkdirSync(join(cwd, 'e2e-evidence'))
  save('e2e-evidence/acceptance.json', evidence)
  const approveCli = () => spawnSync(process.execPath, [cli], { cwd, encoding: 'utf8', env: { ...cliEnv, WAIVER_REQUEST: binding } })
  assert.match(approveCli().stderr, /Expected exactly one new waiver review/)
  history([prior, review])
  const decision = approveCli()
  assert.equal(decision.status, 0, decision.stderr)
  assert.deepEqual(JSON.parse(readFileSync(join(cwd, 'acceptance.json'), 'utf8')), approve(evidence, [prior, review], two))

})

test('review history paginates both connections and refuses partial or denied reads', async () => {
  const env = { GITHUB_REPOSITORY: 'example/repo', GITHUB_RUN_ID: '83', GITHUB_RUN_ATTEMPT: '2' }
  const waiver = { id: 'E', name: 'release-e2e-override' }
  const other = { id: 'D', name: 'dev' }
  const page = (nodes, totalCount, endCursor) => ({ nodes, totalCount, pageInfo: { hasNextPage: !!endCursor, endCursor } })
  const calls = []
  async function request(path, ...args) {
    if (path.endsWith('/83')) return { id: 83, run_attempt: 2, node_id: 'run' }
    if (path.endsWith('/release-e2e-override')) return { node_id: 'E', name: waiver.name,
      protection_rules: [{ type: 'required_reviewers', reviewers: [{ type: 'User' }] }] }
    const id = args.find(arg => arg.startsWith('id='))
    const cursor = args.find(arg => arg.startsWith('after='))
    calls.push([id, cursor])
    const node = id === 'id=A' ? { environments: page([waiver], 2) } : { runAttempt: 2,
      deploymentReviews: cursor ? page([{ id: 'B', environments: page([other], 1) }], 2)
        : page([{ id: 'A', environments: page([other], 2, 'next-env') }], 2, 'next-review') }
    return { data: { node } }
  }
  const history = await reviewHistory(env, request)
  assert.deepEqual(history.reviews.map(r => r.id), ['A'])
  assert.deepEqual(calls, [['id=run', undefined], ['id=run', 'after=next-review'], ['id=A', 'after=next-env']])
  for (const response of [{ errors: [{ message: 'forbidden' }] }, { data: { node: { runAttempt: 2, deploymentReviews: page([], 1) } } }])
    await assert.rejects(reviewHistory(env, (...args) => args[0] === 'graphql' ? response : request(...args)))
})

test('only release test steps tolerate failure and the protected review gates production', () => {
  assert.equal(release.jobs.dev.with.allow_e2e_override, "${{ needs.resolve.outputs.mode == 'release' }}")
  for (const definition of [rollout, e2e]) {
    assert.equal(definition.on.workflow_call.inputs.allow_e2e_override.default, false)
    assert.equal(definition.on.workflow_dispatch.inputs.allow_e2e_override, undefined)
  }
  assert.deepEqual(e2e.jobs.e2e.steps.filter(step => String(step['continue-on-error']).includes('allow_e2e_override')).map(step => step.id), ['identity', 'catalog', 'suite'])
  const jobs = release.jobs
  assert.equal(jobs['e2e-override'].environment, 'release-e2e-override')
  assert.deepEqual(jobs['e2e-override'].permissions, { contents: 'read', actions: 'read', deployments: 'read' })
  assert.equal(jobs['e2e-override'].steps.find(step => step.uses?.startsWith('actions/download-artifact')).with['artifact-ids'], '${{ needs.dev.outputs.failure_evidence_id }}')
  const needs = {
    resolve: { outputs: { mode: 'release' } }, dev: { result: 'success', outputs: { e2e_result: 'failure', failure_evidence_id: '55', deployment_attempt: '1', e2e_attempt: '2', accepted_attempt: '' } },
    'request-e2e-override': { result: 'success' }, 'e2e-override': { result: 'skipped', outputs: { attempt: '' } },
    verify: { result: 'success' },
    distribution: { result: 'success' }, 'build-go': { result: 'success' }, 'build-go-other': { result: 'success' }, 'accepted-candidate': { result: 'skipped' },
  }
  function selected(id, cancelled = false) {
    const condition = jobs[id].if.replace(/^\$\{\{\s*|\s*\}\}$/g, '').replace(/needs\.([\w]+-[\w-]+)/g, "needs['$1']")
    return Boolean(new Function('needs', 'github', 'cancelled', 'return (' + condition + ')')(needs, { ref: 'refs/heads/main', run_attempt: '2' }, () => cancelled))
  }
  assert.equal(selected('request-e2e-override'), true)
  assert.equal(selected('request-e2e-override', true), false)
  for (const key of ['failure_evidence_id', 'e2e_attempt']) {
    const value = needs.dev.outputs[key]
    needs.dev.outputs[key] = ''
    assert.equal(selected('request-e2e-override'), false)
    needs.dev.outputs[key] = value
  }
  needs.dev.outputs.e2e_attempt = '1'
  assert.equal(selected('request-e2e-override'), false)
  needs.dev.outputs.e2e_attempt = '2'
  needs.resolve.outputs.mode = 'component'
  assert.equal(selected('request-e2e-override'), false)
  needs.resolve.outputs.mode = 'release'
  for (const result of ['skipped', 'failure', 'cancelled']) {
    needs['e2e-override'].result = result
    assert.equal(selected('prod'), false)
  }
  needs['e2e-override'].result = 'success'
  assert.equal(selected('prod'), false)
  needs['e2e-override'].outputs.attempt = '2'
  assert.equal(selected('prod'), true)
  needs.verify.result = 'failure'
  assert.equal(selected('prod'), false, 'production requires successful dev verification')
  needs.verify.result = 'success'
  needs.dev.result = 'failure'
  assert.equal(selected('request-e2e-override'), false)
  assert.equal(selected('prod'), false)
  needs.dev.result = 'success'
  needs.dev.outputs.e2e_result = 'success'
  needs.dev.outputs.accepted_attempt = '2'
  needs['e2e-override'] = { result: 'skipped', outputs: { attempt: '' } }
  assert.equal(selected('request-e2e-override'), false)
  assert.equal(selected('prod'), true)
})

test('full release attachment requires dev verification, including on packaging retries', () => {
  const needs = {
    resolve: { outputs: {} },
    distribution: { result: 'success' },
    dev: { result: 'success', outputs: { accepted_attempt: '' } },
    'e2e-override': { result: 'success', outputs: { attempt: '' } },
    verify: { result: 'success' },
    'build-go': { result: 'success' },
    'build-go-other': { result: 'success' },
    'accepted-candidate': { result: 'skipped' },
  }
  const condition = release.jobs.attach.if.replace(/^\$\{\{\s*|\s*\}\}$/g, '').replace(/needs\.([\w]+-[\w-]+)/g, "needs['$1']")
  const gate = new Function('needs', 'github', 'inputs', 'cancelled', 'return (' + condition + ')')
  const eligible = (buildOnly, cancelled) => gate(needs, { ref: 'refs/heads/main', run_attempt: '2' },
    { command: 'publish', 'build-only': buildOnly }, () => cancelled)
  assert.equal(eligible(true, false), false)
  assert.equal(eligible(false, true), false)
  assert.equal(eligible(false, false), true,
    'verified distribution must reach the durable acceptance check after a packaging retry')
  for (const result of ['failure', 'skipped', 'cancelled']) {
    needs.verify.result = result
    assert.equal(eligible(false, false), false, 'attachment must wait for dev verification after ' + result)
  }
})

test('a packaging retry resolves the effective jobs from GitHub', async t => {
  const tag = 'v1.2.3'
  const digest = 'sha256:' + 'a'.repeat(64)
  const dir = temporaryDirectory(t)
  const platforms = JSON.parse(readFileSync(new URL('../../../.github/ci-config.json', import.meta.url))).platforms
  mkdirSync(join(dir, '.github'))
  writeFileSync(join(dir, '.github/ci-config.json'), JSON.stringify({ platforms }))
  const api = 'repos/example/repo/actions/runs/10/attempts/2/jobs?per_page='
  writeFileSync(join(dir, 'gh'), `#!/bin/sh
echo "$*" >> calls
status=$(sed -n "$(wc -l < calls | tr -d ' ')p" failures)
if [ -n "$status" ]; then
  echo 'private response'
  echo "gh: Server Error (HTTP $status)" >&2
  exit 1
fi
cat pages.json
`, { mode: 0o755 })
  const publish = release.jobs.attach.steps.find(step => step.id === 'publication')
  const script = fileURLToPath(new URL('../../../' + publish.run.split(' ')[1], import.meta.url))
  const success = name => ({ name, conclusion: 'success', status: 'completed' })
  const go = platforms.map(({ target }) => ({
    ...success((target === 'linux-x64-gnu' ? 'build-go' : 'build-go-other') + ' / Test (' + target + ')'),
    steps: [success('Test Go SDK')],
  }))
  function producer(steps, prefix, fields) {
    const template = steps.find(step => step.name?.startsWith(prefix)).name
    return success(template.replace(/\$\{\{ (.*?) \}\}/g, (_, key) => {
      assert.ok(Object.hasOwn(fields, key), 'Unexpected producer field: ' + key)
      return fields[key]
    }))
  }
  const receipt = (verdict, attempt, id) => producer(e2e.jobs.e2e.steps, 'Release E2E receipt ', {
    'steps.verdict.outputs.result': verdict, 'github.run_attempt': attempt, 'inputs.candidate_id': '7',
    'inputs.candidate_digest': digest, 'steps.receipt.outputs.artifact-id': id,
  })
  const dev = { ...success('Dev deployment and acceptance / Dev release E2E / E2E suite (dev)'), steps: [receipt('success', '1', '51')] }
  const waiver = {
    ...success('Review failed dev E2E · ' + tag + ' · attempt 1'),
    steps: [producer(release.jobs['e2e-override'].steps, 'Approved release E2E receipt ', {
      'needs.dev.outputs.failure_evidence_id': '52', 'steps.approved.outputs.artifact-id': '53',
    })],
  }
  function resolve(other, results = 'success skipped success success', failures = []) {
    writeFileSync(join(dir, 'calls'), '')
    writeFileSync(join(dir, 'failures'), failures.join('\n') + '\n')
    writeFileSync(join(dir, 'pages.json'), JSON.stringify([{ jobs: go }, { jobs: other }]))
    writeFileSync(join(dir, 'output'), '')
    return spawnSync(process.execPath, [script], { cwd: dir, encoding: 'utf8', env: {
      ...process.env, PATH: dir + ':' + process.env.PATH, GITHUB_REPOSITORY: 'example/repo', GITHUB_RUN_ID: '10',
      GITHUB_RUN_ATTEMPT: '2', TAG: tag, GITHUB_OUTPUT: join(dir, 'output'), PREREQUISITE_RESULTS: results,
    } })
  }
  function selected(other) {
    const result = resolve(other)
    assert.equal(result.status, 0, result.stderr)
    const output = readFileSync(join(dir, 'output'), 'utf8').trim().split('\n')
    return Object.fromEntries(output.map(line => line.split('=')))
  }
  assert.equal(selected([dev]).artifact_ids, '7,51')
  const calls = () => readFileSync(join(dir, 'calls'), 'utf8').trim().split('\n')
  await t.test('use smaller pages for the same run and attempt', () => {
    assert.deepEqual(calls(), ['api --paginate --slurp ' + api + '20'])
  })
  await t.test('retry temporary GitHub errors and deliver valid receipts', () => {
    const result = resolve([dev], undefined, [502, 503])
    assert.equal(result.status, 0, result.stderr)
    assert.equal(calls().length, 3)
    assert.match(result.stderr, /HTTP 502.*retry/i)
    assert.match(readFileSync(join(dir, 'output'), 'utf8'), /artifact_ids=7,51/)
  })
  for (const [code, count] of [[504, 3], [403, 1]]) {
    await t.test('report GitHub HTTP ' + code + ' without accepting evidence', () => {
      const result = resolve([dev], undefined, [code, code, code])
      assert.notEqual(result.status, 0)
      assert.equal(calls().length, count)
      assert.match(result.stderr, new RegExp('::error.*GitHub Actions.*run 10.*attempt 2.*HTTP ' + code))
      assert.doesNotMatch(result.stderr, /private response/)
      assert.equal(readFileSync(join(dir, 'output'), 'utf8'), '')
    })
  }
  dev.steps = [receipt('failure', '1', '52')]
  const approved = selected([dev, waiver])
  assert.equal(approved.artifact_ids, '7,53')
  assert.equal(JSON.parse(approved.evidence).failure, '52')
  await t.test('explain how to recover a missing waiver after a retry', () => {
    assert.match(resolve([dev]).stderr, /attempt 1.*[Rr]e-run.*E2E suite \(dev\).*reason/)
  })
  assert.match(resolve([dev, dev, waiver]).stderr, /Expected one effective release job/)
  assert.match(resolve([dev, waiver], 'success cancelled success success').stderr, /prerequisite failed or was cancelled/)
  dev.steps = [receipt('failure', '2', '60')]
  assert.match(resolve([dev, waiver]).stderr, /attempt 2/)
  waiver.name = 'Review failed dev E2E · ' + tag + ' · attempt 2'
  assert.match(resolve([dev, waiver]).stderr, /different E2E failure/)
  go[0].conclusion = 'failure'
  assert.match(resolve([dev, waiver]).stderr, /Release job did not succeed/)
})
