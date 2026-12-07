/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { AuditLog } from '@boxlite-ai/api-client'
import { http, HttpResponse } from 'msw'

const MINUTE_MS = 60_000

/** Who sent the request, with the source, address and client the AuditInterceptor records. */
const ACTORS = {
  alice: {
    actorId: 'auth0|6655a1f0c2b4e3d1a9f7c210',
    actorEmail: 'alice@acme.dev',
    source: 'dashboard',
    ipAddress: '203.0.113.24',
    userAgent:
      'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0',
  },
  bob: {
    actorId: 'auth0|66b0e7d94a1c2f8e5b3d9a47',
    actorEmail: 'bob@acme.dev',
    source: 'dashboard',
    ipAddress: '198.51.100.73',
    userAgent: 'Mozilla/5.0 (X11; Linux x86_64; rv:133.0) Gecko/20100101 Firefox/133.0',
  },
  ci: {
    actorId: 'auth0|6655a1f0c2b4e3d1a9f7c210',
    actorEmail: 'alice@acme.dev',
    source: 'sdk-python',
    ipAddress: '34.82.117.9',
    userAgent: 'boxlite-python/0.16.0',
  },
  cli: {
    actorId: 'auth0|66b0e7d94a1c2f8e5b3d9a47',
    actorEmail: 'bob@acme.dev',
    source: 'cli',
    ipAddress: '198.51.100.73',
    userAgent: 'boxlite-cli/0.16.0 (darwin/arm64)',
  },
} as const

type Actor = keyof typeof ACTORS

interface Seed {
  minutesAgo: number
  actor: Actor
  action: string
  targetType: string
  targetId: string
  statusCode: number
  errorMessage?: string
  metadata?: Record<string, unknown>
}

/** Box IDs as the API issues them; the console fixtures use readable IDs, so the Box tab maps them here. */
const FIXTURE_BOX_IDS: Record<string, string> = {
  'mock-box-running': 'wYNaPkRC4LwR',
  'mock-box-stopped': 'Q7mTzK2vHd9s',
  'mock-box-error': 'Lp4XcB8nRf2J',
  'mock-box-agent-1': 'k3VnQp8sXw2L',
  'mock-box-agent-2': 'Hs6YtM1aZe7D',
}

function boxBody(name: string, image: string, cpus: number, memoryMib: number) {
  return {
    body: {
      name,
      image,
      cpus,
      memory_mib: memoryMib,
      disk_size_gb: 10,
      auto_stop: 900,
      auto_delete: 0,
      env: { OPENAI_API_KEY: '***', LOG_LEVEL: '***' },
      network: { mode: 'enabled' },
    },
  }
}

