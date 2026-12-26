// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { data, Evaluator, Lexer, Parser } from '@actions/expressions'
import { load } from 'js-yaml'
import { waitForPolicyCompliance } from '../../mdeploy/src/upgrade-runners.ts'
import { resolveRunnerBinary } from '../../mdeploy/stack/runner-binary.ts'
import { renderPolicyScripts } from '../../mdeploy/stack/runner-upgrade.ts'
import { productionRunnerTag } from '../release-environment.mjs'
import { approveFailedTests, subject } from '../release-e2e-override.mjs'
import { selectRelease } from '../release-selection.mjs'

const root = fileURLToPath(new URL('../../../../', import.meta.url))
const workflow = name => load(readFileSync(join(root, '.github/workflows/' + name + '.yml'), 'utf8'))
const build = workflow('mbuild-release')
const deploy = workflow('mdeploy-all')
const e2e = workflow('e2e-cloud').jobs.e2e
const action = load(readFileSync(join(root, '.github/actions/mdeploy/action.yml'), 'utf8'))
const digest = bytes => 'sha256:' + createHash('sha256').update(bytes).digest('hex')
const evaluate = (expression, context) => {
  const raw = expression.trim().replace(/^\$\{\{\s*|\s*\}\}$/g, '').replaceAll('cancelled()', 'false')
  const ast = new Parser(new Lexer(raw).lex().tokens, Object.keys(context), []).parse()
  return new Evaluator(ast, JSON.parse(JSON.stringify(context), data.reviver)).evaluate()
}

test('only approved release deployments can look up the production Runner', t => {
  const { env } = fixture(t)
  const lookups = [build, deploy].flatMap(workflow => Object.values(workflow.jobs).flatMap(job =>
    (job.steps ?? []).filter(step => step.with?.script?.includes('productionRunnerTag')).map(step => ({ job, step }))))
  for (const { job } of lookups) assert.ok(job === deploy.jobs.plan, 'Runner lookup outside the approved release deployment')
  assert.equal(lookups.length, 1)
  const [{ job, step }] = lookups
  assert.equal(job.permissions['id-token'], 'write')
  assert.ok(job.steps.indexOf(step) < job.steps.findIndex(s => s.id === 'release_env'))
  const vars = { PROD_BACKOFFICE_ADMIN_API_URL: env.ADMIN_URL, BACKOFFICE_ADMIN_API_URL: 'https://stage.example.org/api/admin' }
  for (const stage of ['dev', 'prod']) {
    const inputs = { stage, use_production_runner: stage === 'dev', runner_version: stage === 'prod' ? env.RUNNER_VERSION : '' }
    assert.equal(evaluate(job.environment, { inputs }).coerceString(), stage)
    assert.equal(evaluate('!!(' + step.if + ')', { inputs }).coerceString(), 'true')
    const url = evaluate(step.env.ADMIN_URL, { vars, inputs }).coerceString()
    assert.equal(url, stage === 'dev' ? vars.PROD_BACKOFFICE_ADMIN_API_URL : vars.BACKOFFICE_ADMIN_API_URL)
    const missing = stage === 'dev' ? { BACKOFFICE_ADMIN_API_URL: env.ADMIN_URL } : { PROD_BACKOFFICE_ADMIN_API_URL: env.ADMIN_URL }
    assert.equal(evaluate(step.env.ADMIN_URL, { vars: missing, inputs }).coerceString(), '')
    for (const ordinary of [{ stage }, { stage, use_production_runner: false, runner_version: '' }])
      assert.equal(evaluate('!!(' + step.if + ')', { inputs: ordinary }).coerceString(), 'false')
  }
})

test('the automatic Runner selection requires configured dev reviewers', t => {
  const { shell, env, tool, ok } = fixture(t)
  const guard = deploy.jobs.resolve.steps.find(s => s.name === 'Validate release caller and published commit')
  const input = {
    GITHUB_WORKFLOW_REF: env.GITHUB_REPOSITORY + '/.github/workflows/mbuild-release.yml@refs/heads/main',
    GITHUB_REF: 'refs/heads/main', VERSION: env.TAG, RELEASE_SHA: env.SHA, RESOLVED: env.SHA,
    STAGE: 'dev', COMPONENTS: 'api+runner', USE_PRODUCTION_RUNNER: 'true', RUNNER_VERSION: '', E2E_WAIVED: 'false',
  }
  tool('gh', `[[ "$*" == "api repos/$GITHUB_REPOSITORY/environments/dev" ]]
    echo "$REVIEWERS"`)
  assert.notEqual(shell(guard, { ...input, REVIEWERS: '{"protection_rules":[]}' }).status, 0, 'dev reviewers missing')
  ok(shell(guard, { ...input, REVIEWERS: '{"protection_rules":[{"type":"required_reviewers","reviewers":[{}]}]}' }))
})

test('selecting the production Runner rejects unsupported dev stages before the lookup', t => {
  const { shell } = fixture(t)
  const { steps } = deploy.jobs.plan
  const support = steps.find(s => s.name === 'Check component deployment support')
  const inputs = { stage: 'dev', use_production_runner: true, components: 'api+runner', runner_version: '' }
  const ctx = { inputs, steps: { config: { outputs: { kind: 'ecr' } } } }
  assert.equal(evaluate(support.if, ctx).coerceString(), 'true', 'publish-api must check component support on AWS')
  assert.match(shell(support, { COMPONENTS: inputs.components, STAGE: inputs.stage, KIND: 'ecr' }).stdout, /AWS\/SST/)
  assert.ok(steps.indexOf(support) < steps.findIndex(s => s.with?.script?.includes('productionRunnerTag')))
})

