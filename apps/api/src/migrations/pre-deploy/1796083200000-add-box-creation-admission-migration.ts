import { MigrationInterface, QueryRunner } from 'typeorm'

const INDEX_NAME = 'box_creation_admission_cleanup_idx'

export class AddBoxCreationAdmission1796083200000 implements MigrationInterface {
  transaction = false

  async up(queryRunner: QueryRunner): Promise<void> {
    // Constant metadata makes the additive ALTER a metadata-only operation on
    // supported PostgreSQL versions; do not backfill timestamps with now().
    await queryRunner.query(`ALTER TABLE "box"
      ADD COLUMN IF NOT EXISTS "creationAdmission" text NOT NULL DEFAULT 'admitted',
      ADD COLUMN IF NOT EXISTS "creationAdmissionReason" text,
      ADD COLUMN IF NOT EXISTS "creationAdmissionUpdatedAt" timestamptz`)
    await queryRunner.query(`DO $$
      BEGIN
        IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'box_creation_admission_check') THEN
          ALTER TABLE "box"
            ADD CONSTRAINT "box_creation_admission_check"
            CHECK ("creationAdmission" IN ('pending', 'admitted', 'rejected')) NOT VALID;
        END IF;
      END $$`)
    const [existing] = await queryRunner.query('SELECT indisvalid FROM pg_index WHERE indexrelid = to_regclass($1)', [
      INDEX_NAME,
    ])
    if (existing?.indisvalid === false) {
      await queryRunner.query(`DROP INDEX CONCURRENTLY IF EXISTS "${INDEX_NAME}"`)
    }
    await queryRunner.query(`CREATE INDEX CONCURRENTLY IF NOT EXISTS "${INDEX_NAME}"
      ON "box" ("creationAdmission", "creationAdmissionUpdatedAt")
      WHERE "creationAdmission" <> 'admitted'`)
    await queryRunner.query('ALTER TABLE "box" VALIDATE CONSTRAINT "box_creation_admission_check"')
  }

  async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query('DROP INDEX CONCURRENTLY IF EXISTS "box_creation_admission_cleanup_idx"')
    await queryRunner.query(`ALTER TABLE "box"
      DROP CONSTRAINT IF EXISTS "box_creation_admission_check",
      DROP COLUMN IF EXISTS "creationAdmissionUpdatedAt",
      DROP COLUMN IF EXISTS "creationAdmissionReason",
      DROP COLUMN IF EXISTS "creationAdmission"`)
  }
}
