// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { appendFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

class PinnedSnapshotUnavailable extends Error {}

// The workflow supplies this adapter. All group declarations, cloud readers
// and deployment operations belong to the resolved infrastructure checkout.
export async function verifiedDeploy({ run, fetchStageEnvironment, readEnvironment, valuesOfGroup,
  compareDigest, versioned, version, argv, retryLatest }) {
  const fetchEnv = async input => {
    const { config, scope, backend } = input
    let values
    try {
      if (version && !versioned) throw new PinnedSnapshotUnavailable()
      values = await readEnvironment({ clients: backend, app: scope.app, stage: scope.stage, versionId: version || undefined })
    } catch {
      if (version) throw new PinnedSnapshotUnavailable()
      throw new Error('Latest mstage snapshot is unreadable')
    }
    const digest = config.envDigest
    if (!digest) throw new Error('No digest group declared for this deployment')
    const group = valuesOfGroup({ group: digest.group, groups: config.envSelectGroup,
      values, where: config.basePath, optional: [...(config.envOptional?.[digest.group] ?? []), digest.key] })
    if (!compareDigest({ values: group, digestKey: digest.key }).matches)
      throw new Error('Stage configuration digest mismatch')
    return fetchStageEnvironment({ ...input, readStore: async () => values })
  }
  try {
    return await run({ argv, fetchEnv })
  } catch (error) {
    // Only a named read that failed before the engine permits another invocation.
    if (!(error instanceof PinnedSnapshotUnavailable)) throw error
    retryLatest()
    return 0
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const source = path => import(pathToFileURL(resolve(path)).href)
  const [{ run }, { fetchStageEnvironment }, { readEnvironment }, { valuesOfGroup }, { compareDigest }, { VALUE_OPTIONS }] =
    await Promise.all(['mdeploy/src/run.ts', 'mdeploy/src/env.ts', 'mstage/src/environment/store.ts',
      'mstage/src/environment/select-group.ts', 'mstage/src/environment/digest.ts', 'mstage/src/cli/argv.ts'].map(source))
  process.exitCode = await verifiedDeploy({ run, fetchStageEnvironment, readEnvironment, valuesOfGroup, compareDigest,
    versioned: VALUE_OPTIONS?.includes('version'), argv: process.argv.slice(2), version: process.env.MSTAGE_VERSION,
    retryLatest: () => appendFileSync(process.env.GITHUB_OUTPUT, 'retry_latest=true\n') })
}