test('the approved dev candidate supplies the deployment, E2E and production pins', () => {
  const { plan } = deploy.jobs
  const { steps } = plan
  const buildCandidate = steps.findIndex(s => s.run?.includes('release-candidate.mjs deployment'))
  const lookup = steps.findIndex(s => s.with?.script?.includes('productionRunnerTag'))
  const upload = steps.findIndex(s => s.with?.name?.startsWith('deployment-candidate-'))
  const verifyImages = steps.findIndex(s => s.id === 'release_images')
  const download = steps.findIndex(s => s.with?.pattern === 'ghcr-*')
  assert.ok(lookup >= 0 && download >= 0 && lookup < buildCandidate && download < buildCandidate &&
    buildCandidate < upload && upload < verifyImages, 'dev must pin the approved Runner before checking and applying images')
  const apply = steps.find(s => s.uses === './.github/actions/mdeploy')
  const ghcr = steps.find(s => s.run?.includes('verify-runner.sh'))
  for (const selected of [true, false]) {
    const inputs = { stage: 'dev', use_production_runner: selected, release_sha: 'a'.repeat(40), release_images: '["api"]' }
    const resolved = { sha: inputs.release_sha, version: 'v0.17.4' }
    if (!selected) Object.assign(resolved, { candidate_id: '12', candidate_digest: 'full', registry_digests: 'full-pins' })
    const ctx = { inputs, needs: { resolve: { outputs: resolved } }, steps: selected ? {
      runner: { outputs: { tag: 'v0.17.3' } }, stage: { outputs: { digest: 'api', pins: 'api-pins' } },
      upload: { outputs: { 'artifact-id': '34' } },
    } : {} }
    const value = expr => evaluate(expr, ctx).coerceString()
    for (const index of [download, buildCandidate, upload])
      assert.equal(value(steps[index].if), String(selected))
    if (selected) {
      const stage = steps[buildCandidate].env
      assert.equal(value(stage.RUNNER_VERSION), 'v0.17.3')
      assert.equal(value(stage.SHA), inputs.release_sha)
      assert.equal(value(stage.TAG), resolved.version)
      assert.equal(value(stage.IMAGES), inputs.release_images)
      assert.equal(value(ghcr.env.RUNNER_VERSION), 'v0.17.3')
      assert.equal(value(ghcr.env.PINS), 'api-pins')
    }
    assert.equal(value(plan.outputs.candidate_id), selected ? '34' : '12')
    assert.equal(value(plan.outputs.candidate_digest), selected ? 'api' : 'full')
    for (const expr of [plan.outputs.registry_digests, steps[verifyImages].env.BOXLITE_RELEASE_DIGESTS, apply.with['registry-digests']])
      assert.equal(value(expr), selected ? 'api-pins' : 'full-pins')
    for (const expr of [apply.with['runner-version'], plan.outputs.runner_version, steps.find(s => s.id === 'plan').env.RUNNER_VERSION])
      assert.equal(value(expr), selected ? 'v0.17.3' : '')
  }
  assert.equal(deploy.on.workflow_call.outputs.runner_version.value, '${{ jobs.plan.outputs.runner_version }}')
})

test('publish-api requires a tag and its only producers are service images', () => {
  const inputs = build.on.workflow_dispatch.inputs
  assert.equal(inputs.command.default, 'publish')
  assert.ok(inputs.command.options.includes('publish-api'))
  assert.equal(inputs['api-only'], undefined)
  assert.equal(deploy.on.workflow_dispatch.inputs.runner_version, undefined)
  assert.equal(deploy.on.workflow_dispatch.inputs.use_production_runner, undefined)
  assert.equal(deploy.on.workflow_call.inputs.runner_version.type, 'string')
  assert.throws(() => selectRelease('publish-api', true, ''), /build-only/)
  assert.throws(() => selectRelease('publish-api', false, 'main'), /stable tag/)
  const selection = selectRelease('publish-api', false, '')
  assert.deepEqual(selection.builds, [])
  const ctx = { inputs: { command: 'publish-api', 'build-only': false }, steps: { draft: { outputs: {} } } }
  for (const id of ['artifacts', 'draft', 'retry']) {
    const step = build.jobs.resolve.steps.find(s => s.id === id)
    assert.equal(evaluate(step.if, ctx).coerceString(), String(id === 'artifacts'), id)
  }

  function run(command, failed, verdict = 'success', runnerTag = 'v1.2.3') {
    const selection = selectRelease(command, false, '')
    const enabled = []
    const needs = {}
    const github = { ref: 'refs/heads/main', run_attempt: '1' }
    const inputs = { command, 'build-only': false }
    for (const [id, job] of Object.entries(build.jobs)) {
      if (id === 'report') continue
      const deps = [job.needs ?? []].flat()
      const ready = job.if.includes('cancelled()') || deps.every(key => needs[key].result === 'success')
      const context = { github, inputs, needs }
      const active = ready && evaluate(job.if, context).coerceString() === 'true'
      if (active) enabled.push(id)
      const outputs = {}
      if (id === 'resolve') Object.assign(outputs, selection, { builds: JSON.stringify(selection.builds) })
      if (id === 'dev') Object.assign(outputs, {
        runner_version: command === 'publish-api' ? runnerTag : '',
        deployment_attempt: '1', accepted_attempt: verdict === 'success' ? '1' : '',
        e2e_attempt: '1', e2e_result: verdict, failure_evidence_id: '42',
      })
      needs[id] = { result: active ? (failed === id ? 'failure' : 'success') : 'skipped', outputs }
    }
    return { enabled, needs }
  }
  const api = run('publish-api')
  assert.deepEqual(api.enabled, ['resolve', 'publish', 'dev', 'verify', 'prod'])
  assert.ok(!run('publish-api', '', 'success', '').enabled.includes('prod'))
  for (const id of ['publish', 'dev', 'verify']) {
    const { enabled } = run('publish-api', id)
    assert.ok(!enabled.includes('prod'), id)
    if (id === 'publish') assert.ok(!enabled.includes('dev'))
  }
  const failed = run('publish-api', '', 'failure')
  assert.deepEqual(failed.enabled, ['resolve', 'publish', 'dev', 'request-e2e-override', 'e2e-override', 'verify'])
  const full = run('publish')
  for (const id of ['publish', 'build-runner-binary', 'publish-runner', 'dev', 'prod', 'attach', 'npm', 'pypi', 'finalize'])
    assert.ok(full.enabled.includes(id), 'full release skipped ' + id)
  for (const id of ['build-wheels', 'build-runtime', 'build-c', 'build-node', 'publish-runner'])
    assert.ok(!run('publish', id).enabled.includes('dev'), 'missing producer ' + id)
  for (const [context, scope, tag] of [[api, 'api', 'v1.2.3'], [full, 'api+runner', '']]) {
    assert.equal(evaluate(build.jobs.prod.with.components, context).coerceString(), scope)
    assert.equal(build.jobs.dev.with.allow_e2e_override, true)
    assert.equal(evaluate(build.jobs.dev.with.use_production_runner, context).coerceString(), String(!!tag))
    assert.equal(build.jobs.dev.with.runner_version, undefined)
    assert.equal(evaluate(build.jobs.prod.with.runner_version, context).coerceString(), tag)
  }
})

