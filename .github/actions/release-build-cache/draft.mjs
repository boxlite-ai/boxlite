// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { copyFile, lstat, mkdir, mkdtemp, open, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { digest } from './files.mjs'

// Copy only named members, preserving the native smoke test without extracting archive paths.
async function nodeTar(root, directory, target, files) {
  const tree = join(root, 'node-smoke')
  const native = 'npm/' + target
  await mkdir(join(tree, native), { recursive: true })
  await mkdir(join(tree, 'native'))
  const [main, platform] = files
  for (const [archive, member, path] of [
    [main, 'native/boxlite.js', 'native/boxlite.js'],
    [platform, 'package.json', native + '/package.json'],
    [platform, 'boxlite.' + target + '.node', native + '/boxlite.' + target + '.node'],
  ]) {
    const output = await open(join(tree, path), 'wx')
    try { execFileSync('tar', ['-xzOf', join(directory, archive.name), 'package/' + member], { stdio: ['ignore', output.fd, 'inherit'] }) }
    finally { await output.close() }
    assert.ok((await lstat(join(tree, path))).size > 0)
  }
  const name = 'sdks/node/artifacts-' + target + '.tar'
  await mkdir(join(root, 'sdks/node'), { recursive: true })
  execFileSync('tar', ['-cf', join(root, name), '-C', tree, 'native', 'npm'])
  return name
}

export async function restoreDraft({ root, directory, unit, plan, run, attempt, dependency }) {
  const entry = plan.drafts?.[unit]
  if (plan.attempt !== Number(attempt) || !entry) return false
  const stage = await mkdtemp(join(tmpdir(), 'release-restore-'))
  const outputs = []
  try {
    try {
      if (dependency) assert.equal('sha256:' + await digest(join(root, dependency)), entry.dependency)
      for (const { name, size, digest: expected } of entry.files) {
        assert.match(name, /^[a-zA-Z0-9][a-zA-Z0-9._+-]*$/)
        const path = join(directory, name)
        const stat = await lstat(path)
        assert.ok(stat.isFile() && stat.size === size)
        assert.equal('sha256:' + await digest(path), expected)
      }
      const prefix = unit.startsWith('wheels-') ? 'wheelhouse/' : unit.startsWith('node-') ? 'sdks/node/packages/' : ''
      await mkdir(join(stage, prefix), { recursive: true })
      if (unit.startsWith('ghcr-')) {
        const runner = unit === 'ghcr-runner'
        const name = runner ? 'runner.json' : 'image.json'
        const pins = runner ? { manifest: entry.manifest, archive: entry.dependency } : [{ artifact: unit.slice(5), digest: entry.manifest }]
        await writeFile(join(stage, name), JSON.stringify(pins))
        outputs.push(name)
      } else {
        let files = entry.files
        if (unit.startsWith('node-')) {
          const target = unit.slice(5)
          assert.match(target, /^[a-z0-9-]+$/)
          outputs.push(await nodeTar(stage, directory, target, files))
          if (target !== 'linux-x64-gnu') files = files.slice(1)
        }
        if (unit === 'runner') {
          const [archive, checksum] = files
          assert.equal((await readFile(join(directory, checksum.name), 'utf8')).trim(), archive.digest.slice(7) + '  ' + archive.name)
        }
        for (const { name } of files) {
          await copyFile(join(directory, name), join(stage, prefix + name))
          outputs.push(prefix + name)
        }
      }
      const origin = prefix + 'producer.json'
      await writeFile(join(stage, origin), JSON.stringify({ sha: plan.sha, run: Number(run), attempt: Number(attempt) }))
      outputs.push(origin)
    } catch (error) {
      console.warn('Draft miss for ' + unit + ': ' + error.message)
      return false
    }
    for (const name of outputs) {
      await mkdir(dirname(join(root, name)), { recursive: true })
      await copyFile(join(stage, name), join(root, name))
    }
    return true
  } finally { await rm(stage, { recursive: true, force: true }) }
}
