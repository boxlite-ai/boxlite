/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddRecordingPreference1797800000000 implements MigrationInterface {
  async up(runner: QueryRunner): Promise<void> {
    // Older API readers treat a matching version alone as a grant unless allowed is false.
    await runner.query(`ALTER TABLE product_analytics_consent
      ADD COLUMN recording_version integer NOT NULL DEFAULT 0,
      ADD COLUMN signup boolean NOT NULL DEFAULT true,
      ALTER COLUMN allowed DROP NOT NULL,
      ADD CONSTRAINT analytics_null_notice CHECK (allowed IS NOT NULL OR notice_version IS NOT DISTINCT FROM 0)`)
    await runner.query('UPDATE product_analytics_consent SET recording_version = notice_version WHERE allowed IS TRUE')
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query(`DO $$
      BEGIN
        LOCK TABLE product_analytics_consent IN ACCESS EXCLUSIVE MODE;
        IF EXISTS (SELECT 1 FROM product_analytics_consent WHERE NOT signup OR allowed IS NULL
                   OR recording_version <> CASE WHEN allowed THEN notice_version ELSE 0 END) THEN
          RAISE EXCEPTION 'Retain the recording preference schema to preserve saved refusals and null decisions';
        END IF;
        ALTER TABLE product_analytics_consent
          DROP CONSTRAINT analytics_null_notice, ALTER COLUMN allowed SET NOT NULL, DROP COLUMN recording_version, DROP COLUMN signup;
      END $$`)
  }
}
