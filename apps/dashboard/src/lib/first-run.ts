/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { getLocalStorageItem, setLocalStorageItem } from './local-storage'

const EXPLORING_USE_CASE = {
  id: 'exploring',
  label: 'Just exploring',
  name: 'first-box',
  description: 'An isolated environment for running your code.',
  tool: 'Claude Code',
} as const

export const FIRST_RUN_USE_CASES = [
  {
    id: 'coding-agent',
    label: 'Coding agent',
    name: 'agent-workspace',
    description: 'A Python Box for your coding agent.',
    tool: 'Codex',
  },
  {
    id: 'code-execution',
    label: 'Run tests or CI',
    name: 'python-box',
    description: 'An isolated environment for running tests and CI jobs.',
    tool: 'Python SDK',
  },
  {
    id: 'browser-agent',
    label: 'Browser automation',
    name: 'browser-workspace',
    description: 'Start with a Python Box, then add your browser tools.',
    tool: 'Python SDK',
  },
  {
    id: 'long-running-agent',
    label: 'Long-running agents',
    name: 'agent-workspace',
    description: 'A Box for continuously running agents.',
    tool: 'Python SDK',
  },
  {
    id: 'application-deployments',
    label: 'Application deployments',
    name: 'app-workspace',
    description: 'Start with an isolated Box for your application.',
    tool: 'TypeScript SDK',
  },
  {
    id: 'reinforcement-learning',
    label: 'Reinforcement learning',
    name: 'rl-workspace',
    description: 'A Python Box for your reinforcement learning experiments.',
    tool: 'Python SDK',
  },
  EXPLORING_USE_CASE,
] as const
export type FirstRunUseCase = (typeof FIRST_RUN_USE_CASES)[number]['id']
function welcomeKey(userId: string, organizationId: string) {
  return `boxlite:welcome:${userId}:${organizationId}`
}

/** Whether this browser recorded a finished Welcome for the user and organization. */
export function hasCompletedWelcome(userId: string, organizationId: string): boolean {
  try {
    const progress = JSON.parse(getLocalStorageItem(welcomeKey(userId, organizationId)) ?? 'null')
    return (
      typeof progress?.completedAt === 'number' && Number.isFinite(progress.completedAt) && progress.completedAt > 0
    )
  } catch {
    // Unreadable progress counts as unfinished, so Welcome can still be completed.
    return false
  }
}

export function recordWelcomeCompletion(userId: string, organizationId: string): number {
  const key = welcomeKey(userId, organizationId)
  const completedAt = Date.now()
  let saved: unknown
  try {
    saved = JSON.parse(getLocalStorageItem(key) ?? 'null')
  } catch {
    // Invalid progress must not block completion.
  }
  setLocalStorageItem(key, JSON.stringify({ ...(typeof saved === 'object' ? saved : null), completedAt }))
  return completedAt
}
