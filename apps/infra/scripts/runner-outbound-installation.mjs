// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

import 'tsx/esm'
import { randomUUID } from 'node:crypto'
const { pauseRunnerScheduling, writeRunnerFences, qualifyRunnerSlot, verifyAvailableRunner, RunnerQualificationPending } =
  await import('../mdeploy/src/runner-outbound-installation.ts')

const { API_URL, ADMIN_API_KEY, REGION_ID, RUNNER_SLOTS, RUNNER_TARGET, RUNNER_FENCE, RUNNER_ASSIGNMENT } = process.env
try {
  const access = { apiUrl: API_URL, adminKey: ADMIN_API_KEY, regionId: REGION_ID }
  const slots = JSON.parse(RUNNER_SLOTS ?? '[]')
  if (process.argv[2] === 'identity') {
    console.log(randomUUID())
  } else if (process.argv[2] === 'pause') {
    await pauseRunnerScheduling(access, slots)
  } else if (process.argv[2] === 'fence') {
    const fence = RUNNER_FENCE.trim()
    await writeRunnerFences(access, slots, fence)
    console.log(fence)
  } else if (process.argv[2] === 'qualify' && Array.isArray(slots) && slots.length === 1) {
    await qualifyRunnerSlot(access, slots[0], RUNNER_TARGET, RUNNER_FENCE.trim(), JSON.parse(RUNNER_ASSIGNMENT))
    console.log(RUNNER_FENCE.trim())
  } else if (process.argv[2] === 'verify') {
    await verifyAvailableRunner(access, slots)
  } else {
    throw new Error('Invalid Runner rollout invocation')
  }
} catch (error) {
  console.error(error.message)
  if (!(error instanceof RunnerQualificationPending)) process.exitCode = 1
}
