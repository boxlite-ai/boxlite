/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { readFileSync } from 'node:fs'
import { reconcileServerEvents } from '../src/analytics/server-reconciliation'

try {
  const report = reconcileServerEvents(JSON.parse(readFileSync(0, 'utf8')))
  process.stdout.write(JSON.stringify(report, null, 2) + '\n')
} catch {
  process.stderr.write('Invalid snapshot. Check the reconciliation input contract and environment.\n')
  process.exitCode = 1
}
