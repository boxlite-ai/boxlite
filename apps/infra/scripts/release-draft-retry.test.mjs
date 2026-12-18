// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI
import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { execFileSync } from 'node:child_process'
import { mkdtemp, mkdir, readFile, readdir, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { delimiter, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import test from 'node:test'
import { draftUnits } from './release-candidate.mjs'
import { restoreDraft } from '../../../.github/actions/release-build-cache/draft.mjs'

test('a partial draft restores complete platform output and handles missing staged files before exposing output', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'draft-test-'))
  t.after(() => rm(dir, { recursive: true, force: true }))
  const root = join(dir, 'work'), directory = join(dir, 'draft')
  await mkdir(root)
  await mkdir(directory)
  const tag = 'v1.2.3', target = 'linux-x64-gnu', rust_target = 'x86_64-unknown-linux-gnu', os = 'ubuntu-latest'
  const runtime = 'boxlite-runtime-' + tag + '-' + target + '.tar.gz'
  const cli = 'boxlite-cli-' + tag + '-' + rust_target + '.tar.gz'
  const wheels = ['cp312-cp312', 'cp313-cp313', 'cp314-cp314t'].map(abi => 'boxlite-1.2.3-' + abi + '-manylinux_2_28_x86_64.whl')
  const assets = []
  for (const name of [runtime, cli, ...wheels]) {
    const bytes = Buffer.from(name)
    await writeFile(join(directory, name), bytes)
    assets.push({ id: assets.length + 1, name, state: 'uploaded', size: bytes.length, digest: 'sha256:' + createHash('sha256').update(bytes).digest('hex') })
  }
  const wheelUnit = 'wheels-' + target
  const contracts = { [wheelUnit]: ['cp312', 'cp313', 'cp314t'].map(abi => abi + '-manylinux_x86_64') }
  const select = inventory => draftUnits({ tag, platforms: [{ target, rust_target, os }], assets: inventory, wheels: contracts })
  const unit = 'runtime-' + target
  assert.equal(select(assets.filter(a => a.name !== cli))[unit], undefined)
  assert.equal(select(assets.filter(a => a.name !== wheels[1]))['wheels-' + target], undefined)
  assert.equal(select(assets.map(a => a.name === cli ? { ...a, state: 'new' } : a))[unit], undefined)
  const plan = { drafts: select(assets), attempt: 3, sha: 'a'.repeat(40), tag }
  const restore = (unit, attempt = 3) => restoreDraft({ root, directory, unit, attempt, run: 10, plan })
  assert.equal(await restore(unit, 4), false)
  await rm(join(directory, cli))
  assert.equal(await restore(unit), false)
  assert.deepEqual(await readdir(root), [])
  await writeFile(join(directory, cli), cli.toUpperCase())
  assert.equal(await restore(unit), false, 'same-size corruption must miss the runtime/CLI pair')
  assert.deepEqual(await readdir(root), [])
  await writeFile(join(directory, cli), cli)
  assert.equal(await restore(unit), true)
  assert.equal(await readFile(join(root, cli), 'utf8'), cli)
  assert.equal(await restore('wheels-' + target), true)
  assert.deepEqual(JSON.parse(await readFile(join(root, 'wheelhouse/producer.json'))), { sha: plan.sha, run: 10, attempt: 3 })
  assert.deepEqual((await readdir(join(root, 'wheelhouse'))).sort(), [...wheels, 'producer.json'].sort())
})

test('Runner needs the named archive and its checksum, and Node needs both platform and main packages', () => {
  const tag = 'v0.16.3'
  const target = 'darwin-arm64'
  const main = 'boxlite-ai-boxlite-0.16.3.tgz'
  const native = 'boxlite-ai-boxlite-darwin-arm64-0.16.3.tgz'
  const runner = 'boxlite-runner-v0.16.3-linux-amd64.tar.gz'
  const select = names => draftUnits({ tag, platforms: [{ target, rust_target: 'aarch64-apple-darwin' }], wheels: {},
    assets: names.map((name, i) => ({ name, id: i + 1, state: 'uploaded', size: 1 })) })
  const complete = select([main, native, runner, runner + '.sha256'])
  assert.deepEqual(complete['node-' + target].files.map(file => file.name), [main, native])
  assert.deepEqual(complete.runner.files.map(file => file.name), [runner, runner + '.sha256'])
  assert.deepEqual(select([native, runner]), {})
})

