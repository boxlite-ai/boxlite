/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { ForbiddenException } from '@nestjs/common'
import type { EntityManager } from 'typeorm'
import {
  OrganizationResourcePermission as Permission,
  organizationAllowsPermission,
} from './enums/organization-resource-permission.enum'
import { OrganizationMemberRole } from './enums/organization-member-role.enum'
import { isProxyPermission } from './dto/proxy-permissions.dto'

export interface ProxyActor {
  organizationId: string
  userId: string
  apiKey?: { keyHash: string }
}

const denied = () => new ForbiddenException('Current organization permissions required')

// Issuance holds these rows through insertion. A role change that commits
// afterward limits the child on its next use, without revoking unrelated scopes.
export async function checkProxyAuthority(
  tx: EntityManager,
  actor: ProxyActor,
  requested: Permission[],
  operation: 'issue' | 'use',
  childExpiresAt?: Date,
): Promise<void> {
  const { organizationId, userId, apiKey } = actor
  if (!organizationId || !userId || (apiKey && !/^[a-f0-9]{64}$/.test(apiKey.keyHash))) throw denied()
  const ids = [organizationId, userId]
  // Role edits hold the organization lock before changing assignments or grants.
  const [org] = await tx.query('SELECT app_hosting_permissions FROM organization WHERE id=$1 FOR SHARE', [
    organizationId,
  ])
  if (!org) throw denied()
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
  const owner = member.role === OrganizationMemberRole.OWNER
  for (const permission of requested) {
    if (!organizationAllowsPermission(permission, org.app_hosting_permissions)) throw denied()
    if (permission === Permission.WRITE_WEBHOOKS && (!owner || apiKey)) throw denied()
    if (grants.has(permission)) continue
    if (!owner || (operation === 'use' && !apiKey && isProxyPermission(permission))) throw denied()
  }
  if (!apiKey) return
  const key = [...ids, apiKey.keyHash]
  const [parent] = await tx.query(
    `SELECT permissions::text[], "expiresAt" FROM api_key WHERE "organizationId"=$1 AND "userId"=$2 AND "keyHash"=$3 FOR SHARE`,
    key,
  )
  if (!parent || requested.some((permission) => !parent.permissions?.includes(permission))) throw denied()
  if (operation === 'issue' && parent.expiresAt && (!childExpiresAt || childExpiresAt > parent.expiresAt)) {
    throw denied()
  }
  // The parent lock may have waited beyond expiry. Use the wall clock after that wait.
  const [valid] = await tx.query(
    `SELECT 1 FROM api_key WHERE "organizationId"=$1 AND "userId"=$2 AND "keyHash"=$3
     AND ("expiresAt" IS NULL OR "expiresAt" > clock_timestamp())`,
    key,
  )
  if (!valid) throw denied()
}
