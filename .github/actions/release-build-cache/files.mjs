// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI
import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { constants, createReadStream, globSync } from 'node:fs'
import { copyFile, lstat, mkdir, readFile, realpath, rm, writeFile } from 'node:fs/promises'
import { basename, dirname, join, resolve } from 'node:path'
import { selectWheels } from './wheels.mjs'
import { validUnit } from './record.mjs'

function members(unit) {
  assert.ok(validUnit(unit), 'Unknown build cache unit: ' + unit)
  if (unit === 'runner') return ['boxlite-runner-*-linux-amd64.tar.gz', 'boxlite-runner-*-linux-amd64.tar.gz.sha256', 'producer.json']
  if (unit === 'ghcr-runner') return ['runner.json', 'producer.json']
  if (unit.startsWith('ghcr-')) return ['image.json', 'producer.json']
  const separator = unit.indexOf('-')
  const component = unit.slice(0, separator)
  const target = unit.slice(separator + 1)
  switch (component) {
    case 'runtime': return [{ pattern: 'boxlite-runtime-*.tar.gz', suffix: '-' + target + '.tar.gz' }, 'boxlite-cli-*.tar.gz', 'producer.json']
    case 'c': return [{ pattern: 'boxlite-c-*.tar.gz', suffix: '-' + target + '.tar.gz' }, 'producer.json']
    case 'wheels': return ['wheelhouse/*.whl', 'wheelhouse/producer.json']
    case 'node': return [{ file: 'sdks/node/artifacts-' + target + '.tar' }, 'sdks/node/packages/*.tgz', 'sdks/node/packages/producer.json']
    default: throw new Error('Unknown build cache unit: ' + unit)
  }
}

export async function digest(file) {
  const hash = createHash('sha256')
  for await (const chunk of createReadStream(file)) hash.update(chunk)
  return hash.digest('hex')
}

async function inventory(root, unit) {
  const files = {}
  for (const member of members(unit)) {
    const pattern = member.pattern ?? member
    const names = member.file ? [member.file] : globSync(pattern, { cwd: root })
      .filter(name => !member.suffix || name.endsWith(member.suffix)).sort()
    assert.ok(names.length, 'Missing build output: ' + pattern + (member.suffix ?? ''))
    for (const name of names) {
      const path = join(root, name)
      assert.equal(await realpath(path), resolve(await realpath(root), name))
      assert.ok((await lstat(path)).isFile(), 'Expected a regular file: ' + name)
      files[name] = await digest(path)
    }
  }
  return files
}

async function copyMembers(names, source, dest) {
  for (const name of names) {
    await mkdir(dirname(join(dest, name)), { recursive: true })
    await copyFile(join(source, name), join(dest, name), constants.COPYFILE_FICLONE)
  }
}

export async function saveFiles({ root, unit, dependency }) {
  const cache = join(root, '.release-build-cache')
  await rm(cache, { recursive: true, force: true })
  const files = await inventory(root, unit)
  await copyMembers(Object.keys(files), root, join(cache, 'files'))
  const receipt = { unit, dependency: dependency ? await digest(join(root, dependency)) : null, files }
  await writeFile(join(cache, 'receipt.json'), JSON.stringify(receipt))
  return digest(join(cache, 'receipt.json'))
}

export async function restoreFiles({ root, unit, dependency, digest: expected, plan }) {
  const cache = join(root, '.release-build-cache')
  let names
  try {
    const receipt = join(cache, 'receipt.json')
    assert.equal(await digest(receipt), expected)
    const saved = JSON.parse(await readFile(receipt, 'utf8'))
    assert.equal(saved.unit, unit)
    assert.equal(saved.dependency, dependency ? await digest(join(root, dependency)) : null)
    const files = await inventory(join(cache, 'files'), unit)
    assert.deepEqual(files, saved.files)
    names = Object.keys(files)
    if (unit.startsWith('wheels-')) {
      const wheels = names.filter(name => name.endsWith('.whl')).map(name => basename(name))
      assert.deepEqual(selectWheels(plan.tag, unit, plan.wheels[unit], wheels), wheels, 'Cached wheel set differs from the release contract')
    }
  } catch (error) {
    console.warn('Rebuilding ' + unit + ': ' + error.message)
    return false
  }
  // Validate the complete set before exposing any member to packaging or publication.
  await copyMembers(names, join(cache, 'files'), root)
  return true
}
