/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ConflictException } from '@nestjs/common'
import type { EntityManager } from 'typeorm'

export class AccountLinkSignupPendingException extends ConflictException {
  constructor() {
    super({
      code: 'account_link_pending',
      message: 'Your account link is still being confirmed. Try again shortly.',
    })
  }
}

export class AccountLinkSourceSupersededException extends ConflictException {
  constructor() {
    super({
      code: 'account_link_superseded',
      message: 'This sign-in cannot be used after an account link. Please sign in again.',
    })
  }
}

export const REGISTRATION_GENERATION_CLAIM = 'https://boxlite.ai/registration_generation'

export function jwtRegistrationGeneration(payload: Record<string, unknown>, userId: string): string | undefined {
  const claim = payload[REGISTRATION_GENERATION_CLAIM]
  if (!claim || typeof claim !== 'object' || !('subject' in claim) || claim.subject !== userId) return
  if ('generation' in claim && typeof claim.generation === 'string') return claim.generation
}

export async function findRegistrationGeneration(db: Pick<EntityManager, 'query'>, userId: string) {
  const [row]: { generation: string; pending: boolean }[] = await db.query(
    `SELECT "operation_id" AS generation, EXISTS (
       SELECT 1 FROM "account_link_consent_job" WHERE "source_id" = $1 AND "state" = 'pending'
     ) AS pending FROM "account_link_signup_generation" WHERE "source_id" = $1`,
    [userId],
  )
  return row
}

// An incoming link and first registration must serialize even before the user row exists.
export async function lockAccountLinkIdentities(em: EntityManager, ...ids: string[]): Promise<void> {
  for (const id of ids.sort()) {
    await em.query('SELECT pg_advisory_xact_lock(hashtextextended($1, 0))', [`account-link:${id}`])
  }
}

export async function assertAccountLinkAllowsSignup(
  em: EntityManager,
  userId: string,
  registrationGeneration?: string,
): Promise<void> {
  await lockAccountLinkIdentities(em, userId)
  const source = await findRegistrationGeneration(em, userId)
  if (source && (source.pending || source.generation !== registrationGeneration)) {
    throw new AccountLinkSourceSupersededException()
  }

  const [incoming] = await em.query(
    `SELECT 1
     FROM "account_link_consent_job" AS job
     JOIN "organization_user" AS membership
       ON membership."userId" = job."source_id" AND membership."isDefaultForUser"
     WHERE job."target_id" = $1 AND job."state" = 'pending'
       AND NOT EXISTS (SELECT 1 FROM "user" WHERE "id" = $1)
     LIMIT 1`,
    [userId],
  )
  if (incoming) throw new AccountLinkSignupPendingException()
}
