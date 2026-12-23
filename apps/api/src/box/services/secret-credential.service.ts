/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { Injectable, Logger, ServiceUnavailableException } from '@nestjs/common'
import { createHash, randomBytes } from 'node:crypto'
import { DataSource, EntityManager } from 'typeorm'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'
import type { Job } from '../entities/job.entity'
import type { BoxSecret } from '../dto/box.dto'

type CredentialGrant = { secret_id: string }
type ActiveCredential = {
  active: true
  credential_id: string
  runner_id: string
  box_id: string
  organization_id: string
  grants: CredentialGrant[]
  expires_at: Date
}

// Issuance and single-use redemption authorize the same import. The job
// identifies the operation, sequence and Runner; the Box stamp fences edits.
const ACTIVE_IMPORT = `
  FROM job j
  JOIN box_migration m ON m."activeJobId" = j.id AND m."boxId" = j."resourceId"
  JOIN box b ON b.id = m."boxId" AND b."updatedAt" = m."updatedAt"
  JOIN runner source ON source.id = m."sourceRunnerId" AND source.draining
  JOIN runner target ON target.id = m."runnerId" AND target.state = 'ready'
    AND NOT target.draining AND NOT target.unschedulable
  WHERE j.status = 'IN_PROGRESS' AND j."resourceType" = 'BACKUP' AND j.type = 'IMPORT_BOX'
    AND m.state = 'pending_import' AND m."runnerId"::text = j."runnerId"
    AND b.id::text = j.payload::jsonb->>'targetBoxId'
    AND m."operationId"::text = j.payload::jsonb->>'operationId'
    AND m."targetSequence"::text = j.payload::jsonb->>'targetSequence'
    AND m.archive->'bindings' = j.payload::jsonb->'bindings'
    AND b."runnerId" = m."sourceRunnerId" AND b.state = 'stopped'
    AND b."desiredState" = 'stopped' AND NOT b.pending`

// Only the winner of the conditional job claim receives this payload. Never
// attach the delivery to the stored job, a status response or a recovery scan.
export async function migrationSecretDelivery(manager: EntityManager, job: Job): Promise<string | undefined> {
  const payload = job.getPayload()
  if (payload?.checkAgentsFor || !payload?.bindings?.secretNames?.length) return job.payload ?? undefined
  const active = `${ACTIVE_IMPORT} AND j.id = $1 AND j."runnerId" = $2 AND j.payload = $3`
  const args = [job.id, job.runnerId, job.payload]
  try {
    if (!payload.bindings.secretServer) {
      const [box]: { secrets: BoxSecret[] }[] = await manager.query(`SELECT b.secrets ${active}`, args)
      if (!box || box.secrets.some((secret) => secret.secretId || !secret.value)) return job.payload
      return JSON.stringify({ ...payload, secrets: box.secrets })
    }
    const token = `bxsc_${randomBytes(32).toString('base64url')}`
    const [issued] = await manager.query(
      `INSERT INTO secret_credential (token_hash, runner_id, box_id, organization_id, grants, expires_at)
       SELECT $4, j."runnerId", b.id, b."organizationId",
         jsonb_build_object('migration_job_id', j.id, 'operation_id', m."operationId",
           'target_sequence', m."targetSequence", 'box_version', m."updatedAt",
           'secrets', (SELECT jsonb_agg(jsonb_build_object('secret_id', s->>'secretId')) FROM jsonb_array_elements(b.secrets) s)),
         now() + interval '15 minutes'
       ${active}
       AND jsonb_array_length(b.secrets) > 0
       AND NOT EXISTS (SELECT FROM jsonb_array_elements(b.secrets) s WHERE s->>'secretId' IS NULL OR s ? 'value')
       RETURNING expires_at`,
      [...args, createHash('sha256').update(token).digest()],
    )
    if (issued) return JSON.stringify({ ...payload, secretCredential: { token, expiresAt: issued.expires_at } })
  } catch {
    // Leave the reference-only job intact. The Runner will report a failed
    // attempt and the next import must acquire new authorization.
    Logger.warn(`Could not authorize migration job ${job.id}`, 'SecretCredentialService')
  }
  return job.payload
}

