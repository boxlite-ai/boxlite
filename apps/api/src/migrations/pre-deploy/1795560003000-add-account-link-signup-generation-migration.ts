/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddAccountLinkSignupGeneration1795560003000 implements MigrationInterface {
  async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`
      CREATE TABLE "account_link_signup_generation" ("source_id" text PRIMARY KEY, "operation_id" uuid NOT NULL);
    `)
    // Existing API instances can still complete jobs during a rolling deployment.
    await queryRunner.query(`
      CREATE FUNCTION record_account_link_signup_generation() RETURNS trigger LANGUAGE plpgsql AS $$
      BEGIN
        INSERT INTO "account_link_signup_generation" ("source_id", "operation_id") VALUES (NEW."source_id", NEW."id")
        ON CONFLICT ("source_id") DO UPDATE SET "operation_id" = EXCLUDED."operation_id";
        RETURN NEW;
      END;
      $$;
      CREATE TRIGGER record_account_link_signup_generation AFTER UPDATE OF "state" ON "account_link_consent_job"
      FOR EACH ROW WHEN (OLD."state" <> 'done' AND NEW."state" = 'done')
      EXECUTE FUNCTION record_account_link_signup_generation();
    `)
    await queryRunner.query(`
      INSERT INTO "account_link_signup_generation" ("source_id", "operation_id")
      SELECT DISTINCT ON ("source_id") "source_id", "id"
      FROM "account_link_consent_job" WHERE "state" = 'done'
      ORDER BY "source_id", "completed_at" DESC, "id" DESC;
    `)
  }

  async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query('DROP TRIGGER record_account_link_signup_generation ON "account_link_consent_job"')
    await queryRunner.query('DROP FUNCTION record_account_link_signup_generation()')
    await queryRunner.query('DROP TABLE "account_link_signup_generation"')
  }
}
