/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import type { Runner } from '../entities/runner.entity'
import { RunnerState } from '../enums/runner-state.enum'

export const PROXY_CAPABILITY = 'outbound-proxy-v2'
export const V2_HEALTH_TIMEOUT_MS = 60_000

export function supportsProxy(runner: Runner): boolean {
  return runner.apiVersion === '2' && runner.capabilities?.includes(PROXY_CAPABILITY) === true
}

export function readyForProxy(runner: Runner): boolean {
  return (
    supportsProxy(runner) &&
    runner.state === RunnerState.READY &&
    !runner.unschedulable &&
    !runner.draining &&
    runner.lastChecked instanceof Date &&
    runner.lastChecked.getTime() >= Date.now() - V2_HEALTH_TIMEOUT_MS
  )
}
