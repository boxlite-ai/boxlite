// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { copyFile, mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join, relative } from 'node:path'
import { fileURLToPath } from 'node:url'
import test from 'node:test'
import { load } from 'js-yaml'
import { data, Evaluator, Lexer, Parser } from '@actions/expressions'
import { stageUnits } from '../../../.github/actions/stage-release-draft/stage.mjs'

const root = new URL('../../../', import.meta.url)
const platforms = JSON.parse(await readFile(new URL('.github/ci-config.json', root))).platforms
const config = load(await readFile(new URL('.github/actions/ci-config/action.yml', root), 'utf8'))

test('resolve supplies the native artifact layouts and rebuilds only groups that failed to transfer', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'staged-release-'))
  t.after(() => rm(dir, { recursive: true, force: true }))
  const target = 'linux-x64-gnu', tag = 'v0.16.3', sha = 'a'.repeat(40)
  const run = 48486255918, attempt = 2
  const main = 'boxlite-ai-boxlite-0.16.3.tgz', native = 'boxlite-ai-boxlite-linux-x64-gnu-0.16.3.tgz'
  for (const member of ['native/boxlite.js', 'dist/cli.js', 'package.json', 'boxlite.' + target + '.node']) {
    const path = join(dir, 'package', member)
    await mkdir(join(path, '..'), { recursive: true })
    await writeFile(path, member)
  }
  execFileSync('tar', ['-czf', main, 'package/native', 'package/dist'], { cwd: dir })
  execFileSync('tar', ['-czf', native, 'package/package.json', 'package/boxlite.' + target + '.node'], { cwd: dir })
  const units = {
    ['node-' + target]: [main, native],
    ['runtime-' + target]: ['runtime.tar.gz', 'cli.tar.gz'],
    ['c-' + target]: ['c.tar.gz'],
    ['wheels-' + target]: ['example.whl'],
    'c-darwin-arm64': ['absent.tar.gz'],
    runner: ['runner.tar.gz', 'runner.tar.gz.sha256'],
  }
  const drafts = Object.fromEntries(Object.entries(units).map(([unit, names]) => [unit, { files: names.map(name => ({ name })) }]))
  for (const { files } of Object.values(drafts)) {
    for (const file of files) {
      const bytes = file.name.endsWith('.tgz') ? await readFile(join(dir, file.name)) : file.name
      file.digest = 'sha256:' + createHash('sha256').update(bytes).digest('hex')
    }
  }
  const outputs = {}, replaced = []
  const client = {
    listArtifacts: async () => ({ artifacts: [{ name: 'c-sdk-linux-x64-gnu' }] }),
    deleteArtifact: async name => replaced.push(name),
    async uploadArtifact(name, files, directory) {
      if (name === 'wheels-ubuntu-latest') throw new Error('transient upload failure')
      outputs[name] = files.map(file => relative(directory, file)).sort()
      for (const path of files.filter(file => file.endsWith('/producer.json')))
        assert.deepEqual(JSON.parse(await readFile(path)), { sha, run, attempt })
    },
  }
  const plan = { tag, sha, attempt, drafts, sources: {} }
  const result = await stageUnits({ plan, run, platforms, client, async download({ name }, directory) {
    if (name.endsWith('.tgz')) await copyFile(join(dir, name), join(directory, name))
    else if (name === 'absent.tar.gz') throw new Error('deleted draft asset')
    else await writeFile(join(directory, name), name)
  } })
  assert.deepEqual(replaced, ['c-sdk-linux-x64-gnu'])
  assert.deepEqual(result.prepared.sort(), ['c-' + target, 'node-' + target, 'runner', 'runtime-' + target].sort())
  assert.deepEqual(outputs, {
    ['artifacts-' + target]: ['artifacts-' + target + '.tar'],
    ['npm-' + target]: [main, native, 'producer.json'].sort(), 'node-sdk-dist': ['cli.js'],
    ['runtime-' + target]: ['runtime.tar.gz'], ['cli-' + target]: ['cli.tar.gz', 'producer.json'],
    ['c-sdk-' + target]: ['c.tar.gz', 'producer.json'], 'runner-linux-amd64': ['producer.json', 'runner.tar.gz', 'runner.tar.gz.sha256'],
  })
})

