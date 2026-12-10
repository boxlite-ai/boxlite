// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI
import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { mkdtemp, mkdir, readFile, readdir, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { draftUnits } from './release-candidate.mjs'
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
  const wheels = ['cp313-cp313', 'cp314-cp314t'].map(abi => 'boxlite-1.2.3-' + abi + '-manylinux_2_28_x86_64.whl')
  const assets = []
  for (const name of [runtime, cli, ...wheels]) {
    const bytes = Buffer.from(name)
    await writeFile(join(directory, name), bytes)
    assets.push({ id: assets.length + 1, name, state: 'uploaded', size: bytes.length,
      digest: 'sha256:' + createHash('sha256').update(bytes).digest('hex') })
  }
  const identifiers = ['cp313', 'cp314t'].map(abi => ['wheels-' + os, abi + '-manylinux_x86_64'])
  const select = inventory => draftUnits({ tag, platforms: [{ target, rust_target, os }], assets: inventory, identifiers, sources: {} })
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
  assert.deepEqual(JSON.parse(await readFile(join(root, 'wheelhouse/producer.json'))), { sha: plan.sha, run: 10, attempt: 3 })
  assert.deepEqual((await readdir(join(root, 'wheelhouse'))).sort(), [...wheels, 'producer.json'].sort())
})

test('Runner draft recovery checks the input library and the contents of the checksum sidecar', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'runner-draft-'))
  t.after(() => rm(dir, { recursive: true, force: true }))
  const root = join(dir, 'work')
  await mkdir(root)
  const tag = 'v1.2.3', name = 'boxlite-runner-' + tag + '-linux-amd64.tar.gz'
  const sha256 = bytes => 'sha256:' + createHash('sha256').update(bytes).digest('hex')
  const archive = sha256('runner'), dependency = sha256('lib')
  await writeFile(join(dir, name), 'runner')
  for (const [lib, checksum, hit] of [['other', archive, false], ['lib', sha256('other'), false], ['lib', archive, true]]) {
    const sidecar = checksum.slice(7) + '  ' + name + '\n'
    await writeFile(join(root, 'libboxlite.a'), lib)
    await writeFile(join(dir, name + '.sha256'), sidecar)
    const assets = [name, name + '.sha256'].map((file, i) => ({ name: file, id: i + 1, state: 'uploaded',
      size: i ? sidecar.length : 6, digest: i ? sha256(sidecar) : archive }))
    const drafts = draftUnits({ tag, assets, platforms: [], identifiers: [], sources: { runner: { archive, dependency } } })
    const plan = { tag, sha: 'a'.repeat(40), attempt: 2, drafts }
    assert.equal(await restoreDraft({ root, directory: dir, unit: 'runner', plan, run: 10, attempt: 2, dependency: 'libboxlite.a' }), hit)
    assert.equal((await readdir(root)).includes(name), hit)
  }
})