test('publish-api binds deployment, cloud E2E and acceptance while allowing a later prod retry', t => {
  const { shell } = fixture(t)
  const verify = build.jobs.verify.steps.find(step => step.env?.E2E_ATTEMPT)
  const decide = (deployment, tested, accepted, mode = 'api') => {
    const context = { github: { ref: 'refs/heads/main', run_attempt: '3' }, needs: {
      resolve: { outputs: { mode } }, verify: { result: 'success' },
      dev: { result: 'success', outputs: { runner_version: 'v0.17.3', deployment_attempt: deployment, e2e_attempt: tested,
        accepted_attempt: accepted, e2e_result: 'success' } },
    } }
    const env = Object.fromEntries(Object.entries(verify.env).map(([key, expr]) =>
      [key, evaluate(expr, context).coerceString()]))
    return { verified: shell(verify, env).status === 0, prod: evaluate(build.jobs.prod.if, context).coerceString() }
  }
  assert.deepEqual(decide('2', '2', '2'), { verified: true, prod: 'true' })
  assert.deepEqual(decide('1', '2', '2', 'release'), { verified: true, prod: 'true' })
  for (const artifacts of [['1', '2', '2'], ['', '2', '2'], ['2', '1', '2'], ['2', '2', '1']])
    assert.deepEqual(decide(...artifacts), { verified: false, prod: 'false' }, JSON.stringify(artifacts))
})

test('API review binds the failed dev deployment and allows only a matching prod retry', t => {
  const { shell } = fixture(t)
  const { verify, prod } = build.jobs
  const github = { ref: 'refs/heads/main', run_attempt: '2' }
  const outputs = { runner_version: 'v0.17.3', deployment_attempt: '2', e2e_attempt: '2',
    e2e_result: 'failure', failure_evidence_id: '42', accepted_attempt: '' }
  const review = { result: 'success', outputs: { attempt: '2' } }
  const needs = {
    resolve: { outputs: { mode: 'api' } }, dev: { result: 'success', outputs }, verify: { result: 'success' },
    'request-e2e-override': { result: 'success' }, 'e2e-override': review,
  }
  const value = expr => evaluate(expr, { github, needs }).coerceString()
  const request = () => value(build.jobs['request-e2e-override'].if)
  const check = () => {
    const step = verify.steps[0]
    const env = Object.fromEntries(Object.entries(step.env).map(([key, expr]) => [key, value(expr)]))
    return [shell(step, env).status === 0, value(prod.if)]
  }
  assert.equal(request(), 'true')
  assert.deepEqual(check(), [true, 'true'])
  assert.equal(value(prod.with.e2e_waived), 'true')
  assert.equal(value(prod.with.accepted_attempt), '2')
  assert.equal(value(prod.with.components), 'api')
  outputs.deployment_attempt = '1'
  assert.equal(request(), 'false')
  assert.deepEqual(check(), [false, 'false'])
  outputs.deployment_attempt = '2'
  github.run_attempt = '3'
  assert.equal(request(), 'false')
  assert.deepEqual(check(), [true, 'true'])
  review.outputs.attempt = '1'
  assert.deepEqual(check(), [false, 'false'])
  review.outputs.attempt = '2'
  for (const result of ['failure', 'cancelled', 'skipped']) {
    review.result = result
    assert.deepEqual(check(), [false, 'false'])
  }
})

test('production lookup accepts only an authenticated HTTPS response for one stable production version', async () => {
  const url = 'https://example.org/api/admin/'
  const token = async audience => {
    assert.equal(audience, 'urn:boxlite:backoffice:prod:runner-version')
    return 'fixture'
  }
  const request = (value, status = 200) => async (endpoint, init) => {
    assert.equal(endpoint, url + 'v1/release/runner-version')
    assert.equal(init.method, 'GET')
    assert.equal(init.redirect, 'error')
    assert.equal(init.headers.Authorization, 'Bearer fixture')
    assert.ok(init.signal instanceof AbortSignal)
    return Response.json(value, { status })
  }
  const body = { stage: 'prod', runnerVersion: '0.17.3' }
  assert.equal(await productionRunnerTag(url, token, request(body)), 'v0.17.3')
  for (const bad of [null, '', 'v0.17.3', '1.02.3', '1.2.3-dev', '1.2.3\nTAG=x', ['1.2.3']])
    await assert.rejects(productionRunnerTag(url, token, request({ ...body, runnerVersion: bad })), /stable/)
  await assert.rejects(productionRunnerTag(url, token, request({ ...body, stage: 'dev' })), /stable/)
  for (const status of [302, 403, 409, 503])
    await assert.rejects(productionRunnerTag(url, token, request(body, status)), new RegExp('HTTP ' + status))
  for (const bad of [undefined, 'http://example.org/api/admin', url + '?query', 'https://prefix@example.org/api/admin'])
    await assert.rejects(productionRunnerTag(bad, () => assert.fail('requested a token'), request(body)), /HTTPS/)
  await assert.rejects(productionRunnerTag(url, async () => '', request(body)), /token/)
})

