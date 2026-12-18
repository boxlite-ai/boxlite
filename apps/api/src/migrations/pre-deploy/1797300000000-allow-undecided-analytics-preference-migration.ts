/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { MigrationInterface, QueryRunner } from 'typeorm'

/** A row without a decision records a signup claim for a person who kept the default. */
export class AllowUndecidedAnalyticsPreference1797300000000 implements MigrationInterface {
  async up(runner: QueryRunner): Promise<void> {
    await runner.query(
      'ALTER TABLE product_analytics_consent ALTER COLUMN allowed DROP NOT NULL, ALTER COLUMN notice_version DROP NOT NULL',
    )
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query('DELETE FROM product_analytics_consent WHERE allowed IS NULL OR notice_version IS NULL')
    await runner.query(
      'ALTER TABLE product_analytics_consent ALTER COLUMN allowed SET NOT NULL, ALTER COLUMN notice_version SET NOT NULL',
    )
  }
}
