// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI
import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { mkdtemp, mkdir, readFile, readdir, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { buildKey, planBuilds } from './release-build-plan.mjs'
import { recordBuild } from './tests/release-cache-action.mjs'
import { draftUnits, linuxClients } from './release-candidate.mjs'
import { restoreDraft } from '../../../.github/actions/release-build-cache/draft.mjs'

test('a partial draft restores complete platform output and rejects a changed byte before publishing any files', async t => {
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
    assets.push({ id: assets.length + 1, name, state: 'uploaded', size: bytes.length,
      digest: 'sha256:' + createHash('sha256').update(bytes).digest('hex') })
  }
  const wheelUnit = 'wheels-' + target
  const contracts = { [wheelUnit]: ['cp312', 'cp313', 'cp314t'].map(abi => abi + '-manylinux_x86_64') }
  const key = buildKey(tag, 'a'.repeat(40), 10)
  await writeFile(join(directory, 'producer.json'), '{}')
  await mkdir(join(directory, 'wheelhouse'))
  await writeFile(join(directory, 'wheelhouse/producer.json'), '{}')
  for (const wheel of wheels) await writeFile(join(directory, 'wheelhouse', wheel), wheel)
  const jobs = [await recordBuild(directory, 'runtime-' + target, 1, key), await recordBuild(directory, wheelUnit, 1, key)]
  const { sources } = planBuilds({ key, attempt: 3, jobs })
  const select = inventory => draftUnits({ tag, platforms: [{ target, rust_target, os }], assets: inventory, wheels: contracts, sources })
  const unit = 'runtime-' + target
  assert.equal(select(assets.filter(a => a.name !== cli))[unit], undefined)
  assert.equal(select(assets.filter(a => a.name !== wheels[1]))['wheels-' + target], undefined)
  assert.equal(select(assets.map(a => a.name === cli ? { ...a, state: 'new' } : a))[unit], undefined)
  const plan = { drafts: select(assets), attempt: 3, sha: 'a'.repeat(40), tag }
  const restore = (unit, attempt = 3) => restoreDraft({ root, directory, unit, attempt, run: 10, plan })
  assert.equal(await restore(unit, 4), false)
  await writeFile(join(directory, cli), 'x'.repeat(cli.length))
  assert.equal(await restore(unit), false)
  assert.deepEqual(await readdir(root), [])
  await writeFile(join(directory, cli), cli)
  assert.equal(await restore(unit), true)
  assert.equal(await readFile(join(root, cli), 'utf8'), cli)
  assert.equal(await restore('wheels-' + target), true)
  assert.deepEqual(JSON.parse(await readFile(join(root, 'wheelhouse/producer.json'))), { sha: plan.sha, run: 10, attempt: 1 })
  assert.deepEqual((await readdir(join(root, 'wheelhouse'))).sort(), [...wheels, 'producer.json'].sort())
})

test('Runner draft recovery checks the input library and the contents of the checksum sidecar', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'runner-draft-'))
  t.after(() => rm(dir, { recursive: true, force: true }))
  const root = join(dir, 'work')
  await mkdir(root)
  const tag = 'v1.2.3', name = 'boxlite-runner-' + tag + '-linux-amd64.tar.gz'
  const sha256 = bytes => 'sha256:' + createHash('sha256').update(bytes).digest('hex')
  const archive = sha256('runner'), key = buildKey(tag, 'a'.repeat(40), 10)
  await writeFile(join(dir, name), 'runner')
  for (const [lib, checksum, hit] of [['other', archive, false], ['lib', sha256('other'), false], ['lib', archive, true]]) {
    const sidecar = checksum.slice(7) + '  ' + name + '\n'
    await writeFile(join(root, 'libboxlite.a'), lib)
    await writeFile(join(dir, name + '.sha256'), sidecar)
    const assets = [name, name + '.sha256'].map((file, i) => ({ name: file, id: i + 1, state: 'uploaded',
      size: i ? sidecar.length : 6, digest: i ? sha256(sidecar) : archive }))
    await writeFile(join(dir, 'libboxlite.a'), 'lib')
    await writeFile(join(dir, 'producer.json'), '{}')
    const job = await recordBuild(dir, 'runner', 1, key, 'libboxlite.a')
    const { sources } = planBuilds({ key, attempt: 2, jobs: [job] })
    const drafts = draftUnits({ tag, assets, platforms: [], wheels: {}, sources })
    const plan = { tag, sha: 'a'.repeat(40), attempt: 2, drafts }
    assert.equal(await restoreDraft({ root, directory: dir, unit: 'runner', plan, run: 10, attempt: 2, dependency: 'libboxlite.a' }), hit)
    assert.equal((await readdir(root)).includes(name), hit)
  }
})

