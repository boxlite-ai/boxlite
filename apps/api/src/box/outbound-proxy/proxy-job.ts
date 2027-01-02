/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import type { EntityManager } from 'typeorm'
import type { Box } from '../entities/box.entity'
import { Allocation, changed, ProxyAttempt } from './proxy-proof'

// Internal Jobs never go through ordinary dispatch. Their payload contains
// only the operation and pin, never an endpoint, password or boot payload.
export const PROXY_JOB = 'OUTBOUND_PROXY'
export type Reference = {
  kind: 'committed' | 'pending'
  purpose: 'bootstrap' | 'update'
  id: string
  udp: 'blocked' | 'proxy'
  runner: string
  attempt: string
  verifyExit?: boolean
  intent: Allocation | ProxyAttempt
}

// Hold the Box lock first. A completed Job is the last proven boot, retained
// only until a replacement or a verified teardown supersedes it.
export async function references(tx: EntityManager, box: Box): Promise<Reference[]> {
  const rows: Reference[] = await tx.query(
    `SELECT CASE WHEN "completedAt" IS NULL AND status='IN_PROGRESS' THEN 'pending'
                 WHEN "completedAt" IS NOT NULL AND status='COMPLETED' THEN 'committed' END AS kind,
       payload::jsonb->>'purpose' AS purpose, payload::jsonb->>'pin' AS id,
       payload::jsonb->>'verifyExit'='true' AS "verifyExit",
       payload::jsonb->>'udp' AS udp, "runnerId" AS runner, id AS attempt,
       COALESCE("resultMetadata"::jsonb, payload::jsonb->'intent') AS intent
     FROM job WHERE "resourceId"=$1 AND "resourceType"='BOX' AND type='OUTBOUND_PROXY'
     ORDER BY "completedAt" NULLS FIRST FOR UPDATE`,
    [box.id],
  )
  if (new Set(rows.map((r) => r.kind)).size !== rows.length) throw changed()
  for (const ref of rows) {
    const key = ref.intent?.key
    if (
      !key ||
      !key.gate?.epoch ||
      !ref.id ||
      (ref.kind !== 'pending' && ref.kind !== 'committed') ||
      (ref.purpose !== 'bootstrap' && ref.purpose !== 'update') ||
      (ref.kind === 'committed' && (!key.binding || !['running', 'stopped'].includes(ref.intent.phase))) ||
      (key.binding ? key.udp !== ref.udp : key.udp !== null || ref.udp !== 'blocked') ||
      key.organization !== box.organizationId ||
      key.runner !== box.runnerId ||
      key.runner !== ref.runner ||
      key.attempt !== ref.attempt ||
      (key.binding &&
        (key.binding.epoch !== key.gate.epoch ||
          key.binding.registration_id !== ref.id ||
          'registration_revision' in key.binding))
    )
      throw changed()
  }
  const pending = rows.find((r) => r.kind === 'pending')
  const owner =
    pending?.purpose === 'update' && ['settle_unbind', 'release_udp'].includes(pending.intent.phase)
      ? pending
      : rows.find((r) => r.kind === 'committed')
  if (
    (owner?.intent.key.binding?.registration_id ?? null) !== (box.outboundProxyId ?? null) ||
    (owner?.udp === 'proxy') !== box.outboundProxyUdp
  )
    throw changed()
  return rows
}

export async function recordImport(tx: EntityManager, box: Box, owner: Allocation) {
  const { key } = owner
  const pin = key.binding?.registration_id
  if (!pin) throw changed()
  await tx.query(
    `DELETE FROM job WHERE "resourceType"='BOX' AND type='OUTBOUND_PROXY' AND "resourceId"=$1 AND "completedAt" IS NOT NULL`,
    [box.id],
  )
  await tx.query(
    `INSERT INTO job (id, version, type, status, "runnerId", "resourceType", "resourceId", payload, "resultMetadata", "completedAt")
     VALUES ($1,1,'OUTBOUND_PROXY','COMPLETED',$2,'BOX',$3,$4,$5,clock_timestamp())`,
    [key.attempt, key.runner, box.id, { pin, purpose: 'bootstrap', udp: key.udp }, owner],
  )
  await tx.query('UPDATE box SET "outboundProxyId"=$2,"outboundProxyUdp"=$3 WHERE id=$1', [
    box.id,
    pin,
    key.udp === 'proxy',
  ])
}
