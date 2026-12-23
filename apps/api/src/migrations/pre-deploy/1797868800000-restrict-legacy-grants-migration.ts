/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { MigrationInterface, QueryRunner } from 'typeorm'

export class RestrictLegacyGrants1797868800000 implements MigrationInterface {
  async up(runner: QueryRunner): Promise<void> {
    // Existing rows do not identify which Console wrote them.
    await runner.query(`ALTER TABLE product_analytics_consent
      ADD COLUMN restrict_legacy_grants boolean NOT NULL DEFAULT true`)
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query(`DO $$
      BEGIN
        LOCK TABLE product_analytics_consent IN ACCESS EXCLUSIVE MODE;
        IF EXISTS (SELECT 1 FROM product_analytics_consent WHERE restrict_legacy_grants) THEN
          RAISE EXCEPTION 'Retain the legacy grant restriction to preserve saved refusals';
        END IF;
        ALTER TABLE product_analytics_consent DROP COLUMN restrict_legacy_grants;
      END $$`)
  }
}