test('a failed targeted C rebuild or an unsynced replacement cannot reuse the earlier draft', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'targeted-rebuild-'))
  t.after(() => rm(dir, { recursive: true, force: true }))
  const tag = 'v1.2.3', sha = 'a'.repeat(40), key = buildKey(tag, sha, 10)
  const platform = { target: 'linux-x64-gnu', os: 'ubuntu-latest', rust_target: 'x86_64-unknown-linux-gnu' }
  const unit = 'c-' + platform.target, name = linuxClients(tag)['c-sdk-linux-x64-gnu'][0]
  const asset = bytes => ({ name, state: 'uploaded', size: bytes.length, id: 7, digest: 'sha256:' + createHash('sha256').update(bytes).digest('hex') })
  const select = (jobs, bytes) => draftUnits({ tag, platforms: [platform], wheels: {}, assets: [asset(bytes)],
    sources: planBuilds({ key, attempt: 3, jobs }).sources })[unit]
  await writeFile(join(dir, 'producer.json'), '{}')
  await writeFile(join(dir, name), 'old')
  const first = await recordBuild(dir, unit, 1, key)
  assert.ok(select([first], 'old'))
  const failed = { ...first, run_attempt: 2, conclusion: 'failure', steps: [] }
  await t.test('failed rebuild', () => assert.equal(select([first, failed], 'old'), undefined))
  await writeFile(join(dir, name), 'new')
  const second = await recordBuild(dir, unit, 2, key)
  await t.test('draft sync pending', () => assert.equal(select([first, second], 'old'), undefined))
  const replacement = select([first, second], 'new')
  assert.ok(replacement)
  const work = join(dir, 'retry')
  await mkdir(work)
  assert.ok(await restoreDraft({ root: work, directory: dir, unit, run: 10, attempt: 3, plan: { tag, sha, attempt: 3, drafts: { [unit]: replacement } } }))
  assert.equal(JSON.parse(await readFile(join(work, 'producer.json'))).attempt, 2)
})

test('wheel retries exclude undeclared ABIs and require the exact Linux acceptance client', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'wheel-inventory-'))
  t.after(() => rm(dir, { recursive: true, force: true }))
  const tag = 'v1.2.3', key = buildKey(tag, 'a'.repeat(40), 10), unit = 'wheels-linux-x64-gnu'
  const platform = { target: 'linux-x64-gnu', os: 'ubuntu-latest', rust_target: 'x86_64-unknown-linux-gnu' }
  const accepted = linuxClients(tag)['wheels-ubuntu-latest'][0], other = accepted.replace('cp312-cp312', 'cp39-cp39')
  const alternate = accepted.replace('2_28', '2_34'), wheelhouse = join(dir, 'wheelhouse')
  await mkdir(wheelhouse)
  await writeFile(join(wheelhouse, 'producer.json'), '{}')
  const asset = (name, index) => ({ name, id: index + 1, state: 'uploaded', size: name.length, digest: 'sha256:' + createHash('sha256').update(name).digest('hex') })
  async function select(built, draft) {
    await writeFile(join(wheelhouse, built), built)
    const job = await recordBuild(dir, unit, 1, key)
    await rm(join(wheelhouse, built))
    return draftUnits({ tag, platforms: [platform], assets: draft.map(asset), wheels: { [unit]: ['cp312-manylinux_x86_64'] },
      sources: planBuilds({ key, attempt: 2, jobs: [job] }).sources })[unit]
  }
  await t.test('declared ABI only', async () => assert.deepEqual((await select(accepted, [other, accepted])).files.map(file => file.name), [accepted]))
  assert.equal(await select(alternate, [alternate]), undefined)
})

