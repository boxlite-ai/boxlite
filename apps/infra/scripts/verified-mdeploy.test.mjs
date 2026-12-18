// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { load } from 'js-yaml'
import { resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import test from 'node:test'
import { captureInputs, originalInputs } from './apply-record.mjs'
import { verifiedDeploy } from './verified-mdeploy.mjs'

// A second invocation of this fixture can point to a historical checkout.
const infra = process.env.MDEPLOY_TEST_INFRA || fileURLToPath(new URL('../', import.meta.url))
const source = path => import(pathToFileURL(resolve(infra, path)).href)
const { run } = await source('mdeploy/src/run.ts')
const { gcpTarget } = await source('mdeploy/src/pulumi.ts')
const { fetchStageEnvironment } = await source('mdeploy/src/env.ts')
const { loadConfig } = await source('mstage/src/config/load.ts')
const { readEnvironment } = await source('mstage/src/environment/store.ts')
const { compareDigest, digestOfGroup } = await source('mstage/src/environment/digest.ts')
const { valuesOfGroup } = await source('mstage/src/environment/select-group.ts')
const { seal } = await source('mstage/src/environment/backend.ts')
const environment = { MSTAGE_CONFIG: resolve(infra, '.mstage.config.example.json') }
const config = loadConfig({ cwd: infra, environment })
const key = Buffer.alloc(32, 3)

test('the workflow entry point loads the deployment tools from the candidate checkout', () => {
  const adapter = fileURLToPath(new URL('./verified-mdeploy.mjs', import.meta.url))
  const help = execFileSync(resolve(infra, 'node_modules/.bin/tsx'), ['--conditions=development', adapter, '--help'],
    { cwd: infra, encoding: 'utf8' })
  assert.match(help, /usage: npm run mdeploy -- --stage/)
})

for (const components of ['api', 'runner']) {
  test('GCP plan admits ' + components + ' only if the candidate mdeploy accepts that scope', async () => {
    const { jobs } = load(readFileSync(new URL('../../../.github/workflows/mdeploy-all.yml', import.meta.url), 'utf8'))
    const gate = jobs.plan.steps.find(step => step.name === 'Check component deployment support')
    const enabled = new Function('inputs', 'steps', 'return ' + gate.if)({ components }, { config: { outputs: { kind: 'artifact-registry' } } })
    // Compare the workflow decision with the actual deployment parser, with login disabled.
    for (const apply of [true, false]) {
      const accepted = new Error('parsed')
      const parseError = await run({ argv: ['--stage', 'dev2', '--components', components, apply ? '--confirm' : '--diff'],
        cwd: infra, environment, checkLogin: () => { throw accepted } }).catch(error => error)
      if (parseError !== accepted) assert.match(parseError.message, /Unknown option --components/)
      const admission = enabled ? spawnSync('bash', ['-c', gate.run], { cwd: infra, encoding: 'utf8',
        env: { ...process.env, ...environment, STAGE: 'dev2', KIND: 'artifact-registry', COMPONENTS: components,
          APPLY: String(apply), CONFIRMED: 'true', GITHUB_WORKSPACE: fileURLToPath(new URL('../../../', import.meta.url)) } }) : { status: 0, stderr: '' }
      assert.equal(admission.status === 0, parseError === accepted, components + ': ' + parseError.message + ' / ' + admission.stderr)
      if (parseError !== accepted) assert.match(admission.stderr, /Unknown option --components/)
    }
  })
}

function snapshot(version, corrupt) {
  const values = Object.fromEntries(Object.values(config.envSelectGroup).flat().map(k => [k, version]))
  values.STACK_DOMAIN = '' // DNS preflight has no domain to look up in this simulation.
  const { group, key: digestKey } = config.envDigest
  values[digestKey] = corrupt ? 'bad' : digestOfGroup({
    values: valuesOfGroup({ group, groups: config.envSelectGroup, values, where: 'fixture' }), digestKey,
  })
  values.UNSELECTED = 'excluded'
  return seal(JSON.stringify(values), key, 'fixture')
}

// Capture the exact deployment arguments before executing the selected checkout's parser and engine adapter.
function workflowArgs(intent) {
  const action = load(readFileSync(new URL('../../../.github/actions/mdeploy/action.yml', import.meta.url), 'utf8'))
  const apply = action.runs.steps.find(step => step.id === 'apply')
  const inputs = { stage: 'dev2', apply: intent === 'up', confirm: true }
  const script = apply.run.replace(/\$\{\{ inputs\.(\w+) \}\}/g, (_, key) => String(inputs[key]))
  const cwd = mkdtempSync(resolve(tmpdir(), 'mdeploy-workflow-'))
  try {
    mkdirSync(resolve(cwd, 'node_modules/.bin'), { recursive: true })
    writeFileSync(resolve(cwd, 'node_modules/.bin/tsx'), '#!/bin/sh\nshift 2\nprintf "%s\\n" "$@"\n', { mode: 0o755 })
    return execFileSync('bash', ['-c', script], { cwd, encoding: 'utf8', env: {
      PATH: process.env.PATH, GITHUB_WORKSPACE: cwd, COMPONENTS: 'api+runner',
    } }).trimEnd().split('\n')
  } finally {
    rmSync(cwd, { recursive: true, force: true })
  }
}

// An Apply has already committed to one snapshot. Its failure must not
// activate the preview-only fallback or call a deployment engine.
test('a lost Apply snapshot never falls back to latest', async () => {
  let reads = 0
  let fallback = false
  const backend = { home: 'gcp', passphrase: async () => key, read: async ({ versionId }) => {
    reads++
    assert.equal(versionId, 'V2')
    throw Error('gone')
  } }
  await assert.rejects(verifiedDeploy({
    argv: ['--stage', 'dev2'], versioned: true, version: 'V2',
    compareDigest, readEnvironment, valuesOfGroup, fetchStageEnvironment,
    retryLatest: () => { fallback = true },
    run: ({ fetchEnv }) => fetchEnv({ config, scope: { app: config.app, stage: 'dev2' }, backend }),
  }), /snapshot is unreadable/)
  assert.equal(reads, 1)
  assert.equal(fallback, false)
})

for (const intent of ['preview', 'up']) {
  const argv = workflowArgs(intent)
  for (const scenario of ['pinned', 'deleted', 'latest only', 'bad pinned digest', 'bad latest digest', 'latest unavailable']) {
    test('Pulumi ' + intent + ' consumes one verified snapshot: ' + scenario, async () => {
      const reads = [], engine = [], logs = []
      let advisories = 0
      const backend = { home: 'gcp', passphrase: async () => key, read: async ({ versionId }) => {
        reads.push(versionId || 'latest')
        if (versionId && ['deleted', 'bad latest digest', 'latest unavailable'].includes(scenario)) throw Error('gone')
        if (!versionId && scenario === 'latest unavailable') throw Error('unavailable')
        return snapshot(versionId || 'V3', scenario.startsWith('bad '))
      } }
      const once = version => verifiedDeploy({ argv, version, versioned: scenario !== 'latest only',
        compareDigest, readEnvironment, valuesOfGroup, fetchStageEnvironment, retryLatest: () => { advisories++ },
        run: args => run({ ...args, cwd: infra, environment, log: line => logs.push(line), checkLogin: async () => 0,
          targetWith: async ({ config, scope }) => gcpTarget({ config, scope, backend,
            identity: { assertUsableFor: async () => {}, childEnvironment: async () => ({ env: {} }) },
            stateBucket: async () => 'fixture', createStackWith: async input => ({
              setAllConfig: async () => {},
              preview: async () => engine.push(['preview', input.envVars]),
              up: async () => engine.push(['up', input.envVars]),
            }),
          }),
        }),
      })
      const deploy = async () => { await once('V2'); if (advisories) await once('') }
      if (intent === 'up' && !['pinned', 'bad pinned digest'].includes(scenario)) {
        await assert.rejects(deploy(), /Pinned mstage snapshot is unreadable/)
        assert.deepEqual(reads, scenario === 'latest only' ? [] : ['V2'])
        assert.equal(advisories, 0)
        assert.equal(engine.length, 0)
        return
      }
      if (scenario.startsWith('bad ') || scenario === 'latest unavailable') {
        await assert.rejects(deploy(), /digest mismatch|snapshot is unreadable/)
        assert.equal(engine.length, 0)
      } else {
        await deploy()
        assert.equal(engine.length, 1)
        const [method, env] = engine[0]
        assert.equal(method, intent)
        assert.equal(env.PULUMI_CONFIG_PASSPHRASE, scenario === 'pinned' ? 'V2' : 'V3')
        assert.equal(env.ADMIN_API_KEY, env.PULUMI_CONFIG_PASSPHRASE)
        assert.equal(env.UNSELECTED, undefined)
      }
      const pinned = ['pinned', 'bad pinned digest'].includes(scenario)
      assert.deepEqual(reads, pinned ? ['V2'] : scenario === 'latest only' ? ['latest'] : ['V2', 'latest'])
      assert.equal(advisories, pinned ? 0 : 1)
      assert.doesNotMatch(logs.join(' '), /V2|V3|excluded/)
    })
  }
}

test('a rerun restores the recorded merge and stack without exposing stage values', async t => {
  const source = 'a'.repeat(40)
  const request = {
    GITHUB_RUN_ID: '78', GITHUB_RUN_ATTEMPT: '1', GITHUB_SHA: 'b'.repeat(40),
    SELECTOR: '#123', STAGE: 'dev2', COMPONENTS: 'api+runner',
    PROXY_PROTOCOL: '11',
    BOXLITE_IMAGE_TAG: source, INFRA_SHA: source, SOURCE_SHA: source,
  }
  const scope = { stage: 'dev2', app: config.app, home: 'gcp', project: 'private-dev', region: 'us-east1' }
  const backend = { home: 'gcp', passphrase: async () => key, read: async ({ versionId }) => {
    assert.equal(versionId, 'V2')
    return snapshot(versionId)
  } }
  const currentVersion = async () => 'V2'
  const builds = { tag: source, bucket: 'test-builds', region: scope.region, components: request.COMPONENTS, images: { api: 'sha256:' + 'b'.repeat(64) },
    runner: { sha: source, archive: 'sha256:' + 'c'.repeat(64) } }
  const capture = { config, scope, backend, currentVersion, readEnvironment, compareDigest, valuesOfGroup,
    selectBuilds: async () => ({ builds }) }
  const text = await captureInputs(request, capture)
  await assert.rejects(captureInputs({ ...request, MSTAGE_VERSION: 'V1' }, capture), /version changed/)
  await assert.rejects(captureInputs(request, { ...capture, compareDigest: () => ({ matches: false }) }), /digest mismatch/)
  assert.doesNotMatch(text, /ADMIN_API_KEY|PULUMI_CONFIG_PASSPHRASE|excluded/)
  const retry = { ...request, GITHUB_RUN_ATTEMPT: '3' }
  const record = originalInputs(text, retry)
  assert.equal(record.source, source)
  const directory = mkdtempSync(resolve(tmpdir(), 'apply-resolve-'))
  t.after(() => rmSync(directory, { recursive: true, force: true }))
  const file = resolve(directory, 'apply-record.json')
  const output = resolve(directory, 'output')
  const restore = () => spawnSync(process.execPath, [fileURLToPath(new URL('./apply-record.mjs', import.meta.url)), 'resolve'],
    { env: { ...retry, RUNNER_TEMP: directory, GITHUB_OUTPUT: output }, encoding: 'utf8' })
  assert.notEqual(restore().status, 0)
  writeFileSync(file, text)
  assert.equal(restore().status, 0)
  const changed = { ...builds, runner: { ...builds.runner, sha: 'f'.repeat(40) } }
  writeFileSync(file, JSON.stringify({ ...record, builds: changed }))
  assert.notEqual(restore().status, 0)
  assert.equal(readFileSync(output, 'utf8'), 'sha=' + source + '\n')
  for (const name of ['GITHUB_RUN_ID', 'GITHUB_SHA', 'STAGE', 'COMPONENTS', 'SELECTOR'])
    assert.throws(() => originalInputs(text, { ...retry, [name]: 'changed' }))
  for (const change of [{ attempt: '2' }, { infrastructure: retry.GITHUB_SHA }, { version: '' }, { source: 'c'.repeat(40) }])
    assert.throws(() => originalInputs(JSON.stringify({ ...record, ...change }), retry))
  assert.throws(() => originalInputs('{"source":"shadow",' + text.slice(1), retry))
  const deploy = options => verifiedDeploy({
    argv: ['--stage', 'dev2'], versioned: true, record, currentVersion, compareDigest, readEnvironment, valuesOfGroup,
    fetchStageEnvironment, run: ({ fetchEnv }) => fetchEnv({ config, scope, backend }), ...options,
  })
  const { values } = await deploy({ attempt: retry.GITHUB_RUN_ATTEMPT })
  assert.deepEqual(JSON.parse(values.BOXLITE_APPLY_BUILDS), builds)
  assert.equal(values.BOXLITE_APPLY_VERSION, record.version)
  assert.equal(values.BOXLITE_APPLY_RUN, record.request.run + '.3')
  const replay = await deploy({ attempt: '4' })
  assert.notEqual(replay.values.BOXLITE_APPLY_RUN, values.BOXLITE_APPLY_RUN)
  assert.equal(replay.values.BOXLITE_APPLY_BUILDS, values.BOXLITE_APPLY_BUILDS)
  assert.equal(values.BOXLITE_APPLY_PROTOCOL, '11')
  assert.throws(() => originalInputs(text, { ...retry, PROXY_PROTOCOL: '01' }))
  await assert.rejects(deploy({ version: 'V3' }), /Changed mstage/)
  await assert.rejects(deploy({ currentVersion: async () => 'V3' }), /version changed/)
  await assert.rejects(deploy({ record: { ...record, digest: '0'.repeat(64) } }), /Changed mstage digest/)
  await assert.rejects(deploy({ record: { ...record, stack: { ...scope, project: 'other' } } }), /Stage or mstage/)
})

test('Runner-only capture reads the existing API and worker without creating a stack', async () => {
  const { selectBuilds } = await source('mdeploy/src/apply-builds.ts')
  const sha = '5'.repeat(40)
  const tag = 'v1.0.0'
  const pin = digit => 'sha256:' + digit.repeat(64)
  const request = {
    GITHUB_RUN_ID: '89', GITHUB_RUN_ATTEMPT: '1', GITHUB_SHA: 'b'.repeat(40),
    STAGE: 'dev2', COMPONENTS: 'runner', SELECTOR: tag, VERSION: tag,
    PROXY_PROTOCOL: '01',
    BOXLITE_IMAGE_TAG: tag + '-' + sha, INFRA_SHA: 'b'.repeat(40), SOURCE_SHA: sha,
    BOXLITE_RELEASE_DIGESTS: JSON.stringify({ tag, sha, images: {}, runner: { manifest: pin('4'), archive: pin('5') } }),
  }
  const scope = { stage: 'dev2', app: config.app, home: 'gcp', project: 'private-dev', region: 'us-east1' }
  const type = 'gcp:cloudrunv2/service:Service'
  const resources = ['Api', 'CloudAppWorker'].map(name => ({
    type, urn: 'urn:pulumi:dev2::' + scope.app + '::' + type + '::' + name,
    inputs: { template: { containers: [{ image: 'fixture/api@' + pin('3'), envs: [{ value: 'excluded' }] }] } },
  }))
  const deployment = { resources }
  const backend = { home: 'gcp', passphrase: async () => key, read: async () => snapshot('V2') }
  const { readExisting } = gcpTarget({
    config, scope, backend, stateBucket: async () => 'fixture',
    identity: { childEnvironment: async () => ({ env: {} }) },
    createStackWith: async input => {
      assert.equal(input.selectOnly, true)
      assert.deepEqual(input.envVars, { PULUMI_CONFIG_PASSPHRASE: 'V2' })
      return { exportStack: async () => ({ deployment }) }
    },
  })
  const capture = () => captureInputs(request, {
    config, scope, backend, currentVersion: async () => 'V2', readEnvironment,
    selectBuilds, readExisting, compareDigest, valuesOfGroup,
  })
  const text = await capture()
  assert.doesNotMatch(text, /excluded|PASSPHRASE/)
  assert.equal(originalInputs(text, request).builds.peer, pin('3'))
  deployment.pending_operations = [{ resource: resources[0] }]
  await assert.rejects(capture(), /pending stack state/)
})