function fixture(t) {
  const cwd = mkdtempSync(join(tmpdir(), 'publish-api-'))
  t.after(() => rmSync(cwd, { recursive: true, force: true }))
  const write = (file, value) => writeFileSync(join(cwd, file), JSON.stringify(value))
  const read = file => JSON.parse(readFileSync(join(cwd, file), 'utf8'))
  const tool = (name, body) => writeFileSync(join(cwd, name), '#!/bin/bash\nset -eu\n' + body, { mode: 0o755 })
  const env = {
    ...process.env, PATH: cwd + ':' + process.env.PATH, GITHUB_REPOSITORY: 'boxlite-ai/boxlite',
    GITHUB_WORKSPACE: root, RUNNER_TEMP: cwd, GITHUB_RUN_ID: '42', GITHUB_RUN_ATTEMPT: '2',
    GITHUB_OUTPUT: join(cwd, 'outputs'), GITHUB_ENV: join(cwd, 'env'), GITHUB_STEP_SUMMARY: join(cwd, 'summary'),
    GITHUB_ACTOR: 'fixture', GH_TOKEN: 'fixture', ADMIN_URL: 'https://example.org/api/admin',
    TAG: 'v0.17.4', SHA: 'a'.repeat(40), RUNNER_VERSION: 'v0.17.3', RUNNER_SHA: 'b'.repeat(40),
    IMAGES: '["api","proxy"]', RELEASE_ASSET_DIR: join(cwd, 'candidate'),
  }
  const run = (executable, args, extra) => {
    writeFileSync(env.GITHUB_OUTPUT, '')
    return spawnSync(executable, args, { cwd, encoding: 'utf8', env: { ...env, ...extra }, timeout: 20_000 })
  }
  const shell = (step, extra) => run('bash', ['-e', '-c', step.run], extra)
  const script = (step, extra) => run(process.execPath, ['--input-type=commonjs', '-e', `
    const core = {
      setOutput: (name, value) => console.log(name + '=' + value),
      getIDToken: async () => 'fixture',
    }
    global.fetch = async () => Response.json({ stage: 'prod', runnerVersion: process.env.LIVE_VERSION || '0.17.3' })
    ;(async () => { ${step.with.script} })()
  `], extra)
  const candidate = (command, extra) =>
    run(process.execPath, [join(root, 'apps/infra/scripts/release-candidate.mjs'), command], extra)
  const ok = result => {
    assert.equal(result.status, 0, result.stderr || result.stdout)
    return result.stdout.trim()
  }
  return { cwd, env, read, write, tool, run, shell, script, candidate, ok }
}

test('publish-api preserves an existing tagged image while full publication requests replacement', t => {
  const { cwd, shell, env, tool, ok } = fixture(t)
  const step = build.jobs.publish.steps.find(step => step.id === 'built')
  tool('npm', 'printf "%s\\n" "$@"')
  for (const mode of ['api', 'release']) {
    const args = ok(shell(step, { GITHUB_WORKSPACE: cwd, MODE: mode, GHCR_REPOSITORY: env.GITHUB_REPOSITORY, ARTIFACT: 'api' })).split('\n')
    assert.equal(args.includes('--replace'), mode === 'release')
    assert.equal(args[args.indexOf('--tag') + 1], env.SHA)
    assert.equal(args[args.indexOf('--version') + 1], env.TAG)
  }
})

test('independent Runner pins require the caller to select that release explicitly', t => {
  const { shell, env, tool, ok } = fixture(t)
  const step = deploy.jobs.resolve.steps.find(step => step.id === 'pins')
  const runner = { manifest: digest('manifest'), archive: digest('archive'), tag: env.RUNNER_VERSION, sha: env.RUNNER_SHA }
  const input = {
    PINS: JSON.stringify({ tag: env.TAG, sha: env.SHA, images: { api: digest('api') }, runner }),
    CANDIDATE_ID: '77', CANDIDATE_DIGEST: digest('candidate'), RELEASE_CALLER: env.SHA,
  }
  ok(shell(step, input))
  assert.notEqual(shell(step, { ...input, RUNNER_VERSION: env.TAG }).status, 0)
  tool('gh', `if [[ "$2" == view ]]; then echo '{"isDraft":false}'; else printf '%s' "$PINS" > "$RUNNER_TEMP/release-candidate.json"; fi`)
  assert.notEqual(shell(step, { ...input, RUNNER_VERSION: '', RELEASE_CALLER: '' }).status, 0)
})

