/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import cluster from 'node:cluster'
import { hostname } from 'node:os'
import { resolveClusterConfig, type ClusterConfig } from './cluster/cluster-config'
import { replaceDashboardPlaceholders } from './cluster/dashboard-replace'
import { runPrimary } from './cluster/primary'
import { runWorker } from './cluster/worker'

/**
 * The entry. The role decides what loads: CLI modes and the single process
 * import the application; a worker imports it too, but only after the
 * primary has released it; the primary imports nothing beyond `cluster/` —
 * supervising must not cost a second set of connections. That is why the
 * application is reached through dynamic imports and why everything this
 * file loads statically is dependency-free.
 *
 * One-time initialization (the dashboard bundle rewrite) runs here, before
 * the role is chosen: exactly once per instance, by whichever process owns
 * the entry, and never inside a worker.
 */
async function main(): Promise<void> {
  // CLI modes (--migration-run, --migration-revert, --create-admin-api-key)
  // execute in this process and never fork: the cluster primary itself spawns
  // them as its one-shot init child.
  if (isCliMode(process.argv)) {
    const { bootstrap } = await import('./bootstrap.js')
    await bootstrap()
    return
  }

  if (cluster.isWorker) {
    return runWorker(resolveClusterConfig(process.env))
  }

  await replaceDashboardPlaceholders()

  const config = resolveClusterConfig(process.env)
  for (const warning of config.warnings) console.warn(`ClusterPrimary: ${warning}`)
  if (config.mode === 'single') {
    logSingle(config)
    const { bootstrap } = await import('./bootstrap.js')
    await bootstrap()
    return
  }
  return runPrimary(config)
}

/** Any argument beyond the script path is a CLI mode; bootstrap() validates which. */
const isCliMode = (argv: string[]): boolean => argv.length > 2

function logSingle(config: ClusterConfig): void {
  const fields = [
    'mode=single',
    ...(config.cpus !== undefined ? [`cpu=${config.cpus}`, `source=${config.cpuSource}`] : []),
    ...(config.memMiB !== undefined ? [`memMiB=${config.memMiB}`] : []),
    'workers=1',
    `host=${hostname()}`,
  ]
  console.log(`ClusterPrimary: ${fields.join(' ')}`)
}

void main()
