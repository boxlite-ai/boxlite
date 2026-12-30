// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { lstatSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { data, Evaluator, Lexer, Parser } from '@actions/expressions'
import { load } from 'js-yaml'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '../../..')
const yaml = (path: string): any => load(readFileSync(join(root, '.github', path), 'utf8'))

test('Go tests wait for matching native inputs and the Rust matrix starts after selection', (t) => {
  const jobs = yaml('workflows/test.yml').jobs
  const { platforms } = JSON.parse(readFileSync(join(root, '.github/ci-config.json'), 'utf8'))
  const goJobs = Object.entries<any>(jobs).filter(([, job]) => job.name?.startsWith('Go Tests'))
  const select = jobs.changes.steps.find((s: any) => s.id === 'native').run
  const work = mkdtempSync(join(tmpdir(), 'native-matrix-'))
  t.after(() => rmSync(work, { recursive: true, force: true }))
  const file = join(work, 'output')
  execFileSync('bash', ['-e', '-c', select], { env: { ...process.env, GITHUB_OUTPUT: file, PLATFORMS: JSON.stringify(platforms), PYTHON_MATRIX: '[]', NODE_MATRIX: '[]' } })
  const outputs = Object.fromEntries(readFileSync(file, 'utf8').trim().split('\n').map(line => line.split('=')))
  function evaluate(expression: string, context: object) {
    const ast = new Parser(new Lexer(expression.slice(3, -2)).lex().tokens, Object.keys(context), []).parse()
    return new Evaluator(ast, JSON.parse(JSON.stringify(context), data.reviver)).evaluate()
  }
  const native = Object.fromEntries(Object.entries<string>(jobs.changes.outputs)
    .filter(([, value]) => value.includes('steps.native.outputs.'))
    .map(([key, value]) => [key, evaluate(value, { steps: { native: { outputs } } }).coerceString()]))
  const platform = (id: string) => {
    const matrix = evaluate(jobs[id].strategy.matrix.platform, { needs: { changes: { outputs: native } } }) as data.Array
    assert.equal(matrix.values().length, 1, id + ' must have one platform per dependency')
    return (matrix.values()[0] as data.Dictionary).get('target')?.coerceString()
  }
  const targets = []
  for (const [id, job] of goJobs) {
    const target = platform(id)
    const optional = id.endsWith('-optional')
    if (!optional) targets.push(target)
    const x64 = target === 'linux-x64-gnu'
    const guest = x64 ? 'build-test-guest' : 'build-test-guest-arm64'
    assert.deepEqual(job.needs, ['changes', x64 ? 'build-test-runtime' : guest], target)
    assert.equal(jobs[guest].needs, 'changes')
    assert.equal(platform(guest), target === 'darwin-arm64' ? 'linux-arm64-gnu' : target)
    assert.equal(jobs['test-conclusion'].needs.includes(id), !optional, id)
    assert.ok(jobs['test-conclusion'].needs.includes(guest), guest)
    if (!x64) {
      const transfers = job.steps.filter((step: any) => /actions\/(upload|download)-artifact@/.test(step.uses ?? ''))
      const sharedGuest = jobs[guest].steps.find((step: any) => step.uses?.startsWith('actions/upload-artifact@'))
      assert.deepEqual(transfers.map((step: any) => step.with.name), [sharedGuest.with.name])
      const assemble = job.steps.findIndex((step: any) => step.run?.includes('SKIP_GUEST_BUILD=1 make runtime:debug'))
      const archive = job.steps.findIndex((step: any) => step.run?.includes('make build:go:archive'))
      const coverage = job.steps.findIndex((step: any) => step.run === 'make coverage:go' && step.env.GO_TEST_ARCHIVE_READY === '1')
      assert.ok(job.steps.indexOf(transfers[0]) < assemble && assemble < archive && archive < coverage, id)
    }
  }
  assert.deepEqual(targets.sort(), platforms.map((p: any) => p.target).sort())
  const rust = jobs.rust
  assert.equal(rust.needs, 'changes')
  const matrix = evaluate(rust.strategy.matrix.platform, { needs: { changes: { outputs: native } } }) as data.Array
  const linuxTargets = matrix.values().map(p => (p as data.Dictionary).get('target')?.coerceString()).sort()
  assert.deepEqual(linuxTargets, ['linux-arm64-gnu', 'linux-x64-gnu'])
  assert.equal(platform('rust-macos'), 'darwin-arm64')
  assert.deepEqual(jobs['rust-macos'].steps, rust.steps)
  assert.ok(jobs['test-conclusion'].needs.includes('rust-macos'))
  assert.equal(rust.strategy['fail-fast'], false)
  assert.ok(jobs['test-conclusion'].needs.includes('rust'))
})

