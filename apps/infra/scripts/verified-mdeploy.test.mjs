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
  values.RUNNERS = '1'
  values.STACK_DOMAIN = '' // DNS preflight has no domain to look up in this simulation.
  // This snapshot has no live API. V2/V3 are version markers, not console settings.
  delete values.AGENTS_CONSOLE_ENABLED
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
            stageAgents: () => true,
            stateBucket: async () => 'fixture', createStackWith: async input => ({
              exportStack: async () => ({ deployment: { resources: [] } }),
              setAllConfig: async () => {},
              preview: async () => engine.push(['preview', input.envVars]),
              up: async () => engine.push(['up', input.envVars]),
            }),
          }),
        }),
      })
      const deploy = async () => { await once('V2'); if (advisories) await once('') }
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