test('release-only inputs reject manual or commit callers and never invoke either build leg', t => {
  const { shell, env, tool, ok } = fixture(t)
  const guard = deploy.jobs.resolve.steps.find(step => step.name === 'Validate release caller and published commit')
  tool('gh', `echo '{"protection_rules":[{"type":"required_reviewers","reviewers":[{}]}]}'`)
  const base = {
    GITHUB_WORKFLOW_REF: env.GITHUB_REPOSITORY + '/.github/workflows/mbuild-release.yml@refs/heads/main',
    GITHUB_REF: 'refs/heads/main', VERSION: env.TAG, RELEASE_SHA: env.SHA, RESOLVED: env.SHA,
    ALLOW_E2E_OVERRIDE: 'false', E2E_WAIVED: 'false',
    STAGE: 'dev', COMPONENTS: 'api+runner',
  }
  const plan = deploy.jobs.plan.steps.find(step => step.id === 'plan')
  for (const [stage, components] of [['dev', 'api+runner'], ['prod', 'api']]) {
    const input = { ...base, STAGE: stage, COMPONENTS: components,
      USE_PRODUCTION_RUNNER: String(stage === 'dev'), RUNNER_VERSION: stage === 'dev' ? '' : env.RUNNER_VERSION }
    ok(shell(guard, input))
    ok(shell(guard, { ...input, ALLOW_E2E_OVERRIDE: String(stage === 'dev'), E2E_WAIVED: String(stage === 'prod') }))
    ok(shell(plan, { ...input, RUNNER_VERSION: env.RUNNER_VERSION, LINE: 'release', IMAGE_TAG: env.TAG + '-' + env.SHA }))
    assert.equal(readFileSync(env.GITHUB_OUTPUT, 'utf8'), 'api=release-import\nrunner=skip\n')
  }
  for (const changes of [
    { VERSION: '' }, { RELEASE_SHA: env.RUNNER_SHA }, { RUNNER_VERSION: env.RUNNER_VERSION },
    { STAGE: 'prod' }, { COMPONENTS: 'api' }, { E2E_WAIVED: 'true' },
    { GITHUB_REF: 'refs/heads/test' }, { GITHUB_WORKFLOW_REF: base.GITHUB_WORKFLOW_REF.replace('mbuild-release', 'mdeploy-all') },
  ]) assert.notEqual(shell(guard, { ...base, USE_PRODUCTION_RUNNER: 'true', RUNNER_VERSION: '', ...changes }).status, 0, JSON.stringify(changes))
  for (const changes of [
    { RUNNER_VERSION: env.RUNNER_SHA }, { RUNNER_VERSION: 'v1.02.3' }, { RUNNER_VERSION: 'v0.17.3-beta' },
    { COMPONENTS: 'api+runner' }, { STAGE: 'dev', COMPONENTS: 'api+runner' }, { ALLOW_E2E_OVERRIDE: 'true' },
  ]) assert.notEqual(shell(guard, { ...base, STAGE: 'prod', COMPONENTS: 'api', ...changes }).status, 0, JSON.stringify(changes))
})

