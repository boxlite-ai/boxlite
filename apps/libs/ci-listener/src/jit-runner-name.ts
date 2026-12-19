/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { randomUUID } from 'node:crypto'

const prefix = 'ci-jit-'
export const WORKER_ID_PATTERN = '[a-f0-9]{32}'
// The capture is also used by PostgreSQL to identify a destroyed CI Box.
export const JIT_RUNNER_NAME_PATTERN = `${prefix}(${WORKER_ID_PATTERN})`
const runnerName = new RegExp(`^${JIT_RUNNER_NAME_PATTERN}$`)

export function createJitRunnerIdentity() {
  const id = randomUUID().replaceAll('-', '')
  return { id, name: prefix + id }
}

export function parseJitRunnerName(name: unknown): string | undefined {
  return typeof name === 'string' ? runnerName.exec(name)?.[1] : undefined
}

export function isJitRunnerName(name: unknown): name is string {
  return parseJitRunnerName(name) !== undefined
}
