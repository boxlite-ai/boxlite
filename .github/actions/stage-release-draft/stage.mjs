// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI
import { execFileSync } from 'node:child_process'
import { mkdir, mkdtemp, readdir, readFile, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { restoreDraft } from '../release-build-cache/draft.mjs'
import { downloadDraftFile } from '../../../apps/infra/scripts/release-candidate.mjs'

async function outputsFor(unit, files, root, platforms) {
  if (unit === 'runner') return [['runner-linux-amd64', root]]
  const separator = unit.indexOf('-')
  const component = unit.slice(0, separator)
  const target = unit.slice(separator + 1)
  switch (component) {
    case 'runtime':
      return [
        [unit, root, [files[0].name]],
        ['cli-' + target, root, [files[1].name, 'producer.json']],
      ]
    case 'c': return [['c-sdk-' + target, root]]
    case 'wheels': {
      const platform = platforms.find(platform => platform.target === target)
      return [['wheels-' + platform.os, join(root, 'wheelhouse')]]
    }
    case 'node': {
      const sdk = join(root, 'sdks/node')
      const packages = join(sdk, 'packages')
      const outputs = [
        ['artifacts-' + target, sdk, ['artifacts-' + target + '.tar']],
        ['npm-' + target, packages],
      ]
      if (target === 'linux-x64-gnu') {
        const dist = join(root, 'dist')
        await mkdir(dist)
        execFileSync('tar', ['-xzf', join(packages, files[0].name), '-C', dist, '--strip-components=2', 'package/dist'])
        outputs.push(['node-sdk-dist', dist])
      }
      return outputs
    }
    default: throw new Error('Unknown draft component ' + component)
  }
}

async function uploadGroup(client, existing, [name, directory, members]) {
  const paths = members ? members.map(member => join(directory, member)) :
    (await readdir(directory, { withFileTypes: true, recursive: true }))
      .filter(entry => entry.isFile()).map(entry => join(entry.parentPath, entry.name))
  if (!paths.length) throw new Error('No files for ' + name)
  if (existing.has(name)) await client.deleteArtifact(name)
  await client.uploadArtifact(name, paths, directory, { compressionLevel: 0, retentionDays: 7 })
}

export async function stageUnits({ plan, platforms, run, client, download = downloadDraftFile }) {
  const prepared = []
  const existing = plan.attempt > 1 ? new Set((await client.listArtifacts({ latest: true })).artifacts.map(item => item.name)) : new Set()
  for (const [unit, entry] of Object.entries(plan.drafts)) {
    const directory = await mkdtemp(join(tmpdir(), 'release-unit-'))
    try {
      const root = join(directory, 'output')
      await mkdir(root)
      for (const file of entry.files) await download(file, directory)
      if (!await restoreDraft({ root, directory, unit, plan, run, attempt: plan.attempt })) continue
      const outputs = await outputsFor(unit, entry.files, root, platforms)
      for (const output of outputs) await uploadGroup(client, existing, output)
      prepared.push(unit)
    } catch (error) {
      console.warn('Scheduling a build for ' + unit + ': ' + error.message)
    } finally {
      await rm(directory, { recursive: true, force: true })
    }
  }
  const { drafts, ...remaining } = plan
  return { ...remaining, prepared }
}

export async function stageRelease(plan) {
  if (plan.attempt !== Number(process.env.GITHUB_RUN_ATTEMPT)) return
  const { DefaultArtifactClient } = await import('@actions/artifact')
  const config = new URL('../../ci-config.json', import.meta.url)
  const { platforms } = JSON.parse(await readFile(config, 'utf8'))
  return stageUnits({ plan, platforms, run: process.env.GITHUB_RUN_ID, client: new DefaultArtifactClient() })
}
