// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { ConflictException } from '@nestjs/common'
import type { EntityManager } from 'typeorm'

/**
 * A terminal agent is a Box in which a person signed in to their own plan. The provider allows that
 * person alone to use it, so the Box runs only while they are the only member of the organization.
 * Joining and starting take the same lock, so each sees what the other did.
 */
export const lockMembers = (manager: EntityManager, organizationId: string): Promise<unknown> =>
  manager.query('SELECT pg_advisory_xact_lock(hashtext($1))', [`organization-members:${organizationId}`])

export async function isTerminalAgent(manager: EntityManager, boxId: string): Promise<boolean> {
  const rows = await manager.query('SELECT 1 FROM agent_terminal WHERE box_id = $1', [boxId])
  return rows.length > 0
}

/** Needs a transaction, which has to write the change that depends on the answer. */
export async function requireOnlyMember(manager: EntityManager, organizationId: string): Promise<void> {
  await lockMembers(manager, organizationId)
  const members = await manager.query('SELECT 1 FROM organization_user WHERE "organizationId" = $1 LIMIT 2', [
    organizationId,
  ])
  if (members.length > 1)
    throw new ConflictException({
      message: 'An agent with a personal sign-in runs only while you are the only member of the organization.',
      code: 'invalid_state',
    })
}

export async function requireMayRun(
  manager: EntityManager,
  box: { id: string; organizationId: string },
): Promise<void> {
  if (await isTerminalAgent(manager, box.id)) await requireOnlyMember(manager, box.organizationId)
}
