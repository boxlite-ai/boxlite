/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { MigrationInterface, QueryRunner } from 'typeorm'

const INDEX_NAME = 'box_usage_periods_archive_box_org_end_idx'

export class AddBoxUsageArchiveBoxIndex1795651200000 implements MigrationInterface {
  transaction = false

  async up(queryRunner: QueryRunner): Promise<void> {
    const [existing] = await queryRunner.query('SELECT indisvalid FROM pg_index WHERE indexrelid = to_regclass($1)', [
      INDEX_NAME,
    ])
    // Interrupted concurrent builds leave invalid indexes that IF NOT EXISTS would skip.
    if (existing?.indisvalid === false) await queryRunner.query(`DROP INDEX CONCURRENTLY IF EXISTS ${INDEX_NAME}`)
    await queryRunner.query(`CREATE INDEX CONCURRENTLY IF NOT EXISTS ${INDEX_NAME}
      ON box_usage_periods_archive ("boxId", "organizationId", "endAt")`)
  }

  async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`DROP INDEX CONCURRENTLY IF EXISTS ${INDEX_NAME}`)
  }
}
