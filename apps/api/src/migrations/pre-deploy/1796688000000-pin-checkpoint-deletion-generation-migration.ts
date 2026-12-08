// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { MigrationInterface, QueryRunner } from 'typeorm'

export class PinCheckpointDeletionGeneration1796688000000 implements MigrationInterface {
  async up(runner: QueryRunner): Promise<void> {
    await runner.query('ALTER TABLE "checkpoint" ADD COLUMN "deletionGeneration" varchar')
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query(`DO $$ BEGIN
      LOCK TABLE "checkpoint" IN ACCESS EXCLUSIVE MODE;
      IF EXISTS (SELECT 1 FROM "checkpoint" WHERE "deletionGeneration" IS NOT NULL) THEN
        RAISE EXCEPTION 'Finish pending checkpoint deletions before reverting their generation pins';
      END IF;
      ALTER TABLE "checkpoint" DROP COLUMN "deletionGeneration";
    END; $$`)
  }
}
