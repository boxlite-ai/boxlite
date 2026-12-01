/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { ConflictException, Injectable, Logger } from '@nestjs/common'
import { Cron, CronExpression } from '@nestjs/schedule'
import { DataSource, EntityManager } from 'typeorm'
import { SecretServerClient } from './secret-server-client'

@Injectable()
export class OrgSecretRetirementService {
  private readonly logger = new Logger(OrgSecretRetirementService.name)
  constructor(
    private readonly db: DataSource,
    private readonly store: SecretServerClient,
  ) {}

  async remove(org: string, id: string): Promise<void> {
    // The usage query must see a Box that committed while the deletion waited for its lock.
    const completed = await this.db.transaction('READ COMMITTED', async (manager) => {
      // Matches the shared lock held through publication of each Box binding.
      await manager.query('SELECT pg_advisory_xact_lock(hashtext($1::uuid::text), hashtext($2::uuid::text))', [org, id])
      const [prior] = await manager.query(
        'SELECT retry_at IS NULL AS completed FROM org_secret_retirement WHERE organization_id=$1 AND secret_id=$2',
        [org, id],
      )
      if (prior) return prior.completed
      await this.store.checkOrganizationSecret(org, id)
      const [usage] = await manager.query(
        `SELECT EXISTS(SELECT FROM box WHERE "organizationId"=$1 AND state <> 'destroyed'
          AND EXISTS (SELECT FROM jsonb_array_elements(secrets) binding WHERE lower(binding->>'secretId')=$2::uuid::text)) AS in_use`,
        [org, id],
      )
      if (usage.in_use) throw new ConflictException('Secret is in use by a Box')
      await manager.query('INSERT INTO org_secret_retirement (organization_id, secret_id) VALUES ($1,$2)', [org, id])
      return false
    })
    if (!completed) await this.deliver(this.db.manager, org, id)
  }

  private async deliver(manager: EntityManager, org: string, id: string): Promise<void> {
    await this.store.deleteOrganizationSecret(org, id)
    // Keep the ID even when delivery succeeds. A delayed creator may already have resolved it.
    await manager.query('UPDATE org_secret_retirement SET retry_at=NULL WHERE organization_id=$1 AND secret_id=$2', [
      org,
      id,
    ])
  }

  @Cron(CronExpression.EVERY_30_SECONDS, { waitForCompletion: true })
  async retry(): Promise<void> {
    if (!this.store.enabled) return
    await this.db.transaction(async (manager) => {
      const [task] = await manager.query(`SELECT organization_id, secret_id FROM org_secret_retirement
        WHERE retry_at <= now() ORDER BY retry_at LIMIT 1 FOR UPDATE SKIP LOCKED`)
      if (!task) return
      try {
        await this.deliver(manager, task.organization_id, task.secret_id)
      } catch {
        await manager.query(
          `UPDATE org_secret_retirement SET retry_at=now()+interval '30 seconds'
          WHERE organization_id=$1 AND secret_id=$2`,
          [task.organization_id, task.secret_id],
        )
        this.logger.warn('Organization secret removal pending retry')
      }
    })
  }
}
