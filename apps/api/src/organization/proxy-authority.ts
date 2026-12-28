/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { ForbiddenException } from '@nestjs/common'
import type { EntityManager } from 'typeorm'
import { OrganizationResourcePermission as Permission } from './enums/organization-resource-permission.enum'
import { OrganizationMemberRole } from './enums/organization-member-role.enum'

export interface ProxyActor {
  organizationId: string
  userId: string
  apiKey?: { keyHash: string }
}

const denied = () => new ForbiddenException('Current organization permissions required')

// Check the writer under the locks held through the Box reservation.
export async function requireBoxWrite(tx: EntityManager, actor: ProxyActor): Promise<void> {
  const { organizationId, userId, apiKey } = actor
  if (!organizationId || !userId || (apiKey && !/^[a-f0-9]{64}$/.test(apiKey.keyHash))) throw denied()
  const ids = [organizationId, userId]
  const [user] = await tx.query('SELECT id FROM "user" WHERE id=$1 FOR SHARE', [userId])
  const [member] = await tx.query(
    'SELECT role FROM organization_user WHERE "organizationId"=$1 AND "userId"=$2 FOR SHARE',
    ids,
  )
  if (!user || !member) throw denied()
  const assignments: { roleId: string }[] = await tx.query(
    'SELECT "roleId" FROM organization_role_assignment WHERE "organizationId"=$1 AND "userId"=$2 ORDER BY "roleId" FOR SHARE',
    ids,
  )
  const roles: { permissions: Permission[] }[] = await tx.query(
    `SELECT permissions::text[] FROM organization_role
     WHERE ("organizationId"=$1 OR "isGlobal") AND id=ANY($2::uuid[]) ORDER BY id FOR SHARE`,
    [organizationId, assignments.map(({ roleId }) => roleId)],
  )
  if (roles.length !== assignments.length) throw denied()
  const grants = new Set(roles.flatMap(({ permissions }) => permissions))
  if (member.role !== OrganizationMemberRole.OWNER && !grants.has(Permission.WRITE_BOXES)) throw denied()
  if (!apiKey) return
  const key = [...ids, apiKey.keyHash]
  const [parent] = await tx.query(
    `SELECT permissions::text[], "expiresAt" FROM api_key WHERE "organizationId"=$1 AND "userId"=$2 AND "keyHash"=$3 FOR SHARE`,
    key,
  )
  if (!parent?.permissions?.includes(Permission.WRITE_BOXES)) throw denied()
  // The parent lock may have waited beyond expiry. Use the wall clock after that wait.
  const [valid] = await tx.query(
    `SELECT 1 FROM api_key WHERE "organizationId"=$1 AND "userId"=$2 AND "keyHash"=$3
     AND ("expiresAt" IS NULL OR "expiresAt" > clock_timestamp())`,
    key,
  )
  if (!valid) throw denied()
}