test('real VM suites share the runtime from their build job', () => {
  const jobs = yaml('workflows/test.yml').jobs
  const producer = jobs['build-test-runtime']
  const upload = producer.steps.find((s: any) => s.with?.path?.endsWith('/runtime.tar.zst'))
  assert.ok(producer.needs.includes('build-test-guest'))
  assert.equal(jobs['build-test-guest'].steps.find((s: any) => s.uses?.startsWith('actions/upload-artifact')).with.name,
    producer.steps.find((s: any) => s.uses?.startsWith('actions/download-artifact')).with.name)
  for (const job of ['rust-copy-vm', 'go', 'serve-rest-e2e']) {
    assert.ok(jobs[job], job)
    const restore = jobs[job].steps.find((s: any) => s.uses === './.github/actions/restore-debug-runtime')
    assert.ok(restore, job + ' still assembles its own x64 runtime')
    assert.ok(jobs[job].needs.includes('build-test-runtime'))
    assert.equal(restore.with.name, job === 'go' ? upload.with.name : upload.with.name.replace('${{ matrix.platform.target }}', 'linux-x64-gnu'))
  }
  const copy = jobs['rust-copy-vm']
  const run = copy.steps.findIndex((s: any) => s.run === 'make coverage:copy:vm')
  const uploadCoverage = copy.steps.findIndex((s: any) => s.uses?.startsWith('codecov/') &&
    s.with.files === 'target/coverage/lcov.info' && s.with.flags === 'rust-unit' && s.with.fail_ci_if_error)
  assert.ok(run > copy.steps.findIndex((s: any) => s.uses === './.github/actions/restore-debug-runtime') && uploadCoverage > run)
  assert.equal(copy.if, jobs.rust.if)
  assert.ok(!jobs.rust.steps.some((s: any) => s.run?.includes('make coverage:copy:vm') || s.uses === './.github/actions/restore-debug-runtime'))
  assert.ok(jobs['test-conclusion'].needs.includes('rust-copy-vm'))
  assert.ok(jobs['test-conclusion'].needs.includes('build-test-runtime'))
  assert.ok(jobs['test-conclusion'].needs.includes('build-test-guest'))
  for (const [consumer, name] of [['go', 'test-go-${{ matrix.platform.target }}'], ['serve-rest-e2e', 'test-rest-linux-x64-gnu']]) {
    assert.ok(producer.steps.some((s: any) => s.uses?.startsWith('actions/upload-artifact') && s.with.name === name))
    assert.ok(jobs[consumer].steps.some((s: any) => s.uses?.startsWith('actions/download-artifact') && s.with.name === name))
    assert.ok(!jobs[consumer].steps.some((s: any) => s.uses === './.github/actions/setup-rust' || /make (setup:build|runtime:debug)/.test(s.run ?? '')))
  }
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

test('Node smoke tests reuse the TypeScript in the packed or restored Linux x64 npm package', (t) => {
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
  const extract = jobs.build.steps.find((s: any) => s.run?.includes('package/dist'))
  assert.ok(extract, 'a restored npm package must supply the smoke test files even when packing is skipped')
  assert.equal(extract.if, upload.if)
  assert.ok(jobs.build.steps.indexOf(compilers[0]) < jobs.build.steps.indexOf(extract))
  assert.ok(jobs.build.steps.indexOf(extract) < jobs.build.steps.indexOf(upload))
  const work = mkdtempSync(join(tmpdir(), 'node-package-dist-'))
  t.after(() => rmSync(work, { recursive: true, force: true }))
  const sdk = join(work, extract['working-directory'])
  mkdirSync(join(sdk, 'packages'), { recursive: true })
  symlinkSync(join(root, 'sdks/node/package.json'), join(sdk, 'package.json'))
  mkdirSync(join(sdk, 'dist'))
  writeFileSync(join(sdk, 'dist/index.js'), 'compiled SDK')
  execFileSync('npm', ['pack', '--ignore-scripts', '--pack-destination', 'packages'], { cwd: sdk, stdio: 'pipe' })
  rmSync(join(sdk, 'dist'), { recursive: true })
  execFileSync('bash', ['-eu', '-c', extract.run], { cwd: sdk })
  assert.equal(readFileSync(join(work, upload.with.path, 'index.js'), 'utf8'), 'compiled SDK')
})

test('release Runner retries only the failed module download up to three times', (t) => {
  const steps = Object.values<any>(yaml('workflows/build-runner-binary.yml').jobs).flatMap(job => job.steps)
  const download = steps.find(s => s.name === 'Download Go dependencies').run
  const work = mkdtempSync(join(tmpdir(), 'go-download-'))
  t.after(() => rmSync(work, { recursive: true, force: true }))
  symlinkSync(root, join(work, '.ci-tools'))
  writeFileSync(join(work, 'sleep'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
  writeFileSync(join(work, 'go'), `#!/bin/sh
echo "$2" >> "$LOG"
case "$2" in
  apps/runner) [ "$(wc -l < "$LOG")" -gt "$FAILURES" ] || exit 22 ;;
esac
`, { mode: 0o755 })
  for (const failures of [0, 3, 4]) {
    const log = join(work, 'log-' + failures)
    const run = spawnSync('bash', ['-eu', '-c', download], {
      cwd: work, env: { ...process.env, PATH: work + ':' + process.env.PATH, LOG: log, FAILURES: String(failures) },
    })
    const modules = readFileSync(log, 'utf8').trim().split('\n')
    assert.equal(modules.filter(m => m === 'apps/runner').length, Math.min(failures + 1, 4))
    assert.deepEqual(modules.filter(m => m !== 'apps/runner'), failures < 4 ? ['apps/libs/common-go', 'apps/libs/api-client-go'] : [])
    assert.equal(run.status, failures < 4 ? 0 : 22)
  }
})