test('published Runner selection binds old clients to a new API without rebuilding or accepting other bytes', t => {
  const { cwd, env, write, read, tool, run, shell, script, candidate, ok } = fixture(t)
  const clients = [
    'boxlite-cli-v0.17.3-x86_64-unknown-linux-gnu.tar.gz', 'boxlite-c-v0.17.3-linux-x64-gnu.tar.gz',
    'boxlite-0.17.3-cp312-cp312-manylinux_2_28_x86_64.whl', 'boxlite-ai-boxlite-0.17.3.tgz',
    'boxlite-ai-boxlite-linux-x64-gnu-0.17.3.tgz',
  ]
  const runnerArchive = 'boxlite-runner-v0.17.3-linux-amd64.tar.gz'
  const pins = { manifest: digest('manifest'), archive: digest(runnerArchive) }
  const names = [...clients, runnerArchive]
  const record = {
    tag: env.RUNNER_VERSION, sha: env.RUNNER_SHA, runner: pins,
    assets: Object.fromEntries(names.map(name => [name, { digest: digest(name) }])),
  }
  const assets = [...names, 'release-candidate.json'].map((name, index) => ({
    id: index + 1, name, size: 10, state: 'uploaded', digest: digest(index === names.length ? JSON.stringify(record) : name),
  }))
  write('assets', [assets])
  write('published', record)
  write('release', { id: 8, tag_name: record.tag, draft: false, prerelease: false })
  tool('gh', `case "$*" in
    *releases/tags/v0.17.3) cat release ;;
    *releases/8/assets*) cat assets ;;
    *releases/assets/7) cat published ;;
    *commits/refs%2Ftags%2Fv0.17.3' --jq .sha') echo "$RUNNER_SHA" ;;
    *commits/refs%2Ftags%2Fv0.17.3) printf '{"sha":"%s"}' "$RUNNER_SHA" ;;
    *commits/refs%2Ftags%2Fv0.17.4*) printf '{"sha":"%s"}' "$SHA" ;;
    *actions/runs/42/artifacts*) cat index ;;
    'release download v0.17.3 --repo boxlite-ai/boxlite '*)
      shift 5
      while [[ "$1" == --pattern ]]; do
        printf '%s%s' "$2" "\${CORRUPT:-}" > "$RELEASE_ASSET_DIR/$2"
        shift 2
      done ;;
    'run download 42 '*) mkdir -p "\${@: -1}"; cp acceptance.json "\${@: -1}/" ;;
    *) echo "Unexpected gh call $*" >&2; exit 2 ;;
  esac`)
  const index = []
  for (const name of ['api', 'proxy']) {
    const group = 'ghcr-' + name
    mkdirSync(join(cwd, 'staged', group), { recursive: true })
    index.push({ name: group, id: index.length + 1, expired: false })
    write('staged/' + group + '/producer.json', { sha: env.SHA, run: 42, attempt: 1 })
    write('staged/' + group + '/image.json', [{ artifact: name, digest: digest(name) }])
  }
  write('index', [{ artifacts: index }])
  const approval = deploy.jobs.plan.steps.find(step => step.with?.script?.includes('productionRunnerTag'))
  const dev = { STAGE: 'dev', RUNNER_VERSION: '', PINS: '' }
  assert.match(script(approval, { ...dev, ADMIN_URL: '' }).stderr, /HTTPS/, 'missing dev environment configuration')
  assert.match(ok(script(approval, { ...dev, LIVE_VERSION: '0.17.4' })), /tag=v0\.17\.4/)
  const version = ok(script(approval, dev)).split('=')[1]
  assert.equal(version, record.tag)
  const fingerprint = ok(candidate('deployment', { RUNNER_VERSION: version }))
  const deployed = read('candidate/release-candidate.json')
  const selected = deployed.runner
  assert.deepEqual(selected, { ...pins, tag: version, sha: env.RUNNER_SHA,
    clients: Object.fromEntries(clients.map(key => [key, digest(key)])) })
  const preflight = (extra = {}) => candidate('deployment', {
    RUNNER_VERSION: version, RELEASE_ASSET_DIR: join(mkdtempSync(join(cwd, 'check-')), 'candidate'), ...extra,
  })
  assert.match(preflight({ RUNNER_SHA: env.SHA }).stderr, /tag moved/)
  for (const flag of ['draft', 'prerelease']) {
    write('release', { id: 8, tag_name: record.tag, draft: false, prerelease: false, [flag]: true })
    assert.match(preflight().stderr, /published stable/)
  }
  write('release', { id: 8, tag_name: record.tag, draft: false, prerelease: false })
  for (const missing of assets) {
    write('assets', [assets.filter(asset => asset !== missing)])
    assert.match(preflight().stderr, /Missing or incomplete/, missing.name)
  }
  for (const invalid of [{ size: 0 }, { size: '1' }, { state: 'new' }, { digest: [assets[0].digest] }]) {
    write('assets', [[{ ...assets[0], ...invalid }, ...assets.slice(1)]])
    assert.match(preflight().stderr, /Missing or incomplete/)
  }
  write('assets', [[{ ...assets[0], digest: digest('other') }, ...assets.slice(1)]])
  assert.match(preflight().stderr, /digest mismatch/)
  write('assets', [assets])
  const registry = { tag: env.TAG, sha: env.SHA, runner: selected, images: { api: digest('api'), proxy: digest('proxy') } }
  for (const key of Object.keys(registry)) assert.deepEqual(deployed[key], registry[key])
  const PINS = JSON.stringify(registry)
  ok(script(approval, { STAGE: 'prod', PINS }))
  assert.match(script(approval, { STAGE: 'prod', PINS, LIVE_VERSION: '0.17.4' }).stderr, /changed since dev/)
  const replaced = { ...registry, runner: { ...selected, archive: digest('replaced') } }
  assert.notEqual(script(approval, { STAGE: 'prod', PINS: JSON.stringify(replaced) }).status, 0)

  const clientsStep = e2e.steps.find(step => step.id === 'clients')
  assert.notEqual(shell(clientsStep, { DEPLOYMENT_ATTEMPT: '1' }).status, 0, 'E2E-only retry against shared dev')
  ok(shell(clientsStep, { DEPLOYMENT_ATTEMPT: '2' }))
  const outputs = Object.fromEntries(readFileSync(env.GITHUB_OUTPUT, 'utf8').trim().split('\n').map(row => row.split('=')))
  assert.deepEqual(outputs, { tag: record.tag, sha: record.sha })
  const sdk = e2e.steps.find(step => step.id === 'release_commit')
  const ctx = { steps: { clients: { outputs } }, inputs: { tag: env.TAG, release_sha: env.SHA } }
  const sdkEnv = { DEPLOYMENT_ATTEMPT: '2', RELEASE_TAG: evaluate(sdk.env.RELEASE_TAG, ctx).coerceString(),
    RELEASE_SHA: evaluate(sdk.env.RELEASE_SHA, ctx).coerceString() }
  ok(shell(sdk, sdkEnv))
  assert.equal(readFileSync(env.GITHUB_OUTPUT, 'utf8'), 'sha=' + record.sha + '\n')
  const staging = { CANDIDATE_DIGEST: fingerprint }
  assert.match(candidate('clients', { ...staging, CORRUPT: '!' }).stderr, /differ from preflight/)
  ok(candidate('clients', staging))
  assert.deepEqual(read('candidate/tested-clients.json'), selected.clients)
  const installer = 'scripts/ci/install-e2e-release.sh'
  mkdirSync(join(cwd, 'scripts/ci'), { recursive: true })
  copyFileSync(join(root, installer), join(cwd, installer))
  ok(run('bash', [installer, 'validate'], { RELEASE_TAG: env.TAG }))
  assert.notEqual(run('bash', [installer, 'validate'], { RELEASE_TAG: record.tag }).status, 0)
  tool('tar', 'echo "$*" >> unpack')
  ok(run('bash', [installer, 'c'], { RELEASE_TAG: env.TAG }))
  assert.ok(readFileSync(join(cwd, 'unpack'), 'utf8').includes(clients[1]))

  const writer = e2e.steps.find(step => step.name === 'Record the deployed pins and tested client hashes')
  ok(shell(writer, { DECISION: 'passed', CANDIDATE: '77', DIGEST: fingerprint, RELEASE_TAG: env.TAG }))
  const accepted = read('acceptance.json')
  const guard = deploy.jobs.plan.steps.find(step => step.name === 'Verify dev acceptance for the production candidate')
  const acceptedEnv = { PINS, E2E_WAIVED: 'false', CANDIDATE: '77', ACCEPTED_ATTEMPT: '2', DIGEST: fingerprint }
  ok(shell(guard, acceptedEnv))
  for (const change of [{ clients: {} }, { images: {} }, { runner: pins }, { tag: record.tag }, { status: 'waived' }]) {
    write('acceptance.json', { ...accepted, ...change })
    assert.notEqual(shell(guard, acceptedEnv).status, 0, JSON.stringify(change))
  }

  ok(shell(writer, { DECISION: 'failed', CANDIDATE: '77', DIGEST: fingerprint, RELEASE_TAG: env.TAG }))
  const failed = read('acceptance.json')
  const request = { ...env, ...acceptedEnv, E2E_ATTEMPT: '2', EVIDENCE_ID: '99' }
  const history = { environment: 'E', reviewers: [{ type: 'User', reviewer: { node_id: 'U' } }],
    reviews: [{ id: 'R', state: 'APPROVED', comment: 'known flaky assertion', user: { id: 'U', login: 'operator' } }] }
  const binding = { subject: subject(request), environment: 'E', reviewIds: [] }
  const approve = evidence => approveFailedTests(evidence, history, request, binding)
  const waived = approve(failed)
  assert.equal(waived.status, 'waived')
  const changed = { ...failed.clients, [clients[0]]: digest('changed') }
  assert.throws(() => approve({ ...failed, clients: changed }))
  assert.throws(() => approve({ ...failed, runner: { ...failed.runner, tag: env.TAG } }))
  const retry = { ...acceptedEnv, E2E_WAIVED: 'true', GITHUB_RUN_ATTEMPT: '3' }
  for (const job of [deploy.jobs.resolve, deploy.jobs.plan]) {
    const check = job.steps.find(step => step.name === guard.name)
    write('acceptance.json', waived)
    ok(shell(check, retry))
    assert.notEqual(shell(check, acceptedEnv).status, 0)
    for (const change of [{ clients: changed }, { images: {} }, { runner: pins }, { attempt: 1 },
      { approval: {} }, { approval: { ...waived.approval, reason: '' } }, { status: 'passed' }]) {
      write('acceptance.json', { ...waived, ...change })
      assert.notEqual(shell(check, retry).status, 0, JSON.stringify(change))
    }
  }
})

