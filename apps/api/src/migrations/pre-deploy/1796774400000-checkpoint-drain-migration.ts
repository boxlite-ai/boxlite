// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0
import { MigrationInterface, QueryRunner } from 'typeorm'

export class CheckpointDrain1796774400000 implements MigrationInterface {
  private async requireIdle(runner: QueryRunner): Promise<void> {
    const [work] = await runner.query(`SELECT EXISTS (SELECT FROM box_migration WHERE state <> 'completed')
      OR EXISTS (SELECT FROM job WHERE type IN ('EXPORT_BOX','IMPORT_BOX','ROLLBACK_EXPORT_BOX',
      'ROLLBACK_IMPORT_BOX','DISCARD_EXPORTED_BOX') AND "completedAt" IS NULL) AS active`)
    if (work.active)
      throw new Error('Finish active runner drains and migration jobs before switching the migration protocol')
  }

  async up(runner: QueryRunner): Promise<void> {
    await this.requireIdle(runner)
    await runner.query(`ALTER TABLE box_migration
      ADD "operationId" uuid NOT NULL DEFAULT gen_random_uuid(), ADD "sourceRunnerId" uuid,
      ADD "exportJobId" uuid, ADD "activeJobId" uuid, ADD "targetSequence" integer NOT NULL DEFAULT 0,
      ADD archive jsonb, ADD "blockReason" varchar, ADD "checkedAt" timestamptz NOT NULL DEFAULT now()`)
  }

  async down(runner: QueryRunner): Promise<void> {
    await this.requireIdle(runner)
    await runner.query(`ALTER TABLE box_migration DROP "operationId", DROP "sourceRunnerId",
      DROP "exportJobId", DROP "activeJobId", DROP "targetSequence", DROP archive, DROP "blockReason", DROP "checkedAt"`)
  }
}