test('native build matrices omit prepared platforms and keep the full platform list for smoke tests', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'release-matrix-'))
  t.after(() => rm(dir, { recursive: true, force: true }))
  const output = join(dir, 'outputs'), target = 'linux-x64-gnu'
  for (const [scope, prepared, expected] of [
    ['all', ['c-' + target, 'node-darwin-arm64'], platforms.filter(p => p.target !== target)],
    ['linux-x64', ['c-' + target], []], ['linux-x64', [], platforms.filter(p => p.target === target)],
  ]) {
    await writeFile(output, '')
    execFileSync('bash', ['-euc', config.runs.steps[0].run], { env: { ...process.env, COMPONENT: 'c', PREPARED: JSON.stringify(prepared),
      SPEC_PLATFORM: scope, FULL_MATRIX: 'true', GITHUB_OUTPUT: output, GITHUB_ACTION_PATH: fileURLToPath(new URL('.github/actions/ci-config', root)) } })
    const rows = Object.fromEntries((await readFile(output, 'utf8')).trim().split('\n').map(line => {
      const separator = line.indexOf('=')
      return [line.slice(0, separator), line.slice(separator + 1)]
    }))
    assert.deepEqual(JSON.parse(rows['build-platforms']), expected)
    assert.ok(JSON.parse(rows.platforms).length)
  }
  for (const [file, id, prepare] of [['runtime', 'build', 'config'], ['c', 'build', 'resolve-ref'], ['node', 'build', 'config'], ['wheels', 'build_wheels', 'config']]) {
    const jobs = load(await readFile(new URL('.github/workflows/build-' + file + '.yml', root), 'utf8')).jobs
    for (const [attempt, expected] of [[1, false], [2, true]]) {
      const context = { github: { run_attempt: attempt }, inputs: { build_plan: '{"attempt":1}' },
        needs: { [prepare]: { outputs: { 'build-platforms': '[]', platforms: JSON.stringify(platforms) } } } }
      const evaluate = expr => {
        const ast = new Parser(new Lexer(expr).lex().tokens, Object.keys(context), []).parse()
        return new Evaluator(ast, JSON.parse(JSON.stringify(context), data.reviver)).evaluate()
      }
      assert.equal(evaluate(jobs[id].if).coerceString(), String(expected), file)
      const matrix = jobs[id].strategy.matrix.include.slice(3, -2)
      assert.deepEqual(JSON.parse(evaluate('toJSON(' + matrix + ')').coerceString()), expected ? platforms : [])
    }
  }
})

test('npm assembly rejects a platform tested with a different loader from the final main package', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'release-loader-'))
  t.after(() => rm(dir, { recursive: true, force: true }))
  const linux = 'linux-x64-gnu', mac = 'darwin-arm64'
  const packageWorkflow = load(await readFile(new URL('.github/workflows/package-node.yml', root), 'utf8'))
  const assemble = packageWorkflow.jobs.package.steps.find(step => step.name?.startsWith('Assemble')).run
  const sdk = join(dir, 'package/native')
  await mkdir(sdk, { recursive: true })
  await writeFile(join(sdk, 'boxlite.js'), 'rebuilt loader')
  for (const target of [linux, mac]) {
    const npm = join(dir, 'staged-npm', 'npm-' + target)
    await mkdir(npm, { recursive: true })
    await writeFile(join(npm, 'boxlite-ai-boxlite-' + target + '-1.2.3.tgz'), 'platform')
    if (target === linux) execFileSync('tar', ['-czf', join(npm, 'boxlite-ai-boxlite-1.2.3.tgz'), 'package/native/boxlite.js'], { cwd: dir })
    await mkdir(join(dir, 'tested-loaders', 'tested-node-loader-' + target), { recursive: true })
  }
  const smoke = load(await readFile(new URL('.github/workflows/build-node.yml', root), 'utf8')).jobs.test.steps
  const record = smoke.find(step => step.name === 'Record the loader exercised by the smoke tests')
  const upload = smoke.find(step => step.with?.name?.startsWith('tested-node-loader-'))
  assert.ok(smoke.indexOf(record) > smoke.findIndex(step => step.name === 'Test package'))
  assert.equal(upload.if, record.if)
  const receipt = async (target, bytes) => {
    const workspace = join(dir, 'tested-loaders', 'tested-node-loader-' + target)
    await mkdir(join(workspace, 'sdks/node/native'), { recursive: true })
    await writeFile(join(workspace, 'sdks/node/native/boxlite.js'), bytes)
    execFileSync('bash', ['-euc', record.run], { cwd: workspace })
    assert.equal(upload.with.path, 'loader.sha256')
  }
  await receipt(linux, 'rebuilt loader')
  await receipt(mac, 'draft loader')
  const pack = () => execFileSync('bash', ['-ec', assemble], { cwd: dir, stdio: 'pipe' })
  assert.throws(pack, /darwin-arm64/, 'a mixed loader must block packaging')
  await receipt(mac, 'rebuilt loader')
  pack()
  await rm(join(dir, 'tested-loaders', 'tested-node-loader-' + mac, 'loader.sha256'))
  assert.throws(pack, /darwin-arm64/)
})