const RECENT: Seed[] = [
  {
    minutesAgo: 3,
    actor: 'alice',
    action: 'create',
    targetType: 'box',
    targetId: 'wYNaPkRC4LwR',
    statusCode: 201,
    metadata: boxBody('web-api', 'node:22-slim', 2, 4096),
  },
  { minutesAgo: 11, actor: 'bob', action: 'stop', targetType: 'box', targetId: 'Q7mTzK2vHd9s', statusCode: 200 },
  {
    minutesAgo: 14,
    actor: 'bob',
    action: 'start',
    targetType: 'box',
    targetId: 'Lp4XcB8nRf2J',
    statusCode: 500,
    errorMessage: 'Runner failed to start the box: image pull timed out.',
  },
  {
    minutesAgo: 26,
    actor: 'ci',
    action: 'create',
    targetType: 'box',
    targetId: 'k3VnQp8sXw2L',
    statusCode: 201,
    metadata: boxBody('agile-otter', 'python:3.12-slim', 1, 2048),
  },
  { minutesAgo: 37, actor: 'cli', action: 'delete', targetType: 'box', targetId: 'Hs6YtM1aZe7D', statusCode: 204 },
  {
    minutesAgo: 48,
    actor: 'alice',
    action: 'create',
    targetType: 'api_key',
    targetId: 'github-actions',
    statusCode: 201,
    metadata: { body: { name: 'github-actions', permissions: ['write:boxes', 'read:volumes'], expiresAt: null } },
  },
  { minutesAgo: 52, actor: 'alice', action: 'delete', targetType: 'api_key', targetId: 'old-laptop', statusCode: 204 },
  {
    minutesAgo: 66,
    actor: 'bob',
    action: 'create',
    targetType: 'volume',
    targetId: '5f2c9a1e-7b4d-4e8a-9c3f-1d6b8e2a4c70',
    statusCode: 201,
    metadata: { body: { name: 'datasets' } },
  },
  {
    minutesAgo: 71,
    actor: 'bob',
    action: 'delete',
    targetType: 'volume',
    targetId: 'a9e4d2b7-3c1f-4a6e-8b5d-7f0c2e9a1b34',
    statusCode: 409,
    errorMessage: 'Volume is attached to box wYNaPkRC4LwR.',
  },
  {
    minutesAgo: 95,
    actor: 'alice',
    action: 'create',
    targetType: 'organization_invitation',
    targetId: 'c41e8f2a-6d3b-4b9e-a7f1-2e5d8c0b9a63',
    statusCode: 201,
    metadata: { body: { email: 'carol@acme.dev', role: 'member', assignedRoleIds: [] } },
  },
  {
    minutesAgo: 140,
    actor: 'alice',
    action: 'update_access',
    targetType: 'organization_user',
    targetId: 'auth0|66b0e7d94a1c2f8e5b3d9a47',
    statusCode: 200,
    metadata: { body: { role: 'owner', assignedRoleIds: [] } },
  },
  {
    minutesAgo: 190,
    actor: 'ci',
    action: 'create',
    targetType: 'box',
    targetId: 'Rz8bVw3kNq5T',
    statusCode: 403,
    errorMessage: 'API key does not have the write:boxes permission.',
  },
  { minutesAgo: 240, actor: 'bob', action: 'start', targetType: 'box', targetId: 'wYNaPkRC4LwR', statusCode: 200 },
  {
    minutesAgo: 410,
    actor: 'alice',
    action: 'delete',
    targetType: 'organization_invitation',
    targetId: '8b7a6c5d-4e3f-4a2b-9c1d-0e9f8a7b6c5d',
    statusCode: 204,
  },
  {
    minutesAgo: 720,
    actor: 'alice',
    action: 'delete',
    targetType: 'organization_user',
    targetId: 'auth0|65f1c3e2b9a8d7f6e5c4b3a2',
    statusCode: 204,
  },
]

const CI_BOX_IDS = ['k3VnQp8sXw2L', 'Hs6YtM1aZe7D', 'Ty2GmX9pLc4W', 'Nb5RfJ7qVz1K', 'Pe8DwS3hYk6M']
const CI_IMAGES = ['python:3.12-slim', 'node:22-slim', 'ubuntu:24.04']

const TEAM_ACTORS: Actor[] = ['alice', 'bob']

/** Two non-Box events per cycle, rotating through every other event type the console shows. */
const ROTATING_EVENTS: ((cycle: number) => Omit<Seed, 'minutesAgo' | 'actor'>)[] = [
  (cycle) => ({
    action: 'create',
    targetType: 'api_key',
    targetId: `deploy-${cycle}`,
    statusCode: 201,
    metadata: { body: { name: `deploy-${cycle}`, permissions: ['write:boxes'], expiresAt: null } },
  }),
  (cycle) => ({
    action: 'delete',
    targetType: 'api_key',
    targetId: cycle > 0 ? `deploy-${cycle - 1}` : 'legacy-ci',
    statusCode: 204,
  }),
  (cycle) => ({
    action: 'create',
    targetType: 'volume',
    targetId: `7d3e${cycle.toString(16).padStart(4, '0')}-2a1b-4c5d-8e9f-0a1b2c3d4e5f`,
    statusCode: 201,
    metadata: { body: { name: `cache-${cycle}` } },
  }),
  (cycle) =>
    cycle % 3 === 0
      ? {
          action: 'delete',
          targetType: 'volume',
          targetId: `7d3e${(cycle - 1).toString(16).padStart(4, '0')}-2a1b-4c5d-8e9f-0a1b2c3d4e5f`,
          statusCode: 409,
          errorMessage: 'Volume is attached to a running box.',
        }
      : {
          action: 'delete',
          targetType: 'volume',
          targetId: `7d3e${(cycle - 1).toString(16).padStart(4, '0')}-2a1b-4c5d-8e9f-0a1b2c3d4e5f`,
          statusCode: 204,
        },
  (cycle) => ({
    action: 'create',
    targetType: 'organization_invitation',
    targetId: `e1f2${cycle.toString(16).padStart(4, '0')}-3a4b-4c5d-9e8f-7a6b5c4d3e2f`,
    statusCode: 201,
    metadata: { body: { email: `contractor${cycle}@partner.io`, role: 'member', assignedRoleIds: [] } },
  }),
  (cycle) => ({
    action: 'delete',
    targetType: 'organization_invitation',
    targetId: `e1f2${(cycle - 1).toString(16).padStart(4, '0')}-3a4b-4c5d-9e8f-7a6b5c4d3e2f`,
    statusCode: 204,
  }),
  (cycle) => ({
    action: 'update_access',
    targetType: 'organization_user',
    targetId: 'auth0|66b0e7d94a1c2f8e5b3d9a47',
    statusCode: 200,
    metadata: { body: { role: cycle % 2 ? 'member' : 'owner', assignedRoleIds: [] } },
  }),
  (cycle) => ({
    action: 'delete',
    targetType: 'organization_user',
    targetId: `auth0|65f1c3e2b9a8d7f6e5c4${cycle.toString(16).padStart(4, '0')}`,
    statusCode: 204,
  }),
]

