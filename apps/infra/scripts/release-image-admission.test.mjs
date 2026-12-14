// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { once } from 'node:events'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:http'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import test from 'node:test'
import { load } from 'js-yaml'

const infra = fileURLToPath(new URL('../', import.meta.url))
const workspace = fileURLToPath(new URL('../../../', import.meta.url))
const { jobs } = load(readFileSync(join(workspace, '.github/workflows/mdeploy-all.yml'), 'utf8'))
const { stages } = JSON.parse(readFileSync(join(infra, '.mstage.config.example.json')))

for (const apply of [false, true]) {
  test('stable release image admission before the ' + (apply ? 'apply' : 'preview') + ' callback', async t => {
    const directory = mkdtempSync(join(tmpdir(), 'release-image-admission-'))
    t.after(() => rmSync(directory, { recursive: true, force: true }))
    const manifestFile = join(directory, 'stage.json')
    const output = join(directory, 'output')
    let posts = 0
    const server = createServer((req, res) => {
      assert.equal(req.method, 'POST')
      assert.equal(req.url, '/api/admin/v1/environment/release')
      posts++
      res.end(JSON.stringify({ stage: 'stage', mstageVersion: 'V2' }))
    })
    server.listen(0, '127.0.0.1')
    await once(server, 'listening')
    t.after(() => { server.closeAllConnections(); server.close() })
    const fetch = globalThis.fetch
    t.mock.method(globalThis, 'fetch', (url, init) => fetch('http://127.0.0.1:' + server.address().port + new URL(url).pathname, init))
    for (const command of ['aws', 'gcloud', 'docker', 'curl'])
      writeFileSync(join(directory, command), '#!/bin/sh\necho "unexpected registry or cloud command" >&2\nexit 1\n', { mode: 0o755 })
    const shell = (step, env, cwd) => spawnSync('bash', ['-c', step.run], { cwd, encoding: 'utf8',
      env: { ...process.env, ...env, PATH: directory + ':' + process.env.PATH, MSTAGE_CONFIG: manifestFile } })

    const digest = digit => 'sha256:' + digit.repeat(64)
    const releasePins = {
      tag: 'v1.2.3',
      sha: 'a'.repeat(40),
      images: { api: digest('1'), proxy: digest('2'), 'otel-collector': digest('3'), 'registry-proxy': digest('4') },
      runner: { manifest: digest('6'), archive: digest('7') },
    }
    for (const [name, components, stage, pins, expectedError] of [
      ['missing stage image', 'api+runner', stages.dev2, releasePins, /secret-server/],
      ['only the API image', 'api', stages.dev2, releasePins],
      ['Runner only', 'runner', stages.dev2, releasePins],
      ['all required stage images', 'api+runner', stages.dev2, { ...releasePins, images: { ...releasePins.images, 'secret-server': digest('5') } }],
      ['full AWS stage without the GCP image', 'api+runner', stages.dev, releasePins],
      ['invalid image digest', 'api', stages.dev2, { ...releasePins, images: { api: 'invalid' } }, /^resolve:/],
      ...['manifest', 'archive'].map(key => ['invalid Runner ' + key, 'runner', stages.dev2,
        { ...releasePins, runner: { ...releasePins.runner, [key]: 'invalid' } }, /^resolve:/]),
    ]) {
      writeFileSync(manifestFile, JSON.stringify({ stages: { stage } }))
      writeFileSync(output, '')
      posts = 0
      // Resolve validates the manifest and supplies the pins to the protected job.
      const resolved = shell(jobs.resolve.steps.find(step => step.id === 'pins'), {
        PINS: JSON.stringify(pins), TAG: pins.tag, SHA: pins.sha, RELEASE_CALLER: pins.sha,
        CANDIDATE_ID: '1', CANDIDATE_DIGEST: digest('8'), GITHUB_OUTPUT: output,
      }, directory)
      let failure = resolved.status === 0 ? '' : 'resolve: ' + resolved.stderr
      const registry_digests = readFileSync(output, 'utf8').trim().replace(/^digests=/, '')
      const inputs = { components, stage: 'stage', apply }
      const needs = { resolve: { outputs: { version: pins.tag, selector: pins.tag, sha: pins.sha, registry_digests } } }
      const github = { job: 'plan', repository: 'example/fixture' }
      const vars = { BOXLITE_MSTAGE_BOXLITE_APP_CONFIG: JSON.stringify({ stage }) }
      const evaluate = expression => new Function('needs', 'inputs', 'github', 'vars', 'fromJSON', 'return (' + expression.replace(/^\$\{\{\s*|\s*\}\}$/g, '') + ')')(needs, inputs, github, vars, JSON.parse)
      for (const step of jobs.plan.steps) {
        if (failure) break
        if (step.id === 'release_images' && evaluate(step.if)) {
          assert.equal(step['working-directory'], 'candidate-source/apps/infra')
          const env = Object.fromEntries(Object.entries(step.env).map(([key, value]) => [key, evaluate(value)]))
          const result = shell(step, env, infra)
          if (result.status !== 0 && !step['continue-on-error']) failure = result.stderr || 'Image admission exited ' + result.status
        }
        if (step.id === 'release_env' && evaluate(step.if)) {
          const execute = new Function('require', 'process', 'core', 'return (async () => {' + step.with.script + '})()')
          await execute(createRequire(import.meta.url), { env: { STAGE: 'stage', REF: pins.tag, GITHUB_WORKSPACE: workspace,
            BACKOFFICE_ADMIN_API_URL: 'https://receiver.invalid/api/admin' } }, {
            getIDToken: async () => 'signed', setFailed: assert.fail, setOutput: (key, value) => assert.deepEqual([key, value], ['version', 'V2']),
          })
          break
        }
      }
      assert.equal(posts, expectedError || stage.home === 'aws' ? 0 : 1, name + ' Backoffice POSTs: ' + failure)
      if (expectedError) assert.match(failure, expectedError, name)
      else assert.equal(failure, '', name)
    }
  })
}
