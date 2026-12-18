// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { isDeepStrictEqual } from 'node:util'
import { originalInputs, stackOf, verifiedDigest } from './apply-record.mjs'
import { appendFileSync, readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

class PinnedSnapshotUnavailable extends Error {}

// The workflow supplies this adapter. All group declarations, cloud readers
// and deployment operations belong to the resolved infrastructure checkout.
export async function verifiedDeploy({ run, fetchStageEnvironment, readEnvironment, valuesOfGroup,
  compareDigest, versioned, version, argv, retryLatest, record, currentVersion, attempt }) {
  if (record) {
    if (version && version !== record.version) throw new Error('Changed mstage snapshot')
    version = record.version
  }
  const fetchEnv = async input => {
    const { config, scope, backend } = input
    if (record && (!isDeepStrictEqual(stackOf(scope), record.stack) ||
        await currentVersion({ clients: backend, app: scope.app, stage: scope.stage }) !== version))
      throw new Error('Stage or mstage version changed before Apply')
    let values
    try {
      if (version && !versioned) throw new PinnedSnapshotUnavailable()
      values = await readEnvironment({ clients: backend, app: scope.app, stage: scope.stage, versionId: version || undefined })
    } catch {
      if (version) throw new PinnedSnapshotUnavailable()
      throw new Error('Latest mstage snapshot is unreadable')
    }
    const digest = verifiedDigest(config, values, { valuesOfGroup, compareDigest })
    if (record && digest !== record.digest) throw new Error('Changed mstage digest')
    const result = await fetchStageEnvironment({ ...input, readStore: async () => values })
    if (record?.builds) {
      result.values.BOXLITE_APPLY_BUILDS = JSON.stringify(record.builds)
      result.values.BOXLITE_APPLY_VERSION = record.version
      if (!/^[1-9]\d*$/.test(attempt)) throw new Error('Missing current workflow attempt')
      result.values.BOXLITE_APPLY_RUN = record.request.run + '.' + attempt
      result.values.BOXLITE_APPLY_PROTOCOL = record.protocol
    }
    return result
  }
  try {
    return await run({ argv, fetchEnv })
  } catch (error) {
    // Only a named read that failed before the engine permits another invocation.
    if (!(error instanceof PinnedSnapshotUnavailable)) throw error
    if (record || !argv.includes('--diff')) throw new Error('Pinned mstage snapshot is unreadable')
    retryLatest()
    return 0
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const source = path => import(pathToFileURL(resolve(path)).href)
  const [{ run }, { fetchStageEnvironment }, { readEnvironment, currentVersion }, { valuesOfGroup }, { compareDigest }, { VALUE_OPTIONS }] =
    await Promise.all(['mdeploy/src/run.ts', 'mdeploy/src/env.ts', 'mstage/src/environment/store.ts',
      'mstage/src/environment/select-group.ts', 'mstage/src/environment/digest.ts', 'mstage/src/cli/argv.ts'].map(source))
  const env = process.env
  const record = env.RECORDED_APPLY === 'true'
    ? originalInputs(readFileSync(resolve(env.RUNNER_TEMP, 'apply-record.json'), 'utf8'), env) : undefined
  if (record && (env.SOURCE_SHA !== record.source || env.INFRA_SHA !== record.infrastructure))
    throw new Error('Deployment checkout changed')
  process.exitCode = await verifiedDeploy({ record, attempt: env.GITHUB_RUN_ATTEMPT, currentVersion, run, fetchStageEnvironment, readEnvironment, valuesOfGroup, compareDigest,
    versioned: VALUE_OPTIONS?.includes('version'), argv: process.argv.slice(2), version: process.env.MSTAGE_VERSION,
    retryLatest: () => appendFileSync(process.env.GITHUB_OUTPUT, 'retry_latest=true\n') })
}