/**
 * Each cycle a CI job takes a Box through create, start, stop and delete, and teammates make
 * two other changes, so every event type appears on every page.
 */
const HISTORY: Seed[] = Array.from({ length: 32 }, (_, cycle) => {
  const boxId = CI_BOX_IDS[cycle % CI_BOX_IDS.length]
  const startMinutes = 900 + cycle * 100
  const boxEvents: Seed[] = (['create', 'start', 'stop', 'delete'] as const).map((action, step) => ({
    minutesAgo: startMinutes + step * 20,
    actor: cycle % 5 === 0 ? 'cli' : 'ci',
    action,
    targetType: 'box',
    targetId: boxId,
    statusCode: action === 'create' ? 201 : action === 'delete' ? 204 : 200,
    ...(action === 'start' && cycle % 7 === 3
      ? { statusCode: 500, errorMessage: 'Runner failed to start the box: no capacity in region.' }
      : {}),
    metadata:
      action === 'create' ? boxBody(`ci-job-${4210 - cycle}`, CI_IMAGES[cycle % CI_IMAGES.length], 1, 2048) : undefined,
  }))
  return [
    ...boxEvents,
    ...[0, 1].map((slot) => ({
      minutesAgo: startMinutes + 85 + slot * 5,
      actor: TEAM_ACTORS[(cycle + slot) % 2],
      ...ROTATING_EVENTS[(cycle * 2 + slot) % ROTATING_EVENTS.length](cycle),
    })),
  ]
}).flat()

const SEEDS: Seed[] = [...RECENT, ...HISTORY]

function buildLogs(organizationId: string, now: number): AuditLog[] {
  return SEEDS.map(({ minutesAgo, actor, ...seed }, index) => ({
    id: `0c9e${index.toString(16).padStart(4, '0')}-5b1a-4f3e-9d2c-7a8b6e4f1c${(index % 100).toString().padStart(2, '0')}`,
    ...ACTORS[actor],
    organizationId,
    ...seed,
    createdAt: new Date(now - minutesAgo * MINUTE_MS),
  }))
}

export function auditHandlers(apiUrl: string) {
  return [
    http.get(`${apiUrl}/audit/organizations/:organizationId`, ({ params, request }) => {
      const url = new URL(request.url)
      const page = Number(url.searchParams.get('page') ?? 1)
      const limit = Number(url.searchParams.get('limit') ?? 10)
      const from = url.searchParams.get('from')
      const to = url.searchParams.get('to')
      const targetType = url.searchParams.get('targetType')
      const requestedTargetId = url.searchParams.get('targetId')
      const action = url.searchParams.get('action')
      const targetId = requestedTargetId && (FIXTURE_BOX_IDS[requestedTargetId] ?? requestedTargetId)
      const items = buildLogs(String(params.organizationId), Date.now()).filter(
        (log) =>
          (!from || log.createdAt >= new Date(from)) &&
          (!to || log.createdAt <= new Date(to)) &&
          (!targetType || log.targetType === targetType) &&
          (!targetId || log.targetId === targetId) &&
          (!action || log.action === action),
      )
      return HttpResponse.json({
        items: items.slice((page - 1) * limit, page * limit),
        total: items.length,
        page,
        totalPages: Math.ceil(items.length / limit),
      })
    }),
  ]
}