test('the API image keeps its tag while the deployment script and OS Config check the selected Runner bytes', t => {
  const { env, shell, ok } = fixture(t)
  const address = action.runs.steps.find(step => step.name === 'Address what this deploy installs')
  const caller = deploy.jobs.plan.steps.find(step => step.uses === './.github/actions/mdeploy')
  const version = evaluate(caller.with['runner-version'], { inputs: { runner_version: '' },
    steps: { runner: { outputs: { tag: env.RUNNER_VERSION } } } }).coerceString()
  const inputs = { version: env.TAG, 'runner-version': version }
  const runner = { tag: env.RUNNER_VERSION, sha: env.RUNNER_SHA, manifest: digest('manifest'), archive: digest('archive') }
  const manifest = { tag: env.TAG, sha: env.SHA, runner }
  const image = env.TAG + '-' + env.SHA
  for (const components of ['api', 'api+runner']) {
    writeFileSync(env.GITHUB_ENV, '')
    ok(shell(address, {
      COMPONENTS: components, VERSION: evaluate(address.env.VERSION, { inputs }).coerceString(),
      IMAGE_TAG: image, RELEASE_PINS: JSON.stringify(manifest),
    }))
    const environment = Object.fromEntries(readFileSync(env.GITHUB_ENV, 'utf8').trim().split('\n').map(row => row.split('=')))
    assert.equal(environment.BOXLITE_IMAGE_TAG, image)
    if (components === 'api') {
      assert.equal(environment.VERSION, undefined)
      assert.equal(environment.RUNNER_ARTIFACT_SOURCE, undefined)
      continue
    }
    const resolve = overrides => resolveRunnerBinary({ configRoot: root, environment: { ...environment, ...overrides } })
    const binary = resolve()
    assert.equal(binary.version, '0.17.3')
    assert.equal(binary.release.pins.sha, env.RUNNER_SHA)
    assert.throws(() => resolve({ VERSION: env.TAG }), /Invalid release candidate pins/)
    assert.throws(() => resolve({ BOXLITE_RELEASE_DIGESTS: JSON.stringify({ ...manifest, runner: { ...runner, sha: '' } }) }), /Invalid/)
    const scripts = renderPolicyScripts({ binary, identity: binary.identity, port: 3003, requireServingVersion: true })
    const check = ({ revision = 'a', reported = 'a', validate = scripts.validate, age = 10, failedHost } = {}) => {
      const exec = {
        validate: { interpreter: 'NONE', script: validate },
        enforce: { interpreter: 'NONE', script: scripts.enforce },
      }
      const policy = { revisionId: revision, osPolicies: [{ id: 'runner-enrolled-binary', mode: 'ENFORCEMENT',
        resourceGroups: [{ resources: [{ id: 'swap-binary', exec }] }] }] }
      return waitForPolicyCompliance({
        targets: ['first', 'second'], identity: binary.identity, project: 'project', zone: 'zone', revision: 'a',
        assignment: 'fleet', osPolicies: 'binary', release: binary.release, deadlineSeconds: 30, log() {}, sleep() {},
        run(command, args) {
          assert.equal(command, 'gcloud')
          assert.equal(args[3], 'describe')
          const state = args.includes('--instance=' + failedHost) ? 'NON_COMPLIANT' : 'COMPLIANT'
          const report = { osPolicyAssignment: '/fleet@' + reported, updateTime: new Date(Date.now() - age).toISOString(),
            osPolicyCompliances: [{ osPolicyId: 'runner-enrolled-binary', complianceState: state }] }
          return { ok: true, stdout: JSON.stringify(args[2] === 'os-policy-assignments' ? policy : report) }
        },
      })
    }
    assert.equal(check(), 0)
    for (const field of ['manifest', 'archive', 'sha', 'tag']) {
      const validate = scripts.validate.replaceAll(runner[field], digest('replaced'))
      assert.throws(() => check({ validate }), /does not verify/, field)
    }
    assert.throws(() => check({ revision: 'b' }), /does not verify/)
    for (const change of [{ reported: 'old' }, { age: 91 * 60_000 }, { age: -60_000 }, { failedHost: 'second' }])
      assert.throws(() => check(change), /did not report compliant/)
  }
})

function checkReleaseBatch({ enrolled = true, startup = false, change = script => script, report, sleep = () => {} } = {}) {
  const runner = { tag: 'v1.2.3', sha: 'b'.repeat(40), manifest: digest('manifest'), archive: digest('archive') }
  const binary = resolveRunnerBinary({ configRoot: root,
    environment: { VERSION: runner.tag, BOXLITE_RELEASE_DIGESTS: JSON.stringify({ runner }) } })
  const scripts = renderPolicyScripts({ binary, identity: binary.identity, port: 3003,
    requireServingVersion: enrolled, waitForStartup: startup })
  const id = enrolled ? 'runner-enrolled-binary' : 'runner-binary'
  const validate = { interpreter: 'NONE', script: change(scripts.validate) }
  const resource = { id: 'swap-binary', exec: { validate, enforce: { interpreter: 'NONE', script: scripts.enforce } } }
  const policy = { revisionId: 'r1', osPolicies: [{ id, mode: 'ENFORCEMENT', resourceGroups: [{ resources: [resource] }] }] }
  return waitForPolicyCompliance({
    targets: ['first', 'second'], project: 'project', zone: 'zone', revision: 'r1',
    assignment: 'fleet', identity: binary.identity, release: binary.release, osPolicies: 'binary',
    deadlineSeconds: 60, sleep, log() {},
    run(command, args) {
      if (args[2] === 'os-policy-assignments') return { ok: true, stdout: JSON.stringify(policy) }
      const host = args.find(arg => arg.startsWith('--instance=')).split('=')[1]
      const { time = Date.now(), state = 'COMPLIANT' } = report?.(host) ?? {}
      return { ok: true, stdout: JSON.stringify({ osPolicyAssignment: '/fleet@r1', updateTime: new Date(time).toISOString(),
        osPolicyCompliances: [{ osPolicyId: id, complianceState: state }] }) }
    },
  })
}

