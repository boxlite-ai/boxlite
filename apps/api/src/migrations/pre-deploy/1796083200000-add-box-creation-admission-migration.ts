import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddBoxCreationAdmission1796083200000 implements MigrationInterface {
  async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`ALTER TABLE "box"
      ADD COLUMN "creationAdmission" text NOT NULL DEFAULT 'admitted',
      ADD COLUMN "creationAdmissionReason" text,
      ADD COLUMN "creationAdmissionUpdatedAt" timestamptz NOT NULL DEFAULT now(),
      ADD CONSTRAINT "box_creation_admission_check"
        CHECK ("creationAdmission" IN ('pending', 'admitted', 'rejected'))`)
    await queryRunner.query(`CREATE INDEX "box_creation_admission_cleanup_idx"
      ON "box" ("creationAdmission", "creationAdmissionUpdatedAt")
      WHERE "creationAdmission" <> 'admitted'`)
  }

  async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query('DROP INDEX IF EXISTS "box_creation_admission_cleanup_idx"')
    await queryRunner.query(`ALTER TABLE "box"
      DROP CONSTRAINT IF EXISTS "box_creation_admission_check",
      DROP COLUMN IF EXISTS "creationAdmissionUpdatedAt",
      DROP COLUMN IF EXISTS "creationAdmissionReason",
      DROP COLUMN IF EXISTS "creationAdmission"`)
  }
}
