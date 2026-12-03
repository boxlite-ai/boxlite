/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { MigrationInterface, QueryRunner } from 'typeorm'

export class RepairAccountLinkSignupGeneration1795560004000 implements MigrationInterface {
  async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query('LOCK TABLE "account_link_consent_job" IN SHARE ROW EXCLUSIVE MODE')
    await queryRunner.query(`
      WITH latest AS (
        SELECT DISTINCT ON ("source_id") "source_id", "id", "completed_at"
        FROM "account_link_consent_job" WHERE "state" = 'done'
        ORDER BY "source_id", "completed_at" DESC, "id" DESC
      )
      INSERT INTO "account_link_signup_generation" AS generation ("source_id", "operation_id")
      SELECT "source_id", "id" FROM latest
      ON CONFLICT ("source_id") DO UPDATE SET "operation_id" = EXCLUDED."operation_id"
      WHERE EXISTS (
        SELECT 1 FROM latest JOIN "account_link_consent_job" AS prior ON prior."id" = generation."operation_id"
        WHERE latest."id" = EXCLUDED."operation_id" AND latest."completed_at" > prior."completed_at"
      )
    `)
    // Older API instances also finish jobs during rollout. At this point their
    // ownership transfer has already moved the source's memberships.
    await queryRunner.query(`
      CREATE FUNCTION mark_linked_source_for_registration() RETURNS trigger LANGUAGE plpgsql AS $$
      BEGIN
        UPDATE "user" SET "registrationConsentPending" = true WHERE "id" = NEW."source_id";
        RETURN NEW;
      END;
      $$;
      CREATE TRIGGER mark_linked_source_for_registration AFTER UPDATE OF "state" ON "account_link_consent_job"
      FOR EACH ROW WHEN (OLD."state" <> 'done' AND NEW."state" = 'done')
      EXECUTE FUNCTION mark_linked_source_for_registration()
    `)
    await queryRunner.query(`
      UPDATE "user" AS source SET "registrationConsentPending" = true
      FROM "account_link_signup_generation" AS generation
      WHERE source."id" = generation."source_id" AND NOT source."registrationConsentPending"
        AND NOT EXISTS (SELECT 1 FROM "organization_user"
          WHERE "userId" = source."id" AND "isDefaultForUser")
    `)
  }

  async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query('DROP TRIGGER mark_linked_source_for_registration ON "account_link_consent_job"')
    await queryRunner.query('DROP FUNCTION mark_linked_source_for_registration()')
    // Preserve repaired generations and registration state.
  }
}