@Injectable()
export class SecretCredentialService {
  private readonly logger = new Logger(SecretCredentialService.name)

  constructor(private readonly database: DataSource) {}

  async issue(
    binding: { runnerId: string; boxId: string; organizationId: string; secretIds: string[] },
    manager?: EntityManager,
  ): Promise<{ token: string; expiresAt: string }> {
    if (!manager) return this.database.transaction((transaction) => this.issue(binding, transaction))
    return this.issueWithManager(binding, manager)
  }

  @WithInstrumentation('secret.credential_issue')
  private async issueWithManager(
    binding: { runnerId: string; boxId: string; organizationId: string; secretIds: string[] },
    manager: EntityManager,
  ): Promise<{ token: string; expiresAt: string }> {
    const token = `bxsc_${randomBytes(32).toString('base64url')}`
    const grants = binding.secretIds.map((secret_id) => ({ secret_id }))
    try {
      // Serialize issuance with logical deletion, which locks Box before revoking credentials.
      const [box] = await manager.query(
        `SELECT id FROM box WHERE id = $1 AND "runnerId" = $2 AND "organizationId" = $3
         AND "desiredState" <> 'destroyed' AND state <> 'destroyed' FOR UPDATE`,
        [binding.boxId, binding.runnerId, binding.organizationId],
      )
      if (!box) throw new Error('Box is not eligible for a secret credential')
      const [row] = await manager.query(
        `INSERT INTO secret_credential (token_hash, runner_id, box_id, organization_id, grants, expires_at)
         VALUES ($1, $2, $3, $4, $5, now() + interval '15 minutes') RETURNING expires_at`,
        [this.hash(token), binding.runnerId, binding.boxId, binding.organizationId, JSON.stringify(grants)],
      )
      return { token, expiresAt: row.expires_at.toISOString() }
    } catch {
      // Driver errors can include bound parameters; never propagate grants or hashes to logging interceptors.
      throw new ServiceUnavailableException('Could not issue secret credential')
    }
  }

  async consume(token: unknown, runnerId: unknown): Promise<ActiveCredential | { active: false }> {
    if (
      typeof token !== 'string' ||
      !/^bxsc_[A-Za-z0-9_-]{43}$/.test(token) ||
      typeof runnerId !== 'string' ||
      runnerId.length === 0 ||
      runnerId.length > 64
    ) {
      return { active: false }
    }
    const hash = this.hash(token)
    try {
      // PostgreSQL rechecks the predicates after waiting for a competing consumer's row lock.
      const [rows] = await this.database.query(
        `UPDATE secret_credential c SET used_at = now()
         WHERE token_hash = $1 AND runner_id = $2 AND used_at IS NULL AND expires_at > now()
           AND (jsonb_typeof(c.grants) = 'array' OR EXISTS (
             SELECT 1 ${ACTIVE_IMPORT}
               AND j.id = (c.grants->>'migration_job_id')::uuid AND j."runnerId" = c.runner_id
               AND m."operationId" = (c.grants->>'operation_id')::uuid
               AND m."targetSequence" = (c.grants->>'target_sequence')::int
               AND b."updatedAt" = (c.grants->>'box_version')::timestamptz
               AND b.id = c.box_id AND b."organizationId" = c.organization_id
           ))
         RETURNING id AS credential_id, runner_id, box_id, organization_id,
           COALESCE(grants->'secrets', grants) AS grants, expires_at`,
        [hash, runnerId],
      )
      if (rows.length) return { active: true, ...rows[0] }
      const [used] = await this.database.query(
        'SELECT id FROM secret_credential WHERE token_hash = $1 AND used_at IS NOT NULL',
        [hash],
      )
      if (used) this.logger.warn(`Secret credential replay: credential_id=${used.id}`)
      return { active: false }
    } catch {
      throw new ServiceUnavailableException('Could not consume secret credential')
    }
  }

  private hash(token: string): Buffer {
    return createHash('sha256').update(token).digest()
  }
}
