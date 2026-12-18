// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { readFileSync } from 'node:fs'
import { sleepSeconds, spawnWith, waitForPolicyReports, type PolicyBatch } from '../src/upgrade-runners.ts'

const batch: PolicyBatch & { started: string } = JSON.parse(readFileSync(0, 'utf8'))
waitForPolicyReports({
  ...batch,
  since: Date.parse(batch.started),
  deadlineSeconds: 900,
  run: spawnWith(),
  sleep: sleepSeconds,
  log: console.log,
})