test('the wheel plan requires declared ABIs and the exact Linux acceptance client', () => {
  const tag = 'v1.2.3', target = 'linux-x64-gnu', unit = 'wheels-' + target
  const primary = 'boxlite-1.2.3-cp312-cp312-manylinux_2_28_x86_64.whl'
  const alternate = primary.replace('2_28', '2_17')
  const extra = primary.replaceAll('cp312', 'cp39')
  const select = names => draftUnits({ tag, platforms: [{ target }], wheels: { [unit]: ['cp312-manylinux_x86_64'] },
    assets: names.map((name, i) => ({ name, id: i + 1, state: 'uploaded', size: 1 })) })[unit]
  assert.deepEqual(select([primary, extra]).files.map(file => file.name), [primary])
  assert.equal(select([alternate]), undefined)
})

test('a newly dispatched publish stages complete named groups from the same source at attempt one', async t => {
  const root = await mkdtemp(join(tmpdir(), 'release-dispatch-'))
  t.after(() => rm(root, { recursive: true, force: true }))
  const repo = fileURLToPath(new URL('../../../', import.meta.url))
  const planner = join(repo, 'apps/infra/scripts/release-build-plan.mjs')
  const candidate = join(repo, 'apps/infra/scripts/release-candidate.mjs')
  const tag = 'v0.16.3', sha = execFileSync('git', ['rev-parse', 'HEAD'], { cwd: repo, encoding: 'utf8' }).trim()
  const name = 'boxlite-c-v0.16.3-linux-x64-gnu.tar.gz'
  const oldRun = '48331881515', newRun = '48486255918'
  const unit = 'c-linux-x64-gnu'
  const digest = 'sha256:' + createHash('sha256').update('prior build bytes').digest('hex')
  const asset = { id: 11, name, state: 'uploaded', size: 17, digest }
  const wheel = 'boxlite-0.16.3-cp312-cp312-macosx_14_0_arm64.whl'
  const runtime = 'boxlite-runtime-v0.16.3-linux-x64-gnu.tar.gz'
  const cli = 'boxlite-cli-v0.16.3-x86_64-unknown-linux-gnu.tar.gz'
  const inventory = [asset, ...[wheel, runtime, cli].map((name, i) => ({ id: 12 + i, name, state: 'uploaded', size: 1 }))]
  await writeFile(join(root, 'assets'), JSON.stringify([inventory]))
  await writeFile(join(root, 'ids'), 'wheels-macos-15\tcp312-macosx_arm64\n')
  await writeFile(join(root, 'gh'), `#!/bin/sh
set -eu
api="repos/$GITHUB_REPOSITORY"
case "$*" in
  "api $api/releases/7") printf '{"draft":true,"tag_name":"%s","target_commitish":"%s"}' "$TAG" "$ORIGIN" ;;
  "api $api/commits/refs%2Ftags%2F$TAG") test -n "$TAG_SHA" || exit 1; printf '{"sha":"%s"}' "$TAG_SHA" ;;
  "api --paginate --slurp $api/releases/7/assets?per_page=100") cat "$FIXTURE/assets" ;;
  "api -H Accept: application/octet-stream $api/releases/assets/11") printf 'prior build bytes' ;;
  *) echo "Unexpected GitHub request: $*" >> "$FIXTURE/requests"; exit 1 ;;
esac
`, { mode: 0o755 })
  const env = { ...process.env, PATH: root + delimiter + process.env.PATH, FIXTURE: root,
    GH_TOKEN: 'fixture', GITHUB_REPOSITORY: 'fixture/boxlite', RELEASE_ID: '7', TAG: tag, SHA: sha,
    GITHUB_RUN_ATTEMPT: '1', GITHUB_OUTPUT: join(root, 'outputs'), WHEEL_IDENTIFIERS: join(root, 'ids') }
  async function plan(run, target = 'main', tagSha = sha) {
    await writeFile(env.GITHUB_OUTPUT, '')
    execFileSync(process.execPath, [planner], { cwd: repo, env: { ...env, GITHUB_RUN_ID: run, ORIGIN: target, TAG_SHA: tagSha } })
    const outputs = Object.fromEntries((await readFile(env.GITHUB_OUTPUT, 'utf8')).trim().split('\n').map(row => {
      const end = row.indexOf('=')
      return [row.slice(0, end), JSON.parse(row.slice(end + 1))]
    }))
    return { ...outputs.plan, drafts: { ...outputs.linux_drafts }, other: { ...outputs.other_drafts } }
  }
  const before = await plan(oldRun, sha)
  const after = await plan(newRun)
  assert.deepEqual(after.other['wheels-darwin-arm64']?.files.map(file => file.name), [wheel])
  assert.deepEqual(after.drafts['runtime-linux-x64-gnu']?.files.map(file => file.name), [runtime, cli])
  assert.ok(after.drafts[unit], 'a new run must see the existing C archive')
  assert.deepEqual(Object.keys(after.other), ['wheels-darwin-arm64'])
  assert.deepEqual(Object.keys(after.drafts).sort(), [unit, 'runtime-linux-x64-gnu'])
  assert.deepEqual(before.drafts, after.drafts)
  assert.notEqual(before.key, after.key)
  assert.equal(after.attempt, 1)
  assert.deepEqual(after.sources, {})
  assert.deepEqual(after.drafts[unit].files, [{ id: 11, name, digest }])
  execFileSync(process.execPath, [candidate, 'download-draft'], { cwd: root,
    env: { ...env, DRAFT_FILES: JSON.stringify(after.drafts[unit].files) } })
  const output = join(root, 'restored')
  await mkdir(output)
  assert.ok(await restoreDraft({ root: output, directory: join(root, 'retry-draft'), unit, plan: after, run: newRun, attempt: 1 }))
  assert.equal(await readFile(join(output, name), 'utf8'), 'prior build bytes')
  assert.deepEqual(JSON.parse(await readFile(join(output, 'producer.json'))), { sha, run: Number(newRun), attempt: 1 })
  assert.equal(await restoreDraft({ root: output, directory: root, unit, plan: after, run: newRun, attempt: 2 }), false)
  const otherSha = 'b'.repeat(40)
  for (const rejected of [await plan(newRun, otherSha), await plan(newRun, 'main', otherSha), await plan(newRun, 'main', '')]) {
    assert.deepEqual(rejected.drafts, {})
    assert.deepEqual(rejected.other, {})
  }
  await writeFile(join(root, 'assets'), JSON.stringify([[inventory[1]]]))
  const missing = await plan(newRun)
  assert.equal(missing.drafts[unit], undefined)
  assert.deepEqual(missing.other['wheels-darwin-arm64'], after.other['wheels-darwin-arm64'])
  assert.ok(!(await readdir(root)).includes('requests'), 'a new run should not read old jobs, caches or the candidate manifest')
})

test('a zero-byte C SDK archive only drops its own platform from draft reuse', () => {
  const tag = 'v0.16.3'
  const platforms = [{ target: 'linux-x64-gnu' }, { target: 'darwin-arm64' }]
  const assets = platforms.map(({ target }, i) => ({
    id: i + 1, name: 'boxlite-c-' + tag + '-' + target + '.tar.gz', state: 'uploaded', size: i,
  }))
  assert.deepEqual(Object.keys(draftUnits({ tag, platforms, assets, wheels: {} })), ['c-darwin-arm64'])
})