test('a non-Linux native npm package needs the live loader from the latest Linux build', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'npm-draft-'))
  t.after(() => rm(dir, { recursive: true, force: true }))
  const tag = 'v1.2.3', key = buildKey(tag, 'a'.repeat(40), 10)
  const linux = 'linux-x64-gnu', mac = 'darwin-arm64'
  const [main, native] = linuxClients(tag)['npm-linux-x64-gnu']
  const packages = join(dir, 'sdks/node/packages')
  await mkdir(packages, { recursive: true })
  await writeFile(join(packages, 'producer.json'), '{}')
  const assets = []
  async function pack(name) {
    await writeFile(join(packages, name), name)
    assets.push({ name, id: assets.length + 1, size: name.length, state: 'uploaded', digest: 'sha256:' + createHash('sha256').update(name).digest('hex') })
  }
  await pack(main)
  await pack(native)
  await writeFile(join(dir, 'sdks/node/artifacts-' + linux + '.tar'), 'raw Linux')
  const primary = await recordBuild(dir, 'node-' + linux, 1, key)
  await rm(join(packages, main))
  await rm(join(packages, native))
  await pack(native.replace(linux, mac))
  await writeFile(join(dir, 'sdks/node/artifacts-' + mac + '.tar'), 'raw macOS')
  const secondary = await recordBuild(dir, 'node-' + mac, 1, key)
  const select = (jobs, inventory) => draftUnits({ tag, platforms: [{ target: mac }], assets: inventory, wheels: {},
    sources: planBuilds({ key, attempt: 3, jobs }).sources })['node-' + mac]
  assert.ok(select([primary, secondary], assets))
  assert.equal(select([primary, secondary, { ...primary, run_attempt: 2, conclusion: 'failure', steps: [] }], assets), undefined)
  assert.equal(select([primary, secondary], assets.map(a => a.name === main ? { ...a, digest: 'sha256:' + 'f'.repeat(64) } : a)), undefined)
})

test('registry draft pins must match the latest image producer and the Runner archive input', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'registry-draft-'))
  t.after(() => rm(dir, { recursive: true, force: true }))
  const tag = 'v1.2.3', key = buildKey(tag, 'a'.repeat(40), 10), manifest = 'b'.repeat(64)
  const archive = 'sha256:' + createHash('sha256').update('archive bytes').digest('hex')
  for (const file of ['image.json', 'runner.json', 'producer.json']) await writeFile(join(dir, file), '{}')
  await writeFile(join(dir, 'archive'), 'archive bytes')
  const image = await recordBuild(dir, 'ghcr-api', 1, key, '', manifest)
  const runner = await recordBuild(dir, 'ghcr-runner', 2, key, 'archive', manifest)
  const { sources } = planBuilds({ key, attempt: 3, jobs: [image, runner] })
  const select = (digest, input) => draftUnits({ tag, platforms: [], assets: [], wheels: {}, sources,
    pins: { images: { api: digest }, runner: { manifest: digest, archive: input } } })
  const units = select('sha256:' + manifest, archive)
  assert.equal(units['ghcr-api'].attempt, 1)
  assert.equal(units['ghcr-runner'].attempt, 2)
  assert.deepEqual(select('sha256:' + 'd'.repeat(64), archive), {})
  assert.equal(select('sha256:' + manifest, 'sha256:' + 'd'.repeat(64))['ghcr-runner'], undefined)
})
