// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { lstatSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { load } from 'js-yaml'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '../../..')
const yaml = (path: string): any => load(readFileSync(join(root, '.github', path), 'utf8'))

test('real VM suites share the runtime from their build job', () => {
  const jobs = yaml('workflows/test.yml').jobs
  for (const job of ['rust', 'go', 'serve-rest-e2e']) {
    const restore = jobs[job].steps.find((s: any) => s.uses === './.github/actions/restore-debug-runtime')
    assert.ok(restore, job + ' still assembles its own x64 runtime')
    assert.ok(jobs[job].needs.includes('build-test-runtime'))
    assert.equal(restore.with.name, "${{ needs.build-test-runtime.outputs.artifact }}")
    if (job !== 'serve-rest-e2e') assert.match(restore.if, /matrix\.platform\.target == 'linux-x64-gnu'/)
  }
  assert.ok(jobs['test-conclusion'].needs.includes('build-test-runtime'))
})

test('runtime transfer preserves linked binaries after the build tree disappears', (t) => {
  const build = yaml('workflows/test.yml').jobs['build-test-runtime']
  const pack = build.steps.find((s: any) => s.id === 'pack').run
  const unpack = yaml('actions/restore-debug-runtime/action.yml').runs.steps.find((s: any) => s.run).run
  const work = mkdtempSync(join(tmpdir(), 'test-runtime-'))
  t.after(() => rmSync(work, { recursive: true, force: true }))
  const runtime = join(work, 'target/debug/runtime')
  mkdirSync(runtime, { recursive: true })
  writeFileSync(join(work, 'guest'), 'guest bytes', { mode: 0o755 })
  for (const name of ['boxlite-shim', 'boxlite-guest', 'guest-mke2fs', 'guest-resize2fs']) {
    symlinkSync('../../../guest', join(runtime, name))
  }
  const env = { ...process.env, RUNNER_TEMP: work, GITHUB_ENV: join(work, 'env'), GITHUB_OUTPUT: join(work, 'output'), GITHUB_RUN_ATTEMPT: '1' }
  const run = (script: string) => execFileSync('bash', ['-eo', 'pipefail', '-c', script], { cwd: work, env, stdio: 'pipe' })
  run(pack)
  rmSync(join(work, 'target'), { recursive: true })
  rmSync(join(work, 'guest'))
  run(unpack)
  const directory = readFileSync(env.GITHUB_ENV, 'utf8').match(/^BOXLITE_RUNTIME_DIR=(.+)$/m)?.[1]
  assert.ok(directory)
  const guest = join(directory, 'boxlite-guest')
  assert.equal(readFileSync(guest, 'utf8'), 'guest bytes')
  assert.ok(lstatSync(guest).isFile() && (lstatSync(guest).mode & 0o111) !== 0)
  assert.match(readFileSync(env.GITHUB_ENV, 'utf8'), /^SETUP_DONE=1$/m)
  assert.throws(() => run(pack), 'a missing runtime directory must fail the producer')
  mkdirSync(runtime, { recursive: true })
  writeFileSync(join(runtime, 'boxlite-guest'), 'partial runtime')
  run(pack)
  assert.throws(() => run(unpack), 'a partial archive must fail before consumers skip setup')
})

test('Node smoke tests reuse the TypeScript compiled for the Linux x64 npm package', () => {
  const jobs = yaml('workflows/build-node.yml').jobs
  const steps = Object.values<any>(jobs).flatMap(job => job.steps ?? [])
  const compilers = steps.filter(step => /^\s*npm run build\s*$/m.test(step.run ?? ''))
  assert.equal(compilers.length, 1, 'only the main npm package should compile TypeScript')
  assert.ok(jobs.build.steps.includes(compilers[0]))
  assert.match(compilers[0].run, /npm pack --pack-destination/)

  const download = jobs.test.steps.find((s: any) => s.uses?.startsWith('actions/download-artifact') && s.with.path === 'sdks/node/dist')
  assert.ok(jobs.test.needs.includes('build') && download)
  const upload = jobs.build.steps.find((s: any) => s.uses?.startsWith('actions/upload-artifact') && s.with.name === download.with.name)
  assert.ok(upload)
  assert.equal(upload.if, "matrix.target == 'linux-x64-gnu'")
})