for (const enrolled of [true, false]) {
  test('only known validators that compare the serving executable can certify a release, enrolled=' + enrolled, () => {
    for (const startup of [false, true]) assert.equal(checkReleaseBatch({ enrolled, startup }), 0)
    for (const change of [
      script => script.replace('  read_serving_executable\n  if [[', '  binary_sha="$installed_binary_hash"\n  if [['),
      script => script.replace('executable="/proc/$pid/exe"', 'executable="/usr/local/bin/boxlite-runner"'),
      script => 'exit 100\n' + script,
    ]) assert.throws(() => checkReleaseBatch({ enrolled, change }), /does not verify/)
  })
}

test('a peer cannot finish a batch with an expired report from the first host', t => {
  let now = Date.now()
  const first = now - (90 * 60 - 15) * 1000
  t.mock.method(Date, 'now', () => now)
  let waiting = true
  assert.throws(() => checkReleaseBatch({
    report: host => host === 'first' ? { time: first } : { state: waiting ? 'UNKNOWN' : 'COMPLIANT' },
    sleep(seconds) { now += seconds * 1000; waiting = false },
  }), /first.*compliant|stale|expired/i)
})

test('release compliance measures every report at the same decision time', t => {
  let now = Date.now()
  t.mock.method(Date, 'now', () => now)
  const first = now - 90 * 60_000
  assert.equal(checkReleaseBatch({ report: () => ({ time: first }) }), 0)
  assert.throws(() => checkReleaseBatch({ report(host) {
    if (host === 'first') return { time: first }
    now += 1
  } }), /first.*compliant|stale|expired/i)
})

test('GHCR checks reject a missing image, a moved tag or the wrong Runner layer before the environment callback', t => {
  const { cwd, env, shell, ok, tool } = fixture(t)
  const steps = deploy.jobs.plan.steps
  const verify = steps.find(step => step.name === 'Verify both release tags in GHCR before preparing the stage')
  assert.ok(steps.indexOf(verify) < steps.findIndex(step => step.id === 'release_env'))
  const runner = { tag: env.RUNNER_VERSION, sha: env.RUNNER_SHA, manifest: digest('manifest'), archive: digest('runner') }
  const images = { api: digest('api'), proxy: digest('proxy') }
  const PINS = JSON.stringify({ tag: env.TAG, sha: env.SHA, runner, images })
  const imageTag = env.TAG + '-' + env.SHA
  mkdirSync(join(cwd, '.github/actions/release-build-cache'), { recursive: true })
  for (const path of ['verify-runner.sh', 'runner-manifest.jq']) {
    const name = '.github/actions/release-build-cache/' + path
    copyFileSync(join(root, name), join(cwd, name))
  }
  tool('oras', `case "$1" in
    login) read -r secret || [[ "$secret" == fixture ]] ;;
    resolve)
      case "$4" in
        "ghcr.io/$GITHUB_REPOSITORY/runner:$RUNNER_VERSION-$RUNNER_SHA") echo "$MANIFEST" ;;
        "ghcr.io/$GITHUB_REPOSITORY/api:$TAG-$SHA") echo "$API" ;;
        "ghcr.io/$GITHUB_REPOSITORY/proxy:$TAG-$SHA") [[ -n "$PROXY" ]] || exit 1; echo "$PROXY" ;;
        *) exit 3 ;;
      esac ;;
    manifest) jq -nc --arg tag "$RUNNER_VERSION" --arg sha "$RUNNER_SHA" --arg archive "$ARCHIVE" '
      {artifactType:"application/vnd.boxlite.runner.v1",
       annotations:{"org.opencontainers.image.version":$tag,"org.opencontainers.image.revision":$sha},
       layers:[{mediaType:"application/gzip",digest:$archive}]}' ;;
    blob) printf '%s' "$BYTES" ;;
    *) exit 4 ;;
  esac`)
  const check = changed => shell(verify, {
    PINS, IMAGE_TAG: imageTag, MANIFEST: runner.manifest, ARCHIVE: runner.archive,
    API: images.api, PROXY: images.proxy, BYTES: 'runner', ...changed,
  })
  ok(check({}))
  for (const change of [{ PROXY: '' }, { API: images.proxy }, { MANIFEST: images.api }, { ARCHIVE: images.api }, { BYTES: 'new' }])
    assert.notEqual(check(change).status, 0, JSON.stringify(change))
})

test('the image matrix uses the selected declaration and skips Runner even when declared', t => {
  const { shell, env, tool, ok } = fixture(t)
  const declare = build.jobs.resolve.steps.find(step => step.id === 'artifacts')
  tool('git', `[[ "$*" == "show $SHA:apps/infra/mstage.env.json" ]]
    printf '%s' "$CONFIG"`)
  const read = artifacts => shell(declare, { MODE: 'api', CONFIG: JSON.stringify({ artifacts }) })
  ok(read({ api: {}, runner: {}, 'otel-collector': {}, 'registry-proxy': {}, proxy: {}, 'secret-server': {} }))
  assert.deepEqual(JSON.parse(readFileSync(env.GITHUB_OUTPUT, 'utf8').slice(6)),
    ['api', 'otel-collector', 'proxy', 'registry-proxy', 'secret-server'])
  assert.notEqual(read({ runner: {}, proxy: {} }).status, 0)
})
